use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, model};
use laravel::prelude::*;
use serde::{Deserialize, Serialize};

use crate::database::seats::EVENT_SEATS;
use crate::database::stock::{Stock, TYPES};
use crate::{Error, Event, Money, Seat, Section, TicketType};

const EVENTS: &str = "ticketing_events";

/// Where a seat is in an event's sale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SeatStatus {
    /// On sale.
    Available,
    /// Set aside by a hold.
    Held,
    /// Paid for: a ticket has it.
    Sold,
}

/// A [`Seat`] on sale for an event, as one of a [`TicketType`]'s seats: one row per event and
/// seat, so a seat is sold once per event. [`TicketType::add_seats`] makes them, and holds,
/// payments and refunds move their `status`.
///
/// ```no_run
/// use laravel_ticketing::{EventSeat, SeatStatus};
///
/// # async fn example(reserved: laravel_ticketing::TicketType) -> laravel::Result<()> {
/// let left = reserved
///     .seats()
///     .filter(EventSeat::status.eq(SeatStatus::Available))
///     .count()
///     .await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_event_seats")]
#[non_exhaustive]
pub struct EventSeat {
    pub id: i64,
    pub event_id: i64,
    pub seat_id: i64,
    pub ticket_type_id: i64,
    /// How good the seat is for this event, lower first: its seat's `rank` when it went on sale.
    pub rank: i64,
    /// Its own price, in the minor units of its ticket type's currency, as [`Money::amount`]
    /// counts them, in place of the ticket type's.
    pub price: Option<i64>,
    pub status: SeatStatus,
    /// The hold that has it, or had it last.
    pub hold_id: Option<i64>,
    /// What it cost that hold.
    pub held_price: Option<i64>,

    #[belongs_to]
    pub seat: BelongsTo<Seat>,
}

impl TicketType {
    /// Start putting a section's seats on sale as this ticket type, one ticket each. Seats on sale
    /// for the event already are left as they are, so adding a section again adds the rest; the
    /// ticket type's `capacity` becomes its number of seats.
    ///
    /// ```no_run
    /// use laravel_ticketing::Money;
    ///
    /// # async fn example(reserved: laravel_ticketing::TicketType, stalls: laravel_ticketing::Section) -> laravel::Result<()> {
    /// reserved.add_seats(&stalls).rows(["A"]).price(Money::of("79.00", "USD")?).await?; // the front row
    /// reserved.add_seats(&stalls).await?; // the rest, at the ticket type's price
    /// # Ok(()) }
    /// ```
    pub fn add_seats<'a>(&'a self, section: &'a Section) -> AddSeats<'a> {
        AddSeats {
            ticket_type: self,
            section,
            rows: None,
            price: None,
        }
    }
}

/// Seats being put on sale: [`TicketType::add_seats`] starts it, and awaiting it returns how many
/// were added.
///
/// ```no_run
/// # async fn example(reserved: laravel_ticketing::TicketType, stalls: laravel_ticketing::Section) -> laravel::Result<()> {
/// let added = reserved.add_seats(&stalls).rows(["A", "B"]).await?;
/// # Ok(()) }
/// ```
#[must_use = "seats are put on sale only when it's awaited"]
pub struct AddSeats<'a> {
    ticket_type: &'a TicketType,
    section: &'a Section,
    rows: Option<Vec<String>>,
    price: Option<Money>,
}

impl AddSeats<'_> {
    /// Only the seats of these rows.
    ///
    /// ```no_run
    /// # async fn example(reserved: laravel_ticketing::TicketType, stalls: laravel_ticketing::Section) -> laravel::Result<()> {
    /// reserved.add_seats(&stalls).rows(["A", "B"]).await?;
    /// # Ok(()) }
    /// ```
    pub fn rows<R: Into<String>>(mut self, rows: impl IntoIterator<Item = R>) -> Self {
        self.rows = Some(rows.into_iter().map(Into::into).collect());
        self
    }

    /// Sell these seats at their own price, in place of the ticket type's and its tiers'.
    ///
    /// ```no_run
    /// use laravel_ticketing::Money;
    ///
    /// # async fn example(reserved: laravel_ticketing::TicketType, stalls: laravel_ticketing::Section) -> laravel::Result<()> {
    /// reserved.add_seats(&stalls).rows(["A"]).price(Money::of("79.00", "USD")?).await?;
    /// # Ok(()) }
    /// ```
    pub fn price(mut self, price: Money) -> Self {
        self.price = Some(price);
        self
    }

    async fn run(self) -> laravel::Result<u64> {
        let (ticket_type, section) = (self.ticket_type, self.section);
        let invalid = |message: String| Error::InvalidSeats { message };
        if let Some(price) = &self.price
            && price.currency != ticket_type.price.currency
        {
            return Err(invalid(format!(
                "{} is priced in {}, so price its seats in {} too",
                ticket_type.name, ticket_type.price.currency, ticket_type.price.currency
            ))
            .into());
        }
        db::transaction_with_attempts(5, async |_| {
            // The ticket type's row first, as every change to its seats takes it...
            Stock::of(ticket_type).lock().await?;
            let fresh = TicketType::find_or_fail(ticket_type.id).await?;
            if !fresh.seated && fresh.sold + fresh.held > 0 {
                return Err(invalid(format!(
                    "{} has tickets held or sold without seats; add seats to a ticket type before it goes on sale",
                    ticket_type.name
                ))
                .into());
            }
            // The event takes the section's venue unless it has one, read as committed, as
            // MySQL's plain read would see the transaction's snapshot...
            let event = db::table(EVENTS).filter(col("id").eq(ticket_type.event_id));
            event
                .clone()
                .filter(col("venue_id").is_null())
                .update(values! { venue_id: section.venue_id })
                .await?;
            let venue: Option<i64> = event.shared_lock().value("venue_id").await?;
            if venue != Some(section.venue_id) {
                let event = Event::find_or_fail(ticket_type.event_id).await?;
                return Err(invalid(format!(
                    "{} is in another venue than {}'s",
                    section.name, event.name
                ))
                .into());
            }
            let seats = section
                .seats()
                .filter(self.rows.clone().map(|rows| Seat::row.is_in(rows)))
                .order_by(Seat::row_index)
                .order_by(Seat::position)
                .get()
                .await?;
            if let Some(missing) = self
                .rows
                .iter()
                .flatten()
                .find(|row| !seats.iter().any(|seat| &seat.row == *row))
            {
                return Err(invalid(format!("{} has no row {missing}", section.name)).into());
            }
            let price = self.price.as_ref().map(|price| price.amount);
            let mut added = 0;
            for chunk in seats.chunks(500) {
                let rows: Vec<_> = chunk
                    .iter()
                    .map(|seat| {
                        values! {
                            event_id: ticket_type.event_id,
                            seat_id: seat.id,
                            ticket_type_id: ticket_type.id,
                            rank: seat.rank,
                            price: price,
                            status: SeatStatus::Available,
                        }
                    })
                    .collect();
                added += db::table(EVENT_SEATS).insert_or_ignore(rows).await?;
            }
            // Counted from the rows, so seats added on two servers at once count once...
            let id = ticket_type.id;
            db::table(TYPES)
                .filter(col("id").eq(id))
                .update(values! {
                    seated: true,
                    capacity: db::raw!("(SELECT COUNT(*) FROM ticketing_event_seats WHERE ticket_type_id = {id})"),
                })
                .await?;
            Ok(added)
        })
        .await
    }
}

impl<'a> IntoFuture for AddSeats<'a> {
    type Output = laravel::Result<u64>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}
