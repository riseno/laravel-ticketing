use laravel::db::{self, col};
use laravel::model::{BelongsTo, HasMany, Hooks, model};
use laravel::time::Timestamp;

use crate::models::order::ORDERS;
use crate::{Bundle, Error, Fee, Pool, PromoCode, TaxRate, TicketType, Venue};

/// Something people buy tickets to: a concert, a conference, a museum's day. Its ticket types,
/// pools and promo codes are created through it. One with orders can't be deleted, as their
/// payments, refunds and tickets are kept: `delete` fails with [`Error::NotDeletable`].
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
        let ordered = db::table(ORDERS).filter(col("event_id").eq(self.id));
        if ordered.exists().await? {
            return Err(Error::NotDeletable {
                name: self.name.clone(),
            }
            .into());
        }
        Ok(())
    }
}
