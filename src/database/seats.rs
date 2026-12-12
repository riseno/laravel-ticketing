//! A seated ticket type's seats for its event, a row each in `ticketing_event_seats`, whose status
//! follows the hold and the order that have it. Every change runs in the caller's transaction
//! after the ticket type's row was changed, so changes to one ticket type's seats take turns on
//! its row lock, and each is a conditional update on the status it expects.

use std::collections::{BTreeMap, HashMap, HashSet};

use laravel::db::{self, AssertSqlSafe, Builder, col, values};

use crate::database::latest;
use crate::models::hold::Spec;
use crate::{Error, SeatStatus, TicketType};

pub(crate) const EVENT_SEATS: &str = "ticketing_event_seats";

/// The fewest seats a batch reads to pick the best from, before it reads more.
const BEST: usize = 16;

/// A seat on sale, with what picking it needs to know.
#[derive(Clone, Debug, db::FromRow)]
pub(crate) struct Place {
    /// The event seat's id.
    pub id: i64,
    pub seat_id: i64,
    pub ticket_type_id: i64,
    pub status: SeatStatus,
    pub price: Option<i64>,
    pub rank: i64,
    pub section_id: i64,
    pub row_index: i64,
    pub position: i64,
    pub accessible: bool,
    pub companion: bool,
    pub label: String,
}

/// The event seats with their seats, as [`Place`]s.
fn places() -> Builder {
    db::table("ticketing_event_seats as es")
        .join("ticketing_seats as s", col("s.id").eq(col("es.seat_id")))
        .select([
            "es.id",
            "es.seat_id",
            "es.ticket_type_id",
            "es.status",
            "es.price",
            "es.rank",
            "s.section_id",
            "s.row_index",
            "s.position",
            "s.accessible",
            "s.companion",
            "s.label",
        ])
}

/// The seats a batch of holds of one ticket type takes, shared out first come, first served. It
/// reads the seats the holds chose, and the best seats on sale, once, with the ticket type's row
/// locked.
pub(crate) struct Seating {
    ticket_type: TicketType,
    /// The seats holds chose, by seat id, whatever their status.
    chosen: HashMap<i64, Place>,
    /// Seats on sale, the best first.
    best: Vec<Place>,
    /// Whether `best` is every seat on sale.
    every: bool,
    /// The event seats this batch took.
    taken: HashSet<i64>,
}

impl Seating {
    /// Read what `specs`, holds of one seated ticket type, need.
    pub(crate) async fn read(ticket_type: &TicketType, specs: &[&Spec]) -> laravel::Result<Self> {
        let chosen: Vec<i64> = specs
            .iter()
            .filter_map(|spec| spec.seats.clone())
            .flatten()
            .collect();
        let chosen = if chosen.is_empty() {
            HashMap::new()
        } else {
            latest(places().filter(
                col("es.event_id").eq(ticket_type.event_id) & col("es.seat_id").is_in(chosen),
            ))?
            .get::<Place>()
            .await?
            .into_iter()
            .map(|place| (place.seat_id, place))
            .collect()
        };
        let wanted: i64 = specs
            .iter()
            .filter(|spec| spec.seats.is_none())
            .map(|spec| spec.quantity)
            .fold(0, i64::saturating_add);
        let mut seating = Self {
            ticket_type: ticket_type.clone(),
            chosen,
            best: Vec::new(),
            every: wanted == 0,
            taken: HashSet::new(),
        };
        if wanted > 0 {
            let limit = usize::try_from(wanted)
                .unwrap_or(usize::MAX)
                .saturating_mul(8)
                .max(BEST);
            seating.read_best(limit).await?;
        }
        Ok(seating)
    }

    /// Read up to `limit` more of the best seats on sale, the next best after those read.
    async fn read_best(&mut self, limit: usize) -> laravel::Result<()> {
        let mut query = places()
            .filter(col("es.ticket_type_id").eq(self.ticket_type.id))
            .filter(col("es.status").eq(SeatStatus::Available))
            .order_by("es.rank")
            .order_by("es.id")
            .limit(limit as u64);
        if let Some(last) = self.best.last() {
            query = query.filter(
                col("es.rank").gt(last.rank)
                    | (col("es.rank").eq(last.rank) & col("es.id").gt(last.id)),
            );
        }
        let page: Vec<Place> = latest(query)?.get().await?;
        self.every = page.len() < limit;
        self.best.extend(page);
        Ok(())
    }

    /// Take the seats for `spec`, the next hold of the batch, or say why it can't have them.
    pub(crate) async fn take(&mut self, spec: &Spec) -> laravel::Result<Result<Vec<Place>, Error>> {
        let places = match &spec.seats {
            Some(seats) => self.chosen(spec, seats),
            None => self.best_for(spec).await?,
        };
        if let Ok(places) = &places {
            self.taken.extend(places.iter().map(|place| place.id));
        }
        Ok(places)
    }

    /// Give back seats `take` gave a hold that was refused after.
    pub(crate) fn put_back(&mut self, places: &[Place]) {
        for place in places {
            self.taken.remove(&place.id);
        }
    }

