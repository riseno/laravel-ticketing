use std::collections::HashMap;

use laravel::db::{self, col};
use serde::Serialize;

use crate::{Event, Money, SeatStatus, Section, TicketType};

/// An event's venue for a seat picker: its sections, their rows from the front, and each row's
/// seats from the left, with where to draw them and whether, as what and for how much they're on
/// sale. It serializes to JSON, so a handler returns `Json(map)`.
///
/// ```no_run
/// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
/// let map = concert.seat_map().await?;
/// for section in &map.sections {
///     for row in &section.rows {
///         let free = row.seats.iter().filter(|seat| seat.is_available()).count();
///         println!("{} row {}: {free} free", section.name, row.name);
///     }
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SeatMap {
    pub event_id: i64,
    pub venue_id: Option<i64>,
    pub sections: Vec<MapSection>,
}

/// A section of a [`SeatMap`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct MapSection {
    pub id: i64,
    pub name: String,
    pub rows: Vec<MapRow>,
}

/// A row of a [`MapSection`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct MapRow {
    pub name: String,
    pub seats: Vec<MapSeat>,
}

/// A seat of a [`MapRow`]: its id for [`TicketType::hold_seats`](crate::TicketType::hold_seats), where
/// it is, and for an event that sells it, its ticket type, price and status.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct MapSeat {
    pub id: i64,
    pub number: String,
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub accessible: bool,
    pub companion: bool,
    /// `None` when the event doesn't sell it.
    pub ticket_type_id: Option<i64>,
    /// Its own price, or else its ticket type's now.
    pub price: Option<Money>,
    pub status: Option<SeatStatus>,
}

impl MapSeat {
    /// Whether it's on sale and nobody holds it.
    ///
    /// ```no_run
    /// # fn example(seat: &laravel_ticketing::MapSeat) {
    /// let free = seat.is_available();
    /// # }
    /// ```
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.status == Some(SeatStatus::Available)
    }
}

impl Event {
    /// The event's [`SeatMap`], for a seat picker: every seat of its venue, and for each it sells,
    /// its ticket type, price and status now.
    ///
    /// ```no_run
    /// use laravel::prelude::*;
    ///
    /// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
    /// let map = concert.seat_map().await?;
    /// let json = serde_json::to_string(&map)?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn seat_map(&self) -> laravel::Result<SeatMap> {
        let mut map = SeatMap {
            event_id: self.id,
            venue_id: self.venue_id,
            sections: Vec::new(),
        };
        let Some(venue) = self.venue_id else {
            return Ok(map);
        };
        #[derive(db::FromRow)]
        struct Row {
            id: i64,
            section_id: i64,
            row: String,
            number: String,
            label: String,
            x: f64,
            y: f64,
            accessible: bool,
            companion: bool,
            ticket_type_id: Option<i64>,
            price: Option<i64>,
            status: Option<SeatStatus>,
        }
        let rows: Vec<Row> = db::table("ticketing_seats as s")
            .left_join(
                "ticketing_event_seats as es",
                col("es.seat_id").eq(col("s.id")) & col("es.event_id").eq(self.id),
            )
            .select([
                "s.id",
                "s.section_id",
                "s.row",
                "s.number",
                "s.label",
                "s.x",
                "s.y",
                "s.accessible",
                "s.companion",
                "es.ticket_type_id",
                "es.price",
                "es.status",
            ])
            .filter(col("s.venue_id").eq(venue))
            .order_by("s.section_id")
            .order_by("s.row_index")
            .order_by("s.position")
            .get()
            .await?;
        let mut prices = HashMap::new();
        for ticket_type in self
            .ticket_types()
            .filter(TicketType::seated.eq(true))
            .get()
            .await?
        {
            if let Some(price) = ticket_type.current_price().await? {
                prices.insert(ticket_type.id, price);
            }
        }
        for section in Section::query()
            .filter(Section::venue_id.eq(venue))
            .order_by(Section::id)
            .get()
            .await?
        {
            map.sections.push(MapSection {
                id: section.id,
                name: section.name,
                rows: Vec::new(),
            });
        }
        for row in rows {
            let price = row.ticket_type_id.and_then(|ticket_type| {
                let price = prices.get(&ticket_type)?;
                Some(
                    row.price
                        .map_or_else(|| price.clone(), |own| price.with_amount(own)),
                )
            });
            let seat = MapSeat {
                id: row.id,
                number: row.number,
                label: row.label,
                x: row.x,
                y: row.y,
                accessible: row.accessible,
                companion: row.companion,
                ticket_type_id: row.ticket_type_id,
                price,
                status: row.status,
            };
            let Some(section) = map
                .sections
                .iter_mut()
                .find(|section| section.id == row.section_id)
            else {
                continue;
            };
            match section.rows.last_mut() {
                Some(last) if last.name == row.row => last.seats.push(seat),
                _ => section.rows.push(MapRow {
                    name: row.row,
                    seats: vec![seat],
                }),
            }
        }
        Ok(map)
    }
}
