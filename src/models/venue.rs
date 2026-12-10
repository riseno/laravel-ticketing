use laravel::model::{HasMany, model};
use laravel::time::Timestamp;

use crate::Section;

/// A place with seats, laid out once in [`Section`]s and rows of [`Seat`](crate::Seat)s, and
/// used by any number of events.
///
/// ```no_run
/// use laravel_ticketing::Venue;
///
/// # async fn example() -> laravel::Result<()> {
/// let hall = Venue::create().name("Town Hall").await?;
/// let stalls = hall.sections().create().name("Stalls").await?;
/// stalls.add_row("A", 1..=20).accessible([1, 2]).companion([3]).await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_venues")]
#[non_exhaustive]
pub struct Venue {
    pub id: i64,
    pub name: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    /// Its parts, such as the stalls and the balcony, in the order they were added.
    #[has_many]
    pub sections: HasMany<Section>,
}
