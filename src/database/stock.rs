//! The stock counters, `sold` and `held`, on a ticket type and its pool. Each change is one
//! conditional update, run in the caller's transaction, ticket type first and pool second so two
//! transactions never wait on each other's rows.

use laravel::db::{self, col, values};

use crate::TicketType;

pub(crate) const TYPES: &str = "ticketing_ticket_types";
const POOLS: &str = "ticketing_pools";
const PURCHASES: &str = "ticketing_purchases";
const EVENT_PURCHASES: &str = "ticketing_event_purchases";

/// Where a hold's stock comes from: a ticket type, and the pool it shares, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Stock {
    pub ticket_type: i64,
    pub pool: Option<i64>,
    /// Whether the ticket type has seats. Taking stock checks it, the pool and the limits per
    /// order and per user against the ticket type's row: a hold made with the ticket type as it
    /// was before one of them changed takes none.
    pub seated: bool,
    pub max_per_order: Option<i64>,
    pub max_per_user: Option<i64>,
}

impl Stock {
    /// The ticket type's stock, and its pool's.
    pub(crate) const fn of(ticket_type: &TicketType) -> Self {
        Self {
            ticket_type: ticket_type.id,
            pool: ticket_type.pool_id,
            seated: ticket_type.seated,
            max_per_order: ticket_type.max_per_order,
            max_per_user: ticket_type.max_per_user,
        }
    }

    /// Whether the ticket type's row still has the pool, seats and limits this stock was taken
    /// with, by the database.
    pub(crate) fn unchanged(self) -> db::Condition {
        let is = |column: &str, value: Option<i64>| match value {
            Some(value) => col(column).eq(value),
            None => col(column).is_null(),
        };
        col("seated").eq(self.seated)
            & is("pool_id", self.pool)
            & is("max_per_order", self.max_per_order)
            & is("max_per_user", self.max_per_user)
    }

    /// Move `quantity` from available to held, if that many are available on both, and with
    /// `outside`, only while that event's sale has no waiting room. Says whether it did; when it
    /// didn't, neither counter changed.
    pub(crate) async fn hold(self, quantity: i64, outside: Option<i64>) -> laravel::Result<bool> {
        self.take(quantity, "held", outside).await
    }

    /// Move `quantity` from available to sold, for a payment whose hold had already given its
    /// stock back. Says whether it did, as [`Stock::hold`] does.
    pub(crate) async fn sell(self, quantity: i64) -> laravel::Result<bool> {
        self.take(quantity, "sold", None).await
    }