    /// The seats a hold chose: all of them, or a refusal.
    fn chosen(&self, spec: &Spec, seats: &[i64]) -> Result<Vec<Place>, Error> {
        let ticket_type = &self.ticket_type;
        let mut places = Vec::with_capacity(seats.len());
        for seat in seats {
            match self.chosen.get(seat) {
                Some(place) if place.ticket_type_id == ticket_type.id => places.push(place.clone()),
                _ => {
                    return Err(Error::SeatNotForSale {
                        ticket_type: ticket_type.name.clone(),
                        seat: *seat,
                    });
                }
            }
        }
        if !spec.accessible
            && let Some(place) = places.iter().find(|place| place.accessible)
        {
            return Err(Error::AccessibleSeat {
                seat: place.label.clone(),
            });
        }
        if !places.iter().any(|place| place.accessible)
            && let Some(place) = places.iter().find(|place| place.companion)
        {
            return Err(Error::CompanionSeat {
                seat: place.label.clone(),
            });
        }
        let taken: Vec<String> = places
            .iter()
            .filter(|place| place.status != SeatStatus::Available || self.taken.contains(&place.id))
            .map(|place| place.label.clone())
            .collect();
        if taken.is_empty() {
            Ok(places)
        } else {
            Err(Error::SeatTaken { seats: taken })
        }
    }

    /// The best seats side by side for a hold that didn't choose, reading as many again of the
    /// next best, under the ticket type's row lock, each time those read have none.
    async fn best_for(&mut self, spec: &Spec) -> laravel::Result<Result<Vec<Place>, Error>> {
        loop {
            if let Some(block) = best_block(&self.best, &self.taken, spec.quantity, spec.accessible)
            {
                return Ok(Ok(block));
            }
            if self.every {
                break;
            }
            // ponytail: a type whose only block left is at the back still reads every seat, in a
            // dozen pages at 20,000 seats, so its hold took 34.5 ms where 0.2.1's took 29.5 on
            // PostgreSQL; find the blocks in SQL if a sale needs that faster.
            self.read_best(self.best.len().max(BEST)).await?;
        }
        let ticket_type = self.ticket_type.name.clone();
        let left = self
            .best
            .iter()
            .filter(|place| !self.taken.contains(&place.id) && fits(place, spec.accessible))
            .count();
        let left = i64::try_from(left).unwrap_or(i64::MAX);
        Ok(Err(if left < spec.quantity && !spec.accessible {
            Error::SoldOut {
                ticket_type,
                requested: spec.quantity,
                available: left,
            }
        } else {
            Error::NoSeatsTogether {
                ticket_type,
                requested: spec.quantity,
                accessible: spec.accessible,
            }
        }))
    }
}

/// What a quote of seats of `ticket_type` prices, at `price` but for seats with their own: the
/// seats it chose, whatever their status, or the best side by side a hold would take now, in seat
/// order, or why there are none.
pub(crate) async fn quoted(
    ticket_type: &TicketType,
    spec: &Spec,
    price: i64,
) -> laravel::Result<Result<Vec<Sold>, Error>> {
    let mut seating = Seating::read(ticket_type, &[spec]).await?;
    let places = match &spec.seats {
        Some(seats) => (seats.iter())
            .map(|seat| match seating.chosen.get(seat) {
                Some(place) if place.ticket_type_id == ticket_type.id => Ok(place.clone()),
                _ => Err(Error::SeatNotForSale {
                    ticket_type: ticket_type.name.clone(),
                    seat: *seat,
                }),
            })
            .collect(),
        None => seating.take(spec).await?,
    };
    Ok(places.map(|mut places| {
        places.sort_by_key(|place| (place.section_id, place.row_index, place.position));
        (places.into_iter())
            .map(|place| Sold {
                seat_id: place.seat_id,
                label: place.label,
                held_price: Some(place.price.unwrap_or(price)),
            })
            .collect()
    }))
}

/// Whether best-available picking may give a hold this seat: an accessible or companion seat only
/// to a hold that asked for an accessible seat.
const fn fits(place: &Place, accessible: bool) -> bool {
    accessible || !(place.accessible || place.companion)
}

/// The block of `quantity` seats side by side in one row, from `places` not `taken`, whose worst
/// seat ranks best, then whose seats rank best together; with `accessible`, one with an accessible
/// seat. Seats ranked worse than every seat in `places` can't beat it, so `places` may be the best
/// seats only.
fn best_block(
    places: &[Place],
    taken: &HashSet<i64>,
    quantity: i64,
    accessible: bool,
) -> Option<Vec<Place>> {
    let size = usize::try_from(quantity).ok().filter(|size| *size > 0)?;
    let mut rows: BTreeMap<(i64, i64), Vec<&Place>> = BTreeMap::new();
    for place in places {
        if !taken.contains(&place.id) && fits(place, accessible) {
            rows.entry((place.section_id, place.row_index))
                .or_default()
                .push(place);
        }
    }
    for row in rows.values_mut() {
        row.sort_by_key(|place| place.position);
    }
    rows.values()
        .flat_map(|row| row.windows(size))
        .filter(|block| block[size - 1].position - block[0].position == quantity - 1)
        .filter(|block| !accessible || block.iter().any(|place| place.accessible))
        .min_by_key(|block| {
            let ranks = block.iter().map(|place| place.rank);
            (ranks.clone().max(), ranks.sum::<i64>(), block[0].id)
        })
        .map(|block| block.iter().map(|place| (*place).clone()).collect())
}

