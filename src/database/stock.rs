//! The stock counters, `sold` and `held`, on a ticket type and its pool. Each change is one
//! conditional update, run in the caller's transaction, ticket type first and pool second so two
//! transactions never wait on each other's rows.

use laravel::db::{self, col, values};

use crate::TicketType;

const TYPES: &str = "ticketing_ticket_types";
const POOLS: &str = "ticketing_pools";
const PURCHASES: &str = "ticketing_purchases";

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

/// Count `quantity` more against a user's limit for a ticket type, unless it would pass `max`.
/// Returns what they had when it would.
pub(crate) async fn count_purchase(
    ticket_type: i64,
    user: i64,
    quantity: i64,
    max: Option<i64>,
) -> laravel::Result<Result<(), i64>> {
    db::table(PURCHASES)
        .insert_or_ignore(values! { ticket_type_id: ticket_type, user_id: user, quantity: 0 })
        .await?;
    let mut query = db::table(PURCHASES)
        .filter(col("ticket_type_id").eq(ticket_type) & col("user_id").eq(user));
    if let Some(max) = max {
        let within = max - quantity;
        query = query.filter(col("quantity").le(within));
    }
    if query.increment("quantity", quantity).await? > 0 {
        return Ok(Ok(()));
    }
    let already: Option<i64> = db::table(PURCHASES)
        .filter(col("ticket_type_id").eq(ticket_type) & col("user_id").eq(user))
        .value("quantity")
        .await?;
    Ok(Err(already.unwrap_or(0)))
}

/// Count `quantity` fewer against a user's limit, as a hold ends unpaid or an order is refunded.
pub(crate) async fn uncount_purchase(
    ticket_type: i64,
    user: i64,
    quantity: i64,
) -> laravel::Result<()> {
    db::table(PURCHASES)
        .filter(
            col("ticket_type_id").eq(ticket_type)
                & col("user_id").eq(user)
                & col("quantity").ge(quantity),
        )
        .decrement("quantity", quantity)
        .await?;
    Ok(())
}
