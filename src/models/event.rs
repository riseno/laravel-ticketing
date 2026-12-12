use laravel::db::{self, Driver, col, values};
use laravel::model::{BelongsTo, HasMany, Hooks, model};
use laravel::time::Timestamp;

use crate::database::latest;
use crate::models::order::ORDERS;
use crate::{Bundle, Error, Fee, Pool, PromoCode, TaxRate, TicketType, Venue};

/// Something people buy tickets to: a concert, a conference, a museum's day. Its ticket types,
/// pools and promo codes are created through it. One with orders can't be deleted, as their
/// payments, refunds and tickets are kept: `delete` fails with [`Error::NotDeletable`]. Its
/// `deleting` hook deletes it, in the transaction that checks, so `Event::destroy` counts none,
/// though `Deleted` still fires.
///
/// ```no_run
/// use laravel::prelude::*;
/// use laravel_ticketing::{Event, Money};
///
/// # async fn example(starts: laravel::time::Timestamp) -> laravel::Result<()> {
/// let concert = Event::create().name("Rust Fest").starts_at(starts).max_per_user(8).await?;
/// let ga = concert
///     .ticket_types()
///     .create()
///     .name("General admission")
///     .capacity(500)
///     .price(Money::of("49.00", "USD")?)
///     .await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_events", hooks)]
#[non_exhaustive]
pub struct Event {
    pub id: i64,
    pub name: String,
    pub starts_at: Option<Timestamp>,
    pub ends_at: Option<Timestamp>,
    /// The most one user may hold and buy of the event's tickets, of every type together, beside
    /// each type's own `max_per_user`.
    pub max_per_user: Option<i64>,
    /// Where it is, for an event with seats, which adding seats sets when it's unset.
    pub venue_id: Option<i64>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub venue: BelongsTo<Option<Venue>>,

    /// What a ticket to the event is: general admission, VIP, a 10:00 slot.
    #[has_many]
    pub ticket_types: HasMany<TicketType>,
    /// Capacities that several ticket types share, such as the venue's.
    #[has_many]
    pub pools: HasMany<Pool>,
    /// Discounts, each with an optional limit on its uses.
    #[has_many]
    pub promo_codes: HasMany<PromoCode>,
    /// Ticket types sold together, at a price of their own.
    #[has_many]
    pub bundles: HasMany<Bundle>,
    /// The taxes on its ticket types, those without rates of their own.
    #[has_many]
    pub tax_rates: HasMany<TaxRate>,
    /// The booking fees on its orders.
    #[has_many]
    pub fees: HasMany<Fee>,
}

impl Hooks for Event {
    async fn deleting(&self) -> laravel::Result<()> {
        // Checked and deleted with the event's row locked, which an order made at once waits for,
        // and then finds deleted or is found; the delete after the hook finds it gone.
        let id = self.id;
        db::transaction_with_attempts(5, async |_| {
            lock(id).await?;
            if latest(db::table(ORDERS).filter(col("event_id").eq(id)))?
                .exists()
                .await?
            {
                return Err(Error::NotDeletable {
                    name: self.name.clone(),
                }
                .into());
            }
            Self::query().filter(Self::id.eq(id)).delete().await?;
            Ok(())
        })
        .await
    }
}

/// Lock the event's row until the transaction ends, which [`share`] waits for: `FOR UPDATE`, as
/// PostgreSQL's key share doesn't wait for an update's lock, and on SQLite, a write, as it has one
/// writer.
pub(crate) async fn lock(id: i64) -> laravel::Result<()> {
    let row = db::table("ticketing_events").filter(col("id").eq(id));
    match db::default_connection()?.driver() {
        Driver::Sqlite => {
            row.update(values! { name: col("name") }).await?;
        }
        _ => {
            row.lock_for_update().value::<i64>("id").await?;
        }
    }
    Ok(())
}

/// Lock the event's row against [`lock`] until the transaction ends, first in a transaction that
/// makes an order, so it reads its hold's parts after an event or a ticket type deleted at once,
/// as MySQL's first read fixes what the transaction sees. On SQLite the hold's lock, a write,
/// waits for the delete's.
pub(crate) async fn share(id: i64) -> laravel::Result<()> {
    if db::default_connection()?.driver() != Driver::Sqlite {
        let row = db::table("ticketing_events").filter(col("id").eq(id));
        row.shared_lock().value::<i64>("id").await?;
    }
    Ok(())
}
