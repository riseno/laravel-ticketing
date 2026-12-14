//! The stock counters, `sold` and `held`, on a ticket type and its pool. Each change is one
//! conditional update, run in the caller's transaction, ticket type first and pool second so two
//! transactions never wait on each other's rows.

use std::collections::{BTreeMap, BTreeSet};

use laravel::db::{self, Values, col, values};

use crate::TicketType;
use crate::database::latest;

pub(crate) const TYPES: &str = "ticketing_ticket_types";
const POOLS: &str = "ticketing_pools";
const EVENTS: &str = "ticketing_events";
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
        if stocks.iter().all(|stock| stock.pool.is_none()) {
            return Ok(());
        }
        Self::lock_every(stocks).await
    }

    /// Lock the rows of several stocks, given in any order, as [`Stock::lock_all`] does, with or
    /// without pools: for a transaction that changes them in an order of its own, as one ending
    /// several holds does.
    pub(crate) async fn lock_every(stocks: &[Self]) -> laravel::Result<()> {
        let mut pools: Vec<i64> = stocks.iter().filter_map(|stock| stock.pool).collect();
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

/// A batch's counts against its buyers' limits, the ticket types' and their event's, a row each,
/// unique per user: read once before its holds share out their stock, counted in memory hold by
/// hold in the order they came, as one by one they would be, and written once, a statement per
/// table. A ticket type's counts change only under its row lock, which the batch holds; the
/// event's, which holds of its other ticket types change too, are locked first when its limit
/// rests on them, after the admissions, as every transaction takes them in that order.
pub(crate) struct Purchases {
    event: i64,
    /// The event's limit per user, as the database had it.
    event_max: Option<i64>,
    /// Each user's count of each ticket type, by ticket type and user, and of the event, by user.
    of_types: BTreeMap<(i64, i64), Count>,
    of_event: BTreeMap<i64, Count>,
}

/// A user's count: what they had, read where a limit needs it, and what the batch counts on top.
#[derive(Clone, Copy, Default)]
struct Count {
    had: i64,
    counted: i64,
}

impl Count {
    const fn now(self) -> i64 {
        self.had + self.counted
    }
}

impl Purchases {
    /// Read what `buyers`, each a ticket type of one event and a user, have counted, where a limit
    /// needs it, the event's locked first.
    pub(crate) async fn read(buyers: &[(&TicketType, i64)]) -> laravel::Result<Self> {
        let mut purchases = Self {
            event: buyers
                .first()
                .map_or(0, |(ticket_type, _)| ticket_type.event_id),
            event_max: None,
            of_types: BTreeMap::new(),
            of_event: BTreeMap::new(),
        };
        if buyers.is_empty() {
            return Ok(purchases);
        }
        let event = purchases.event;
        // The event's limit as the database has it now, so one set after sales began counts too...
        purchases.event_max = db::table(EVENTS)
            .filter(col("id").eq(event))
            .value("max_per_user")
            .await?;
        let mut limited: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (ticket_type, user) in buyers {
            if ticket_type.max_per_user.is_some() {
                limited.entry(ticket_type.id).or_default().push(*user);
            }
        }
        for (ticket_type, users) in limited {
            let rows: Vec<(i64, i64)> = latest(
                db::table(PURCHASES)
                    .select(["user_id", "quantity"])
                    .filter(col("ticket_type_id").eq(ticket_type) & col("user_id").is_in(users)),
            )?
            .get()
            .await?;
            for (user, had) in rows {
                let count = Count { had, counted: 0 };
                purchases.of_types.insert((ticket_type, user), count);
            }
        }
        if purchases.event_max.is_some() {
            let users: BTreeSet<i64> = buyers.iter().map(|(_, user)| *user).collect();
            // Adding nothing takes each row's lock, in user order, as the write does...
            add(
                EVENT_PURCHASES,
                ("event_id", event),
                users.iter().map(|user| (*user, 0)),
            )
            .await?;
            let rows: Vec<(i64, i64)> = latest(
                db::table(EVENT_PURCHASES)
                    .select(["user_id", "quantity"])
                    .filter(col("event_id").eq(event) & col("user_id").is_in(users)),
            )?
            .get()
            .await?;
            for (user, had) in rows {
                purchases.of_event.insert(user, Count { had, counted: 0 });
            }
        }
        Ok(purchases)
    }

    /// Count `quantity` more of the ticket type for the user, unless it would pass the ticket
    /// type's limit or then the event's: that one, with what the user had, which counts nothing.
    pub(crate) fn count(
        &mut self,
        ticket_type: &TicketType,
        user: i64,
        quantity: i64,
    ) -> Result<(), OverLimit> {
        let key = (ticket_type.id, user);
        let already = self.of_types.get(&key).copied().unwrap_or_default().now();
        if (ticket_type.max_per_user).is_some_and(|max| already.saturating_add(quantity) > max) {
            return Err(OverLimit::TicketType { already });
        }
        let already = self.of_event.get(&user).copied().unwrap_or_default().now();
        if (self.event_max).is_some_and(|max| already.saturating_add(quantity) > max) {
            return Err(OverLimit::Event { already });
        }
        self.add(ticket_type, user, quantity);
        Ok(())
    }

    /// Count `quantity` fewer of what [`count`](Self::count) counted, for a hold refused after.
    pub(crate) fn uncount(&mut self, ticket_type: &TicketType, user: i64, quantity: i64) {
        self.add(ticket_type, user, -quantity);
    }

    fn add(&mut self, ticket_type: &TicketType, user: i64, quantity: i64) {
        let of_type = self.of_types.entry((ticket_type.id, user)).or_default();
        of_type.counted += quantity;
        self.of_event.entry(user).or_default().counted += quantity;
    }

    /// Write what the batch counted: a statement for each ticket type, and one for the event.
    pub(crate) async fn write(&self) -> laravel::Result<()> {
        let mut of_types: BTreeMap<i64, Vec<(i64, i64)>> = BTreeMap::new();
        for (&(ticket_type, user), count) in &self.of_types {
            if count.counted != 0 {
                of_types
                    .entry(ticket_type)
                    .or_default()
                    .push((user, count.counted));
            }
        }
        for (ticket_type, counts) in of_types {
            add(PURCHASES, ("ticket_type_id", ticket_type), counts).await?;
        }
        let of_event = self.of_event.iter().filter(|(_, count)| count.counted != 0);
        add(
            EVENT_PURCHASES,
            ("event_id", self.event),
            of_event.map(|(user, count)| (*user, count.counted)),
        )
        .await
    }
}

/// Add each `(user, n)` to the user's row of `table` for `(column, id)`, inserting the rows that
/// aren't there, in one statement, which takes the rows' locks in the order given.
async fn add(
    table: &str,
    (column, id): (&str, i64),
    counts: impl IntoIterator<Item = (i64, i64)>,
) -> laravel::Result<()> {
    let rows: Vec<Values> = counts
        .into_iter()
        .map(|(user, n)| {
            Values::new()
                .set(column, id)
                .set("user_id", user)
                .set("quantity", n)
        })
        .collect();
    db::table(table)
        .upsert(
            rows,
            [column, "user_id"],
            values! { quantity: col(format!("{table}.quantity")) + db::excluded("quantity") },
        )
        .await?;
    Ok(())
}

/// Count `quantity` more against a user's limits, the ticket type's and then its event's, unless
/// it would pass one, in the caller's transaction after the ticket type's row changed, as a batch
/// of one: see [`Purchases`]. A refusal counts nothing.
pub(crate) async fn count_purchase(
    ticket_type: &TicketType,
    user: i64,
    quantity: i64,
) -> laravel::Result<Result<(), OverLimit>> {
    let mut purchases = Purchases::read(&[(ticket_type, user)]).await?;
    let counted = purchases.count(ticket_type, user, quantity);
    purchases.write().await?;
    Ok(counted)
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