/// Set the seats aside for the holds they were given, `(hold, seats)`, each priced at its own
/// price or `price`. One update for them all, which must change every seat it names: the seats
/// were read under the ticket type's row lock, so another change means a bug, and the batch rolls
/// back.
pub(crate) async fn claim(holds: &[(i64, &[Place])], price: i64) -> laravel::Result<()> {
    let ids: Vec<i64> = holds
        .iter()
        .flat_map(|(_, places)| places.iter().map(|place| place.id))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    // Ids the database gave, so the SQL is only numbers...
    let cases: String = holds
        .iter()
        .flat_map(|(hold, places)| {
            places
                .iter()
                .map(move |place| format!(" WHEN {} THEN {hold}", place.id))
        })
        .collect();
    let claimed = db::table(EVENT_SEATS)
        .filter(col("id").is_in(ids.clone()) & col("status").eq(SeatStatus::Available))
        .update(values! {
            status: SeatStatus::Held,
            hold_id: db::raw!(AssertSqlSafe(format!("CASE id{cases} END"))),
            held_price: db::raw!("COALESCE(price, {price})"),
        })
        .await?;
    if claimed != ids.len() as u64 {
        return Err(laravel::Error::msg(
            "a seat changed while its ticket type's row was locked; hold again",
        ));
    }
    Ok(())
}

/// Move the hold's seats from `from` to `to`, and say how many moved.
async fn mark(hold: i64, from: SeatStatus, to: SeatStatus) -> laravel::Result<u64> {
    db::table(EVENT_SEATS)
        .filter(col("hold_id").eq(hold) & col("status").eq(from))
        .update(values! { status: to })
        .await
}

/// Put the seats of a hold that ended unpaid back on sale. They keep its id, so a payment that
/// comes after can take them back.
pub(crate) async fn release(hold: i64) -> laravel::Result<()> {
    mark(hold, SeatStatus::Held, SeatStatus::Available)
        .await
        .map(drop)
}

/// Sell the seats of a hold being paid for.
pub(crate) async fn sell(hold: i64) -> laravel::Result<()> {
    mark(hold, SeatStatus::Held, SeatStatus::Sold)
        .await
        .map(drop)
}

/// Sell the seats of a hold that ended before its payment came, and say whether every one of its
/// `quantity` was still on sale with nobody holding it since; when not, the caller rolls it back.
pub(crate) async fn resell(hold: i64, quantity: i64) -> laravel::Result<bool> {
    let sold = mark(hold, SeatStatus::Available, SeatStatus::Sold).await?;
    Ok(i64::try_from(sold).is_ok_and(|sold| sold == quantity))
}

/// Put an order's sold seats back on sale: those of `seats`, and with `unissued`, the order, those
/// no ticket of it has.
pub(crate) async fn give_back(
    hold: i64,
    seats: &[i64],
    unissued: Option<i64>,
) -> laravel::Result<()> {
    let named = (!seats.is_empty()).then(|| col("seat_id").is_in(seats.to_vec()));
    let unissued = unissued.map(|order| {
        db::raw!(
            "seat_id NOT IN (SELECT seat_id FROM ticketing_tickets WHERE order_id = {order} AND seat_id IS NOT NULL)"
        )
    });
    let which = match (named, unissued) {
        (Some(named), Some(unissued)) => named | unissued,
        (Some(named), None) => named,
        (None, Some(unissued)) => unissued.into(),
        (None, None) => return Ok(()),
    };
    db::table(EVENT_SEATS)
        .filter(col("hold_id").eq(hold) & col("status").eq(SeatStatus::Sold))
        .filter(which)
        .update(values! { status: SeatStatus::Available })
        .await?;
    Ok(())
}

/// A sold seat, for the ticket that gets it.
#[derive(Debug, db::FromRow)]
pub(crate) struct Sold {
    pub seat_id: i64,
    pub label: String,
    pub held_price: Option<i64>,
}

/// The hold's sold seats, in seat order, to number its tickets by.
pub(crate) async fn sold(hold: i64) -> laravel::Result<Vec<Sold>> {
    of(hold)
        .filter(col("es.status").eq(SeatStatus::Sold))
        .get()
        .await
}

/// The seats the hold has, or had last, in seat order, to price its order by.
pub(crate) async fn priced(hold: i64) -> laravel::Result<Vec<Sold>> {
    of(hold).get().await
}

fn of(hold: i64) -> db::Builder {
    db::table("ticketing_event_seats as es")
        .join("ticketing_seats as s", col("s.id").eq(col("es.seat_id")))
        .select(["es.seat_id", "s.label", "es.held_price"])
        .filter(col("es.hold_id").eq(hold))
        .order_by("s.section_id")
        .order_by("s.row_index")
        .order_by("s.position")
}
