use laravel::db::{self, col};
use serde::Serialize;

use crate::models::hold::{self, HoldRecord, HoldStatus};
use crate::models::ticket;
use crate::{
    Event, EventSeat, Order, Pool, SeatStatus, Ticket, TicketType, TicketingError, WaitlistEntry,
    WaitlistStatus, payments,
};

/// The work that isn't any one model's: the sweeper and stats. A hold starts at its ticket type
/// or bundle, with [`TicketType::hold`], [`TicketType::hold_seats`] and [`Bundle::hold`](crate::Bundle::hold), and a
/// check-in at its event, with [`Event::check_in`].
///
/// ```no_run
/// use laravel_ticketing::Tickets;
///
/// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
/// let sweep = Tickets::sweep().await?;
/// let stats = Tickets::stats(&concert).await?;
/// # Ok(()) }
/// ```
pub struct Tickets;

impl Tickets {
    /// Do the work that time and failures leave: expire holds whose time is up, handle webhooks
    /// that failed, send refunds the gateway refused, and issue tickets a crash left unissued.
    /// The scheduler runs it every minute, and `ticketing:sweep` now. It's safe on every server
    /// at once: each item is claimed with a conditional update, and with `FOR UPDATE SKIP LOCKED`
    /// where the database has it.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// let sweep = laravel_ticketing::Tickets::sweep().await?;
    /// println!("{} holds expired", sweep.expired_holds);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read or written. A gateway's failures are kept on their
    /// rows for the next sweep.
    pub async fn sweep() -> laravel::Result<Sweep> {
        let mut sweep = Sweep::default();
        for _ in 0..ROUNDS {
            let due = hold::due(BATCH).await?;
            let mut ended = 0;
            for id in &due {
                if hold::end(*id, HoldStatus::Expired).await? {
                    ended += 1;
                }
            }
            sweep.expired_holds += ended;
            if due.len() < BATCH as usize || ended == 0 {
                break;
            }
        }
        for (gateway, id) in payments::due_webhooks(BATCH).await? {
            if let Some(Ok(())) = payments::handle(&gateway, &id).await? {
                sweep.webhooks += 1;
            }
        }
        for id in payments::due_refunds(BATCH).await? {
            if payments::refund(id).await? {
                sweep.refunds += 1;
            }
        }
        for id in ticket::unissued(BATCH).await? {
            let order = Order::find_or_fail(id).await?;
            match db::transaction_with_attempts(5, async |_| ticket::issue(&order).await).await {
                Ok(_) => sweep.reissued += 1,
                // Refunded or cancelled since it was read, so it has none to issue...
                Err(error) if error.is_order_not_paid() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(sweep)
    }

    /// Each ticket type's and pool's stock now, with check-ins and the waitlist.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
    /// for row in laravel_ticketing::Tickets::stats(&concert).await? {
    ///     println!("{}: {} sold of {}", row.name, row.sold, row.capacity);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn stats(event: &Event) -> laravel::Result<Vec<Stats>> {
        let mut stats = Vec::new();
        for ticket_type in event.ticket_types().order_by(TicketType::id).get().await? {
            let checked_in = Ticket::query()
                .filter(
                    Ticket::ticket_type_id.eq(ticket_type.id) & Ticket::checked_in_at.is_not_null(),
                )
                .count()
                .await?;
            let waiting = WaitlistEntry::query()
                .filter(WaitlistEntry::ticket_type_id.eq(ticket_type.id))
                .filter(WaitlistEntry::status.eq(WaitlistStatus::Waiting))
                .count()
                .await?;
            let holds = HoldRecord::query()
                .filter(
                    HoldRecord::ticket_type_id.eq(ticket_type.id)
                        & HoldRecord::status.eq(HoldStatus::Active),
                )
                .count()
                .await?;
            stats.push(Stats {
                name: ticket_type.name.clone(),
                pool: false,
                capacity: ticket_type.capacity,
                sold: ticket_type.sold,
                held: ticket_type.held,
                available: ticket_type.available(),
                active_holds: holds,
                checked_in,
                waiting,
            });
        }
        for pool in event.pools().order_by(Pool::id).get().await? {
            stats.push(Stats {
                name: pool.name.clone(),
                pool: true,
                capacity: pool.capacity,
                sold: pool.sold,
                held: pool.held,
                available: pool.available(),
                active_holds: 0,
                checked_in: 0,
                waiting: 0,
            });
        }
        Ok(stats)
    }
}

/// How many holds the sweeper expires per round, and rounds per sweep.
const BATCH: u64 = 100;
const ROUNDS: usize = 50;

/// What a sweep did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Sweep {
    /// Holds whose time was up, ended by this sweep.
    pub expired_holds: u64,
    /// Webhooks that failed before and were handled now.
    pub webhooks: u64,
    /// Refunds the gateway took now.
    pub refunds: u64,
    /// Paid orders whose missing tickets were issued now.
    pub reissued: u64,
}

/// A ticket type's or pool's stock, for [`Tickets::stats`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Stats {
    pub name: String,
    /// Whether this is a pool rather than a ticket type.
    pub pool: bool,
    pub capacity: i64,
    pub sold: i64,
    pub held: i64,
    pub available: i64,
    pub active_holds: u64,
    pub checked_in: u64,
    pub waiting: u64,
}

/// Whether the ticket type's counters agree with its rows: `held` is what its active holds
/// hold, `sold` and `held` together don't pass capacity, and with seats, its seats held, sold and
/// on sale are its `held`, `sold` and `capacity`. A load test's check.
#[doc(hidden)]
pub async fn consistent(ticket_type: &TicketType) -> laravel::Result<Result<(), String>> {
    let fresh = TicketType::find_or_fail(ticket_type.id).await?;
    let held = db::table(hold::HOLDS)
        .filter(col("ticket_type_id").eq(fresh.id) & col("status").eq(HoldStatus::Active))
        .sum::<i64>("quantity")
        .await?
        .unwrap_or(0);
    if fresh.held != held || fresh.sold + fresh.held > fresh.capacity {
        return Ok(Err(format!(
            "{}: held {} (its holds say {held}), sold {}, capacity {}",
            fresh.name, fresh.held, fresh.sold, fresh.capacity
        )));
    }
    if fresh.seated {
        let seats = fresh.seats();
        let count = |status| seats.clone().filter(EventSeat::status.eq(status)).count();
        let (held, sold) = (
            count(SeatStatus::Held).await?,
            count(SeatStatus::Sold).await?,
        );
        let seats = seats.count().await?;
        if (held, sold, seats) != (fresh.held as u64, fresh.sold as u64, fresh.capacity as u64) {
            return Ok(Err(format!(
                "{}: held {}, sold {} and capacity {}, but its seats say {held}, {sold} and {seats}",
                fresh.name, fresh.held, fresh.sold, fresh.capacity
            )));
        }
    }
    Ok(Ok(()))
}
