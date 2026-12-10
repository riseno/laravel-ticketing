//! The transactional outbox. A domain event is a row written in the transaction that made the
//! change, so it commits or rolls back with it. Publishing claims each row with a lease, dispatches
//! it, then marks it published: a crash before the mark leaves the row to publish again once the
//! lease runs out, so no event is lost, and the event's `id` lets consumers drop the repeat.

use laravel::db::{self, col, values};

use crate::database::clock;
use crate::events::{self, TicketingEvent};

const OUTBOX: &str = "ticketing_outbox";
const INBOX: &str = "ticketing_inbox";

/// How long a publisher has a row before another may take it, in seconds.
const LEASE: i64 = 60;

/// Write `event` to the outbox, in the caller's transaction.
pub(crate) async fn record<E: TicketingEvent>(event: &E) -> laravel::Result<()> {
    record_all(std::slice::from_ref(event)).await
}

/// Write `events` to the outbox in one insert, in the caller's transaction.
pub(crate) async fn record_all<E: TicketingEvent>(events: &[E]) -> laravel::Result<()> {
    let rows = events
        .iter()
        .map(|event| {
            Ok(values! {
                event_id: event.id(),
                name: E::NAME,
                payload: serde_json::to_string(event)?,
                created_at: clock::now()?,
            })
        })
        .collect::<laravel::Result<Vec<_>>>()?;
    db::table(OUTBOX).insert(rows).await?;
    Ok(())
}

/// A new event id: a ULID, which sorts by when it was made.
pub(crate) fn id() -> String {
    laravel::str::ulid().to_string()
}

#[derive(db::FromRow)]
struct Row {
    id: i64,
    name: String,
    payload: String,
}

/// The outbox: domain events waiting to be published, and the publisher.
///
/// A tick publishes every second on every server and queue worker, so most applications never
/// call it. `ticketing:outbox:publish` runs it once from a console.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// let published = laravel_ticketing::Outbox::publish().await?;
/// # Ok(()) }
/// ```
pub struct Outbox;

impl Outbox {
    /// Publish every event that's waiting, oldest first, and return how many were. Safe on every
    /// server at once: each row is claimed by one conditional update.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// let published = laravel_ticketing::Outbox::publish().await?;
    /// println!("published {published} events");
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read or written. A listener's failure is kept on the row,
    /// which is published again after a back-off, and doesn't stop the others.
    pub async fn publish() -> laravel::Result<usize> {
        let mut published = 0;
        loop {
            let rows: Vec<Row> = db::table(OUTBOX)
                .select(["id", "name", "payload"])
                .filter(col("published_at").is_null())
                .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
                .order_by("id")
                .limit(100)
                .get()
                .await?;
            if rows.is_empty() {
                return Ok(published);
            }
            let mut claimed_any = false;
            for row in rows {
                if !claim(row.id).await? {
                    continue;
                }
                claimed_any = true;
                match events::dispatch(&row.name, &row.payload).await {
                    Ok(()) => {
                        db::table(OUTBOX)
                            .filter(col("id").eq(row.id))
                            .update(
                                values! { published_at: clock::now()?, last_error: None::<String> },
                            )
                            .await?;
                        published += 1;
                    }
                    Err(error) => {
                        tracing::warn!(event = row.name, %error, "A ticketing event's listener failed");
                        db::table(OUTBOX)
                            .filter(col("id").eq(row.id))
                            .update(values! { last_error: error.to_string() })
                            .await?;
                    }
                }
            }
            if !claimed_any {
                return Ok(published);
            }
        }
    }

    /// How many events are waiting to be published.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// let waiting = laravel_ticketing::Outbox::pending().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn pending() -> laravel::Result<u64> {
        db::table(OUTBOX)
            .filter(col("published_at").is_null())
            .count()
            .await
    }
}

/// Take the row for one lease, unless it's published or another publisher has it.
async fn claim(id: i64) -> laravel::Result<bool> {
    let claimed = db::table(OUTBOX)
        .filter(col("id").eq(id) & col("published_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    Ok(claimed > 0)
}

/// The consumer's side of at-least-once delivery: run work for an event once per consumer.
///
/// ```no_run
/// use laravel::event::listener;
/// use laravel_ticketing::{Inbox, TicketIssued};
///
/// #[listener(queued)]
/// async fn email_ticket(issued: laravel::event::Event<TicketIssued>) -> laravel::Result<()> {
///     Inbox::once("email-ticket", &issued.id, async || {
///         // Email ticket issued.ticket_id...
///         Ok(())
///     })
///     .await?;
///     Ok(())
/// }
/// ```
pub struct Inbox;

impl Inbox {
    /// Run `work` unless `consumer` already ran it for `event_id`, and say whether it ran. The
    /// mark and the work's database writes commit together, so a failure leaves the event to try
    /// again. Work outside the database, such as an email, can still repeat after a crash between
    /// it and the commit.
    ///
    /// ```no_run
    /// # async fn example(event_id: &str) -> laravel::Result<()> {
    /// let ran = laravel_ticketing::Inbox::once("analytics", event_id, async || Ok(())).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns `work`'s error, or fails when the database can't be written.
    pub async fn once(
        consumer: &str,
        event_id: &str,
        work: impl AsyncFnOnce() -> laravel::Result<()>,
    ) -> laravel::Result<bool> {
        db::transaction(async |_| {
            let first = db::table(INBOX)
                .insert_or_ignore(
                    values! { consumer: consumer, event_id: event_id, created_at: clock::now()? },
                )
                .await?
                > 0;
            if first {
                work().await?;
            }
            Ok(first)
        })
        .await
    }
}
