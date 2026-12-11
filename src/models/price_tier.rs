use laravel::model::{BelongsTo, model};
use laravel::time::Timestamp;

use crate::{Money, TicketType};

/// A price for a sale window, such as early bird until a date. When a ticket type has tiers, it
/// sells only while one is on, at the price of the one that started last; without tiers, it sells
/// at its own price. Windows are read with the database's clock.
///
/// ```no_run
/// use laravel_ticketing::{Money, TicketType};
///
/// # async fn example(ga: TicketType, cutoff: laravel::time::Timestamp) -> laravel::Result<()> {
/// ga.price_tiers().create().name("Early bird").price(Money::of("39.00", "USD")?).ends_at(cutoff).await?;
/// ga.price_tiers().create().name("Regular").price(Money::of("49.00", "USD")?).starts_at(cutoff).await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_price_tiers")]
#[non_exhaustive]
pub struct PriceTier {
    pub id: i64,
    pub ticket_type_id: i64,
    pub name: String,
    #[embed]
    pub price: Money,
    /// When the tier goes on sale, or `None` for from the start.
    pub starts_at: Option<Timestamp>,
    /// When the tier stops selling, or `None` for never.
    pub ends_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub ticket_type: BelongsTo<TicketType>,
}