    async fn take(
        self,
        quantity: i64,
        column: &'static str,
        outside: Option<i64>,
    ) -> laravel::Result<bool> {
        let available = db::raw!("capacity - sold - held >= {quantity}");
        let queue = outside.map(|event| {
            db::raw!("NOT EXISTS (SELECT 1 FROM ticketing_waiting_rooms WHERE event_id = {event})")
        });
        for (table, id) in self.rows() {
            let taken = db::table(table)
                .filter(col("id").eq(id))
                .filter(available.clone())
                .filter((table == TYPES).then(|| self.unchanged()))
                .filter(queue.clone().filter(|_| table == TYPES))
                .increment(column, quantity)
                .await?;
            if taken == 0 {
                // The pool ran short after the ticket type gave: the ticket type takes it back...
                if table == POOLS {
                    db::table(TYPES)
                        .filter(col("id").eq(self.ticket_type))
                        .decrement(column, quantity)
                        .await?;
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What's left to take: the ticket type's, or its pool's if that's less. With `lock`, both
    /// rows stay locked until the transaction ends, taken by a write as every other change to them
    /// takes them: PostgreSQL's `FOR UPDATE` would also wait on the key-share locks its foreign key
    /// checks put on the pool, and two transactions waiting on each other's would deadlock.
    pub(crate) async fn available(self, lock: bool) -> laravel::Result<i64> {
        let (left, pool) = self.left(lock).await?;
        Ok(pool.map_or(left, |pool| left.min(pool)))
    }

    /// What's left of the ticket type, and of its pool, read as [`Stock::available`] reads them.
    pub(crate) async fn left(self, lock: bool) -> laravel::Result<(i64, Option<i64>)> {
        let mut left = Vec::with_capacity(2);
        for (table, id) in self.rows() {
            let mut row = db::table(table).filter(col("id").eq(id));
            if lock {
                row.clone().update(values! { held: col("held") }).await?;
                // A locking read sees what's committed, where MySQL's plain read would see the
                // transaction's snapshot...
                row = row.shared_lock();
            }
            let available: Option<i64> = row.value(db::raw!("capacity - sold - held")).await?;
            left.push(available.unwrap_or(0).max(0));
        }
        Ok((left[0], left.get(1).copied()))
    }

    /// Give `quantity` held back to available, as a hold expires or is released.
    pub(crate) async fn release(self, quantity: i64) -> laravel::Result<()> {
        for (table, id) in self.rows() {
            db::table(table)
                .filter(col("id").eq(id) & col("held").ge(quantity))
                .decrement("held", quantity)
                .await?;
        }
        Ok(())
    }

    /// Move `quantity` held to sold, as a hold is paid for.
    pub(crate) async fn convert(self, quantity: i64) -> laravel::Result<()> {
        for (table, id) in self.rows() {
            db::table(table)
                .filter(col("id").eq(id) & col("held").ge(quantity))
                .update(values! { held: col("held") - quantity, sold: col("sold") + quantity })
                .await?;
        }
        Ok(())
    }

    /// Give `quantity` sold back to available, as an order is refunded or cancelled.
    pub(crate) async fn restock(self, quantity: i64) -> laravel::Result<()> {
        for (table, id) in self.rows() {
            db::table(table)
                .filter(col("id").eq(id) & col("sold").ge(quantity))
                .decrement("sold", quantity)
                .await?;
        }
        Ok(())
    }

    /// The ticket type's row, then the pool's.
    fn rows(self) -> impl Iterator<Item = (&'static str, i64)> {
        std::iter::once((TYPES, self.ticket_type)).chain(self.pool.map(|pool| (POOLS, pool)))
    }

    /// Lock the ticket type's row until the transaction ends, so the waitlist is offered one
    /// transaction at a time.
    pub(crate) async fn lock(self) -> laravel::Result<()> {
        db::table(TYPES)
            .filter(col("id").eq(self.ticket_type))
            .update(values! { held: col("held") })
            .await?;
        Ok(())
    }

    /// Lock the rows of several stocks, given in ticket type id order, until the transaction
    /// ends, before any of them changes: every ticket type's, then every pool's. Every
    /// transaction that changes one stock changes its ticket type before its pool, so with
    /// several taken in this order, no two transactions wait on each other's rows. Without pools,
    /// changing them in the order given is that order, so it locks nothing.
    pub(crate) async fn lock_all(stocks: &[Self]) -> laravel::Result<()> {
        let mut pools: Vec<i64> = stocks.iter().filter_map(|stock| stock.pool).collect();
        if pools.is_empty() {
            return Ok(());
        }
        let mut types: Vec<i64> = stocks.iter().map(|stock| stock.ticket_type).collect();
        for ids in [&mut types, &mut pools] {
            ids.sort_unstable();
            ids.dedup();
        }
        let types = types.into_iter().map(|id| (TYPES, id));
        for (table, id) in types.chain(pools.into_iter().map(|id| (POOLS, id))) {
            db::table(table)
                .filter(col("id").eq(id))
                .update(values! { held: col("held") })
                .await?;
        }
        Ok(())
    }
}

/// Which of a user's limits a hold would pass, and what they had of it.
#[derive(Debug)]
pub(crate) enum OverLimit {
    TicketType { already: i64 },
    Event { already: i64 },
}

/// Count `quantity` more against a user's limits, the ticket type's and then its event's, unless
/// `limited` and it would pass one. Each count is a row of its own, unique per user, and one
/// conditional update. A refusal counts nothing, so a batch can carry on past it.
pub(crate) async fn count_purchase(
    ticket_type: &TicketType,
    user: i64,
    quantity: i64,
    limited: bool,
) -> laravel::Result<Result<(), OverLimit>> {
    db::table(PURCHASES)
        .insert_or_ignore(values! { ticket_type_id: ticket_type.id, user_id: user, quantity: 0 })
        .await?;
    let of_type = db::table(PURCHASES)
        .filter(col("ticket_type_id").eq(ticket_type.id) & col("user_id").eq(user));
    let within = (ticket_type.max_per_user)
        .filter(|_| limited)
        .map(|max| col("quantity").le(max - quantity));
    if of_type
        .clone()
        .filter(within)
        .increment("quantity", quantity)
        .await?
        == 0
    {
        let already: Option<i64> = of_type.value("quantity").await?;
        return Ok(Err(OverLimit::TicketType {
            already: already.unwrap_or(0),
        }));
    }
    let event = ticket_type.event_id;
    db::table(EVENT_PURCHASES)
        .insert_or_ignore(values! { event_id: event, user_id: user, quantity: 0 })
        .await?;
    let of_event =
        db::table(EVENT_PURCHASES).filter(col("event_id").eq(event) & col("user_id").eq(user));
    // The event's limit as the database has it now, so one set after sales began counts too...
    let within = limited.then(|| {
        db::raw!(
            "quantity + {quantity} <= COALESCE((SELECT max_per_user FROM ticketing_events WHERE id = {event}), quantity + {quantity})"
        )
    });
    if of_event
        .clone()
        .filter(within)
        .increment("quantity", quantity)
        .await?
        == 0
    {
        let already: Option<i64> = of_event.value("quantity").await?;
        of_type.decrement("quantity", quantity).await?;
        return Ok(Err(OverLimit::Event {
            already: already.unwrap_or(0),
        }));
    }
    Ok(Ok(()))
}

/// Count `quantity` fewer against a user's limits, as a hold ends unpaid or tickets are refunded.
pub(crate) async fn uncount_purchase(
    ticket_type: &TicketType,
    user: i64,
    quantity: i64,
) -> laravel::Result<()> {
    db::table(PURCHASES)
        .filter(col("ticket_type_id").eq(ticket_type.id) & col("user_id").eq(user))
        .filter(col("quantity").ge(quantity))
        .decrement("quantity", quantity)
        .await?;
    db::table(EVENT_PURCHASES)
        .filter(col("event_id").eq(ticket_type.event_id) & col("user_id").eq(user))
        .filter(col("quantity").ge(quantity))
        .decrement("quantity", quantity)
        .await?;
    Ok(())
}
