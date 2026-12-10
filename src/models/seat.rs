use laravel::model::model;
use laravel::time::Timestamp;

/// A seat in a row of a [`Section`](crate::Section).
/// [`Section::add_row`](crate::Section::add_row) makes them, and
/// [`TicketType::add_seats`](crate::TicketType::add_seats) puts them on sale for an event.
///
/// `x` and `y` place it in its section for a seat map, the front row at `y = 0` and the middle of
/// each row at `x = 0`; `rank` orders the best seats first, by row and then by how near the
/// middle it is. Update them to draw or rank a venue your own way.
///
/// ```no_run
/// use laravel_ticketing::Seat;
///
/// # async fn example(stalls: laravel_ticketing::Section) -> laravel::Result<()> {
/// for seat in stalls.seats().get().await? {
///     println!("{} at ({}, {})", seat.label, seat.x, seat.y);
/// }
/// # Ok(()) }
/// ```
#[model(table = "ticketing_seats")]
#[non_exhaustive]
pub struct Seat {
    pub id: i64,
    pub venue_id: i64,
    pub section_id: i64,
    /// Its row's name, such as `A`.
    pub row: String,
    /// Its number in the row, such as `12`.
    pub number: String,
    /// What a ticket prints: `Stalls, row A, seat 12`.
    pub label: String,
    /// Its row's place in the section, from 0 at the front.
    pub row_index: i64,
    /// Its place in the row, from 0, so seats side by side are one apart.
    pub position: i64,
    /// How good it is, lower first, which best-available picking goes by.
    pub rank: i64,
    /// A space for someone who needs one, such as a wheelchair user.
    #[default]
    pub accessible: bool,
    /// Beside an accessible seat, for a companion.
    #[default]
    pub companion: bool,
    pub x: f64,
    pub y: f64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}
