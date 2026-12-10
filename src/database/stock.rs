//! The stock counters, `sold` and `held`, on a ticket type and its pool. Each change is one
//! conditional update, run in the caller's transaction, ticket type first and pool second so two
//! transactions never wait on each other's rows.

use laravel::db::{self, col, values};

use crate::TicketType;

const TYPES: &str = "ticketing_ticket_types";
const POOLS: &str = "ticketing_pools";
const PURCHASES: &str = "ticketing_purchases";
const EVENT_PURCHASES: &str = "ticketing_event_purchases";

/// Where a hold's stock comes from: a ticket type, and the pool it shares, if any.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stock {
    pub ticket_type: i64,
    pub pool: Option<i64>,
}

/// Which counter ran short when stock couldn't be taken.
#[derive(Debug)]
pub(crate) enum Short {
    TicketType,
    Pool(i64),
}

impl Stock {
    /// The ticket type's stock, and its pool's.
    pub(crate) const fn of(ticket_type: &TicketType) -> Self {
        Self {
            ticket_type: ticket_type.id,
            pool: ticket_type.pool_id,
        }
    }

    /// Move `quantity` from available to held, if that many are available on both.
    pub(crate) async fn hold(self, quantity: i64) -> laravel::Result<Result<(), Short>> {
        self.take(quantity, "held").await
    }

    /// Move `quantity` from available to sold, for a payment whose hold had already given its
    /// stock back.
    pub(crate) async fn sell(self, quantity: i64) -> laravel::Result<Result<(), Short>> {
        self.take(quantity, "sold").await
    }

    async fn take(self, quantity: i64, column: &'static str) -> laravel::Result<Result<(), Short>> {
        let available = db::raw!("capacity - sold - held >= {quantity}");
        let taken = db::table(TYPES)
            .filter(col("id").eq(self.ticket_type))
            .filter(available.clone())
            .increment(column, quantity)
            .await?;
        if taken == 0 {
            return Ok(Err(Short::TicketType));
        }
        if let Some(pool) = self.pool {
            let taken = db::table(POOLS)
                .filter(col("id").eq(pool))
                .filter(available)
                .increment(column, quantity)
                .await?;
            if taken == 0 {
                return Ok(Err(Short::Pool(pool)));
            }
        }
        Ok(Ok(()))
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
}

/// Which of a user's limits a hold would pass, and what they had of it.
#[derive(Debug)]
pub(crate) enum OverLimit {
    TicketType { already: i64 },
    Event { already: i64 },
}

/// Count `quantity` more against a user's limits, the ticket type's and then its event's, unless
/// `limited` and it would pass one. Each count is a row of its own, unique per user, and one
/// conditional update.
pub(crate) async fn count_purchase(
    ticket_type: &TicketType,
    user: i64,
    quantity: i64,
    limited: bool,
) -> laravel::Result<Result<(), OverLimit>> {
    db::table(PURCHASES)
        .insert_or_ignore(values! { ticket_type_id: ticket_type.id, user_id: user, quantity: 0 })
        .await?;
    let mine = db::table(PURCHASES)
        .filter(col("ticket_type_id").eq(ticket_type.id) & col("user_id").eq(user));
    let within = (ticket_type.max_per_user)
        .filter(|_| limited)
        .map(|max| col("quantity").le(max - quantity));
    if mine
        .clone()
        .filter(within)
        .increment("quantity", quantity)
        .await?
        == 0
    {
        let already: Option<i64> = mine.value("quantity").await?;
        return Ok(Err(OverLimit::TicketType {
            already: already.unwrap_or(0),
        }));
    }
    let event = ticket_type.event_id;
    db::table(EVENT_PURCHASES)
        .insert_or_ignore(values! { event_id: event, user_id: user, quantity: 0 })
        .await?;
    let mine =
        db::table(EVENT_PURCHASES).filter(col("event_id").eq(event) & col("user_id").eq(user));
    // The event's limit as the database has it now, so one set after sales began counts too...
    let within = limited.then(|| {
        db::raw!(
            "quantity + {quantity} <= COALESCE((SELECT max_per_user FROM ticketing_events WHERE id = {event}), quantity + {quantity})"
        )
    });
    if mine
        .clone()
        .filter(within)
        .increment("quantity", quantity)
        .await?
        == 0
    {
        let already: Option<i64> = mine.value("quantity").await?;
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
