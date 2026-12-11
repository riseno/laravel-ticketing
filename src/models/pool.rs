use laravel::model::{BelongsTo, model};
use laravel::time::Timestamp;

use crate::Event;

/// A capacity that several ticket types share, such as a venue that fits 800 whether they hold
/// general admission or VIP tickets. A hold takes stock from its ticket type and from its pool in
/// one transaction, so neither limit is passed.
///
/// ```no_run
/// use laravel_ticketing::{Event, Money};
///
/// # async fn example(concert: Event) -> laravel::Result<()> {
/// let venue = concert.pools().create().name("Venue").capacity(800).await?;
/// let ga = concert
///     .ticket_types()
///     .create()
///     .name("General admission")
///     .capacity(700)
///     .price(Money::of("49.00", "USD")?)
///     .pool(&venue)
///     .await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_pools")]
#[non_exhaustive]
pub struct Pool {
    pub id: i64,
    pub event_id: i64,
    pub name: String,
    pub capacity: i64,
    /// Paid for, kept up to date by the database.
    #[default]
    pub sold: i64,
    /// Set aside by holds that haven't been paid for or released yet.
    #[default]
    pub held: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub event: BelongsTo<Event>,
}

impl Pool {
    /// What's left to hold, as of when the pool was loaded.
    ///
    /// ```no_run
    /// # async fn example(venue: laravel_ticketing::Pool) -> laravel::Result<()> {
    /// let left = venue.fresh().await?.map_or(0, |venue| venue.available());
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub const fn available(&self) -> i64 {
        self.capacity - self.sold - self.held
    }
}
