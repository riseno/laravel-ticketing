use laravel::db::{self, col};
use serde::Serialize;

use crate::models::hold::{self, HoldRecord, HoldRequest, HoldStatus};
use crate::models::ticket;
use crate::{
    Bundle, CheckIn, Event, EventSeat, Order, Pool, SeatStatus, Ticket, TicketType, TicketingError,
    WaitlistEntry, WaitlistStatus, payments,
};

/// Where ticketing starts: holds, check-ins, the sweeper and stats.
///
/// ```no_run
/// use laravel::prelude::*;
/// use laravel_ticketing::Tickets;
///
/// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets, scanned: &str) -> laravel::Result<()> {
/// let hold = Tickets::hold(&ga, 2).for_user(&user).expires_in(10.minutes()).await?;
/// let ticket = Tickets::check_in(scanned).at_gate("A").await?;
/// # Ok(()) }
/// ```
pub struct Tickets;

impl Tickets {
    /// Start holding `quantity` of the ticket type. Awaiting it takes the stock in one
    /// conditional update, or fails with [`Error::SoldOut`](crate::Error::SoldOut), so no number
    /// of buyers on any number of servers takes more than there is.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let hold = laravel_ticketing::Tickets::hold(&ga, 2).await?;
    /// # Ok(()) }
    /// ```
    pub const fn hold(ticket_type: &TicketType, quantity: i64) -> HoldRequest<'_> {
        HoldRequest::new(ticket_type, quantity)
    }

    /// Start holding these seats of a ticket type with seats, by their ids, as the seat map gives
    /// them: one ticket each. Awaiting it holds every one of them or none, and fails with
    /// [`Error::SeatTaken`](crate::Error::SeatTaken), naming the seats another buyer has, on any
    /// number of servers.
    ///
    /// ```no_run
    /// # async fn example(reserved: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let hold = laravel_ticketing::Tickets::hold_seats(&reserved, [12, 13]).for_user(&user).await?;
    /// # Ok(()) }
    /// ```
    pub fn hold_seats(
        ticket_type: &TicketType,
        seats: impl IntoIterator<Item = i64>,
    ) -> HoldRequest<'_> {
        HoldRequest::of_seats(ticket_type, seats)
    }

    /// Start holding `quantity` of a bundle: every ticket type in it, as many of each as the
    /// bundle has, times `quantity`. Awaiting it holds all of them or none, each as a hold of its
    /// ticket type would, with its limits, seats picked best first and the buyer's admission, and
    /// fails with the refusal of the first that can't be held, such as
    /// [`Error::SoldOut`](crate::Error::SoldOut) naming the ticket type that ran out. Checkout
    /// charges the bundle's price.
    ///
    /// ```no_run
    /// # async fn example(weekend: laravel_ticketing::Bundle, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let hold = laravel_ticketing::Tickets::hold_bundle(&weekend, 2).for_user(&user).await?;
    /// let checkout = hold.checkout().await?;
    /// # Ok(()) }
    /// ```
    pub const fn hold_bundle(bundle: &Bundle, quantity: i64) -> HoldRequest<'_> {
        HoldRequest::of_bundle(bundle, quantity)
    }

    /// Start checking in the ticket in a scanned QR payload. Awaiting it admits the ticket once:
    /// a second scan, at any gate on any server, fails with
    /// [`Error::AlreadyCheckedIn`](crate::Error::AlreadyCheckedIn), saying when and where.
    ///
    /// ```no_run
    /// # async fn example(scanned: &str) -> laravel::Result<()> {
    /// let ticket = laravel_ticketing::Tickets::check_in(scanned).at_gate("A").await?;
    /// # Ok(()) }
    /// ```
    pub const fn check_in(payload: &str) -> CheckIn<'_> {
        CheckIn::new(payload)
    }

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
        for id in payments::due_webhooks(BATCH).await? {
            if let Some(Ok(())) = payments::handle(&id).await? {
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
