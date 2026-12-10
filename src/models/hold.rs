use std::future::{Future, IntoFuture};
use std::ops::Deref;
use std::pin::Pin;

use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, model};
use laravel::prelude::*;
use laravel::time::{ExactDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::database::clock;
use crate::database::seats::{self, EVENT_SEATS, Place, Seating};
use crate::database::stock::{self, OverLimit, Stock, TYPES};
use crate::events::{HoldExpired, HoldReleased, TicketsHeld, outbox};
use crate::services::{batcher, waiting_room};
use crate::{
    Checkout, Error, Event, HasTickets, Money, Order, OrderStatus, Payment, PromoCode, Seat,
    SeatStatus, TicketType, TicketingConfig, Waitlist, WaitlistEntry, WaitlistStatus, payments,
};

pub(crate) const HOLDS: &str = "ticketing_holds";

/// Where a hold is in its life. Only `Active` holds stock aside.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
pub enum HoldStatus {
    /// Holding stock until it's paid for, released, or expires.
    Active,
    /// Paid for: its stock is sold.
    Paid,
    /// Ran out unpaid: its stock went back on sale.
    Expired,
    /// Released early: its stock went back on sale.
    Released,
}

/// A hold's row in `ticketing_holds`. [`Hold`] wraps it with what may be done with it.
///
/// ```no_run
/// use laravel_ticketing::{HoldRecord, HoldStatus};
///
/// # async fn example() -> laravel::Result<()> {
/// let active = HoldRecord::query().filter(HoldRecord::status.eq(HoldStatus::Active)).count().await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_holds")]
pub struct HoldRecord {
    pub id: i64,
    pub event_id: i64,
    pub ticket_type_id: i64,
    pub user_id: Option<i64>,
    pub quantity: i64,
    /// The ticket type's price when the hold was made.
    #[embed]
    pub unit_price: Money,
    /// What its tickets cost together, before any promo code, which checkout charges: the unit
    /// price for each, or for a seat with a price of its own, that price.
    #[embed]
    pub subtotal: Money,
    pub status: HoldStatus,
    /// When the hold runs out, by the database's clock.
    pub expires_at: Timestamp,
    /// The waitlist entry the hold was offered to, if it was.
    pub waitlist_entry_id: Option<i64>,
    /// The waiting room admission its tickets count against, for a sale with a waiting room.
    pub admission_id: Option<i64>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub ticket_type: BelongsTo<TicketType>,
}

impl HoldRecord {
    /// The seats the hold has, in seat order, none for a ticket type without seats or a hold
    /// that ended.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// for seat in hold.seats().await? {
    ///     println!("{}", seat.label);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn seats(&self) -> laravel::Result<Vec<Seat>> {
        let held = db::table(EVENT_SEATS)
            .select(["seat_id"])
            .filter(col("hold_id").eq(self.id))
            .filter(col("status").is_in([SeatStatus::Held, SeatStatus::Sold]));
        Seat::query()
            .filter(Seat::id.is_in(held))
            .order_by(Seat::section_id)
            .order_by(Seat::row_index)
            .order_by(Seat::position)
            .get()
            .await
    }
}

/// A hold whose tickets aren't paid for yet. It's the only state [`Tickets::hold`](crate::Tickets::hold)
/// makes.
#[derive(Debug, Clone)]
pub struct Unpaid(());

/// A hold that's been paid for, with its order. Only a payment makes one, and only it can be
/// issued as tickets.
#[derive(Debug, Clone)]
pub struct Paid {
    order: Order,
}

/// Stock set aside for one buyer until it's paid for or runs out, made in one conditional update
/// so it never takes more than there is.
///
/// The type says whether it's paid: `Hold<Unpaid>`, the default, checks out or releases, and only
/// a `Hold<Paid>` issues tickets, so an unpaid hold can't become tickets:
///
/// ```compile_fail
/// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
/// hold.issue().await?; // `issue` is only on `Hold<Paid>`
/// # Ok(()) }
/// ```
///
/// It dereferences to its [`HoldRecord`], so `hold.quantity` and `hold.expires_at` read the row.
#[must_use = "a hold keeps its tickets from other buyers until it expires: check it out, or release it"]
#[derive(Debug, Clone)]
pub struct Hold<S = Unpaid> {
    record: HoldRecord,
    state: S,
}

impl<S> Deref for Hold<S> {
    type Target = HoldRecord;

    fn deref(&self) -> &HoldRecord {
        &self.record
    }
}

impl<S> Serialize for Hold<S> {
    fn serialize<Z: serde::Serializer>(&self, serializer: Z) -> Result<Z::Ok, Z::Error> {
        self.record.serialize(serializer)
    }
}

impl Hold {
    pub(crate) const fn unpaid(record: HoldRecord) -> Self {
        Self {
            record,
            state: Unpaid(()),
        }
    }

    /// The active hold with this id, if there's one.
    ///
    /// ```no_run
    /// # async fn example(id: i64) -> laravel::Result<()> {
    /// if let Some(hold) = laravel_ticketing::Hold::find_active(id).await? {
    ///     let checkout = hold.checkout().await?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn find_active(id: i64) -> laravel::Result<Option<Self>> {
        Ok(HoldRecord::query()
            .filter(HoldRecord::id.eq(id) & HoldRecord::status.eq(HoldStatus::Active))
            .first()
            .await?
            .map(Self::unpaid))
    }

    /// Start paying for the hold: an [`Order`] and a checkout session at the application's
    /// [`PaymentGateway`](crate::PaymentGateway).
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// let checkout = hold.checkout().with_promo("EARLY").await?;
    /// println!("pay at {}", checkout.url);
    /// # Ok(()) }
    /// ```
    pub fn checkout(&self) -> Checkout<'_> {
        Checkout::new(self)
    }

    /// Give the hold's stock back now, before it runs out. Releasing a hold that's already paid
    /// for or expired does nothing.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// hold.release().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written.
    pub async fn release(self) -> laravel::Result<()> {
        end(self.id, HoldStatus::Released).await.map(drop)
    }

    /// Record that the hold was paid for outside a gateway, such as at a box office, and return
    /// the paid hold to [`issue`](Hold::issue). Its order is created, or the pending one is marked
    /// paid. A payment that lands after the hold expired keeps its tickets while the stock is
    /// still there, and fails with [`Error::SoldOut`] when it isn't.
    ///
    /// ```no_run
    /// use laravel_ticketing::Payment;
    ///
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// let tickets = hold.pay(Payment::offline("cash")).await?.issue().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::SoldOut`] as above, or when the database can't be written.
    pub async fn pay(self, payment: Payment) -> laravel::Result<Hold<Paid>> {
        let id = self.id;
        let paid = db::transaction_with_attempts(5, async |_| {
            lock(id).await?;
            let order = Order::for_hold(&self.record, &payment.gateway).await?;
            payments::settle(order, &payment).await
        })
        .await?;
        match paid {
            payments::Settled::Paid(order) | payments::Settled::Already(order) => {
                let record = HoldRecord::find_or_fail(id).await?;
                Ok(Hold {
                    record,
                    state: Paid { order },
                })
            }
            // Its order is recorded as refunded, as a late gateway payment's would be...
            payments::Settled::Refund(order) => {
                payments::refund_pending(order.id).await?;
                Err(Error::SoldOut {
                    ticket_type: self.ticket_type_name().await?,
                    requested: self.quantity,
                    available: 0,
                }
                .into())
            }
        }
    }

    async fn ticket_type_name(&self) -> laravel::Result<String> {
        Ok(TicketType::find_or_fail(self.ticket_type_id).await?.name)
    }
}

impl Hold<Paid> {
    /// The paid order.
    ///
    /// ```no_run
    /// # fn example(hold: laravel_ticketing::Hold<laravel_ticketing::Paid>) {
    /// println!("order {} paid", hold.order().id);
    /// # }
    /// ```
    pub const fn order(&self) -> &Order {
        &self.state.order
    }

    /// Issue the order's tickets, each with a signed QR payload, and return them. Issuing twice
    /// returns the same tickets.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold<laravel_ticketing::Paid>) -> laravel::Result<()> {
    /// for ticket in hold.issue().await? {
    ///     println!("{}", ticket.qr_code()?);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written.
    pub async fn issue(self) -> laravel::Result<Vec<crate::Ticket>> {
        let order = self.state.order;
        db::transaction_with_attempts(5, async |_| crate::models::ticket::issue(&order).await).await
    }
}

/// A hold being made: [`Tickets::hold`](crate::Tickets::hold) starts it, and awaiting it makes it.
///
/// ```no_run
/// use laravel::prelude::*;
/// use laravel_ticketing::Tickets;
///
/// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
/// let hold = Tickets::hold(&ga, 2).for_user(&user).expires_in(10.minutes()).await?;
/// # Ok(()) }
/// ```
#[must_use = "a hold request does nothing until it's awaited"]
pub struct HoldRequest<'a> {
    ticket_type: &'a TicketType,
    quantity: i64,
    seats: Option<Vec<i64>>,
    accessible: bool,
    user: Option<i64>,
    expires_in: Option<ExactDuration>,
    admission: Option<String>,
}

impl<'a> HoldRequest<'a> {
    pub(crate) const fn new(ticket_type: &'a TicketType, quantity: i64) -> Self {
        Self {
            ticket_type,
            quantity,
            seats: None,
            accessible: false,
            user: None,
            expires_in: None,
            admission: None,
        }
    }

    pub(crate) fn of_seats(
        ticket_type: &'a TicketType,
        seats: impl IntoIterator<Item = i64>,
    ) -> Self {
        let mut seats: Vec<i64> = seats.into_iter().collect();
        seats.sort_unstable();
        seats.dedup();
        Self {
            quantity: i64::try_from(seats.len()).unwrap_or(i64::MAX),
            seats: Some(seats),
            ..Self::new(ticket_type, 0)
        }
    }

    /// Hold for someone who needs an accessible seat: picking the best seats gives a block with
    /// one, and chosen seats may include accessible seats, and companion seats beside them.
    ///
    /// ```no_run
    /// # async fn example(reserved: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let hold = laravel_ticketing::Tickets::hold(&reserved, 2).accessible().await?;
    /// # Ok(()) }
    /// ```
    pub const fn accessible(mut self) -> Self {
        self.accessible = true;
        self
    }

    /// Hold for this user, counting against the ticket type's and the event's limits per user,
    /// and listing the hold in their [`holds`](HasTickets::holds).
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let hold = laravel_ticketing::Tickets::hold(&ga, 1).for_user(&user).await?;
    /// # Ok(()) }
    /// ```
    pub fn for_user(mut self, user: &impl HasTickets) -> Self {
        self.user = Some(user.ticketing_id());
        self
    }

    /// How long the hold lasts, in place of `TICKETING_HOLD_MINUTES`. Its end is set by the
    /// database's clock.
    ///
    /// ```no_run
    /// use laravel::prelude::*;
    ///
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let hold = laravel_ticketing::Tickets::hold(&ga, 1).expires_in(5.minutes()).await?;
    /// # Ok(()) }
    /// ```
    pub fn expires_in(mut self, duration: impl Into<ExactDuration>) -> Self {
        self.expires_in = Some(duration.into());
        self
    }

    /// Hold with the buyer's admission from the event's waiting room, which a sale with one
    /// needs: the token [`Admission::Admitted`](crate::Admission::Admitted) gave them. The hold
    /// must be [`for_user`](Self::for_user) the same buyer, and its tickets count against the
    /// admission's. Once the event's waiting room has closed, its tokens are ignored.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets, token: String) -> laravel::Result<()> {
    /// let hold = laravel_ticketing::Tickets::hold(&ga, 2).for_user(&user).admission(&token).await?;
    /// # Ok(()) }
    /// ```
    pub fn admission(mut self, token: impl Into<String>) -> Self {
        self.admission = Some(token.into());
        self
    }

    async fn make(self) -> laravel::Result<Hold> {
        let ticket_type = self.ticket_type;
        check_quantity(ticket_type, self.quantity)?;
        let admission = (self.admission.as_deref())
            .map(|token| waiting_room::verify(ticket_type, self.user, token))
            .transpose()?;
        let config = laravel::config();
        let config = config.section::<TicketingConfig>();
        let lasts = self.expires_in.unwrap_or(config.hold_for);
        let spec = Spec {
            ticket_type: ticket_type.clone(),
            quantity: self.quantity,
            seats: self.seats,
            accessible: self.accessible,
            user: self.user,
            seconds: i64::try_from(lasts.as_secs()).unwrap_or(i64::MAX),
            waitlist_entry: None,
            admission,
        };
        let record = if config.batch_holds {
            batcher::hold(spec).await?
        } else {
            db::transaction_with_attempts(5, async |_| reserve(&spec).await).await?
        };
        Ok(Hold::unpaid(record))
    }
}

impl<'a> IntoFuture for HoldRequest<'a> {
    type Output = laravel::Result<Hold>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.make())
    }
}

/// Refuse less than one ticket, or more than one order may have.
pub(crate) fn check_quantity(ticket_type: &TicketType, quantity: i64) -> Result<(), Error> {
    if quantity < 1 {
        return Err(Error::InvalidQuantity { quantity });
    }
    match ticket_type.max_per_order {
        Some(max) if quantity > max => Err(Error::OrderLimitExceeded {
            ticket_type: ticket_type.name.clone(),
            max,
        }),
        _ => Ok(()),
    }
}

/// What a hold takes, for [`reserve`].
#[derive(Clone, Debug)]
pub(crate) struct Spec {
    pub ticket_type: TicketType,
    pub quantity: i64,
    /// The seats it chose, or `None` for the best side by side, of a ticket type with seats.
    pub seats: Option<Vec<i64>>,
    /// Whether it's for someone who needs an accessible seat.
    pub accessible: bool,
    pub user: Option<i64>,
    pub seconds: i64,
    pub waitlist_entry: Option<i64>,
    /// The waiting room admission it counts against.
    pub admission: Option<i64>,
}

/// A hold of a batch that got its stock: its seats, and the admission it counted against.
struct Granted<'a> {
    spec: &'a Spec,
    places: Vec<Place>,
    admission: Option<i64>,
}

/// Make a hold in the caller's transaction, as a batch of one: see [`reserve_all`].
pub(crate) async fn reserve(spec: &Spec) -> laravel::Result<HoldRecord> {
    let mut results = reserve_all(std::slice::from_ref(spec)).await?;
    results
        .pop()
        .unwrap_or_else(|| Err(laravel::Error::msg("the hold wasn't made; hold again")))
}

/// Make holds of one ticket type's stock in the caller's transaction, each as it would be made
/// alone, one after another in the order given, and return each hold or its refusal.
///
/// First, one conditional update takes the stock for all of them, ticket type then pool, so on
/// SQLite the transaction's first statement takes the write lock. When there isn't that much, a
/// hold alone is refused, and for several the rows are locked and read, and what's left is shared
/// out first come, first served: each hold that fits gets its tickets, and one that doesn't is
/// [`Error::SoldOut`] without stopping a smaller one behind it. A ticket type with seats then
/// reads its seats, under its row lock, and each hold gets the seats it chose, or the best side by
/// side, or a refusal. Each hold is counted against its user's limits on its own, and one refused
/// takes no stock and no seat. The holds and their [`TicketsHeld`] events are then one insert
/// each, and their seats one update. A whole batch fails only with [`Error::NotOnSale`], or a
/// database error, which rolls the transaction back.
pub(crate) async fn reserve_all(
    specs: &[Spec],
) -> laravel::Result<Vec<laravel::Result<HoldRecord>>> {
    let Some(first) = specs.first() else {
        return Ok(Vec::new());
    };
    let ticket_type = &first.ticket_type;
    let stock = Stock::of(ticket_type);
    // Saturating, so holds asking for absurd numbers are refused one by one below...
    let total = specs
        .iter()
        .map(|spec| spec.quantity)
        .fold(0, i64::saturating_add);
    // A batch of holds none of which was let in from a waiting room, nor offered from the
    // waitlist, takes stock only while the sale has no waiting room, at no cost...
    let unqueued = |spec: &Spec| spec.admission.is_none() && spec.waitlist_entry.is_none();
    let outside = specs.iter().all(unqueued);
    let event = ticket_type.event_id;
    let (taken, mut left) = if stock.hold(total, outside.then_some(event)).await? {
        (total, total)
    } else if let [spec] = specs {
        // A hold alone that doesn't fit has nothing to share, so it needs no lock, and what's
        // left is only for its refusal...
        let left = stock.available(false).await?;
        if left >= spec.quantity {
            if outside && waiting_room::exists(event).await? {
                return Ok(vec![Err(waiting_room::required(event).await?.into())]);
            }
            seated_since(ticket_type).await?;
        }
        (0, left.min(spec.quantity - 1))
    } else {
        let left = stock.available(true).await?;
        if left >= total {
            seated_since(ticket_type).await?;
        }
        (0, left)
    };
    // ...and otherwise, its holds without an admission are refused when it has one, which is read
    // only when one of them may get stock...
    let required = if !(outside && taken > 0)
        && specs
            .iter()
            .any(|spec| unqueued(spec) && spec.quantity <= left)
        && waiting_room::exists(event).await?
    {
        Some(waiting_room::required(event).await?)
    } else {
        None
    };
    // Seats only for holds that may get stock, so a sold-out rush reads none...
    let mut seating = if stock.seated && specs.iter().any(|spec| spec.quantity <= left) {
        Some(Seating::read(ticket_type, specs).await?)
    } else {
        None
    };
    let mut outcomes = Vec::with_capacity(specs.len());
    for spec in specs {
        if let Some(refusal) = required.as_ref().filter(|_| unqueued(spec)) {
            outcomes.push(Err(refusal.clone()));
            continue;
        }
        if let (false, Some(seats)) = (stock.seated, &spec.seats) {
            outcomes.push(Err(Error::SeatNotForSale {
                ticket_type: ticket_type.name.clone(),
                seat: seats.first().copied().unwrap_or(0),
            }));
            continue;
        }
        if spec.quantity > left {
            outcomes.push(Err(Error::SoldOut {
                ticket_type: ticket_type.name.clone(),
                requested: spec.quantity,
                available: left,
            }));
            continue;
        }
        let places = match &mut seating {
            Some(seating) => match seating.take(spec).await? {
                Ok(places) => places,
                Err(refusal) => {
                    outcomes.push(Err(refusal));
                    continue;
                }
            },
            None => Vec::new(),
        };
        if let Some(user) = spec.user
            && let Err(over) = stock::count_purchase(ticket_type, user, spec.quantity, true).await?
        {
            if let Some(seating) = &mut seating {
                seating.put_back(&places);
            }
            outcomes.push(Err(over_limit(ticket_type, over).await?));
            continue;
        }
        // The admission after the counts, as a hold ending gives them back in that order...
        let admission = match spec.admission {
            Some(admission) => match waiting_room::take(admission, spec.quantity, event).await? {
                Ok(counted) => counted.then_some(admission),
                Err(refusal) => {
                    if let Some(user) = spec.user {
                        stock::uncount_purchase(ticket_type, user, spec.quantity).await?;
                    }
                    if let Some(seating) = &mut seating {
                        seating.put_back(&places);
                    }
                    outcomes.push(Err(refusal));
                    continue;
                }
            },
            None => None,
        };
        left -= spec.quantity;
        outcomes.push(Ok(Granted {
            spec,
            places,
            admission,
        }));
    }
    let granted: Vec<&Granted> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_ref().ok())
        .collect();
    // Give back what the batch took and doesn't hold, or take what it shared out...
    let held: i64 = granted.iter().map(|granted| granted.spec.quantity).sum();
    if held < taken {
        stock.release(taken - held).await?;
    } else if held > taken && !stock.hold(held - taken, None).await? {
        return Err(laravel::Error::msg(
            "the stock changed while its rows were locked; hold again",
        ));
    }
    let mut records = write_holds(&granted).await?.into_iter();
    Ok(outcomes
        .into_iter()
        .map(|outcome| match outcome {
            Ok(_) => records
                .next()
                .ok_or_else(|| laravel::Error::msg("a hold wasn't written; hold again")),
            Err(refusal) => Err(refusal.into()),
        })
        .collect())
}

/// Refuse holds made with a ticket type loaded before it had seats, whose stock update found it
/// seated, where what's left would have been enough.
async fn seated_since(ticket_type: &TicketType) -> laravel::Result<()> {
    let seated: Option<bool> = db::table(TYPES)
        .filter(col("id").eq(ticket_type.id))
        .value("seated")
        .await?;
    if !ticket_type.seated && seated == Some(true) {
        return Err(laravel::Error::msg(format!(
            "{} was given seats after it was loaded; load it again and hold again",
            ticket_type.name
        )));
    }
    Ok(())
}

/// Write the holds that got their stock, priced once for all of them, their seats, and their
/// [`TicketsHeld`] events, and return their rows in the same order.
async fn write_holds(granted: &[&Granted<'_>]) -> laravel::Result<Vec<HoldRecord>> {
    let Some(first) = granted.first() else {
        return Ok(Vec::new());
    };
    let ticket_type = &first.spec.ticket_type;
    let Some(price) = ticket_type.current_price().await? else {
        return Err(Error::NotOnSale {
            ticket_type: ticket_type.name.clone(),
        }
        .into());
    };
    let now = clock::now()?;
    let rows = granted
        .iter()
        .map(|granted| {
            let (spec, places) = (granted.spec, &granted.places);
            let subtotal = if places.is_empty() {
                price.times(spec.quantity)
            } else {
                price.with_amount(
                    places
                        .iter()
                        .map(|place| place.price.unwrap_or(price.amount))
                        .sum(),
                )
            };
            Ok(values! {
                event_id: ticket_type.event_id,
                ticket_type_id: ticket_type.id,
                user_id: spec.user,
                quantity: spec.quantity,
                unit_price_amount: price.amount,
                unit_price_currency: &price.currency,
                subtotal_amount: subtotal.amount,
                subtotal_currency: &price.currency,
                status: HoldStatus::Active,
                expires_at: clock::later(spec.seconds)?,
                waitlist_entry_id: spec.waitlist_entry,
                admission_id: granted.admission,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
        })
        .collect::<laravel::Result<Vec<_>>>()?;
    db::table(HOLDS).insert(rows).await?;
    // A ticket type's holds are only written after its stock is taken, under its row lock, so
    // these are its newest, numbered in the order they were inserted...
    let mut records = HoldRecord::query()
        .filter(HoldRecord::ticket_type_id.eq(ticket_type.id))
        .order_by(HoldRecord::id.desc())
        .limit(granted.len() as u64)
        .get()
        .await?;
    records.reverse();
    let seated: Vec<(i64, &[Place])> = records
        .iter()
        .zip(granted)
        .map(|(record, granted)| (record.id, granted.places.as_slice()))
        .collect();
    seats::claim(&seated, price.amount).await?;
    let events: Vec<TicketsHeld> = records
        .iter()
        .map(|record| TicketsHeld {
            id: outbox::id(),
            hold_id: record.id,
            ticket_type_id: record.ticket_type_id,
            user_id: record.user_id,
            quantity: record.quantity,
        })
        .collect();
    outbox::record_all(&events).await?;
    Ok(records)
}

/// The refusal for a limit the hold would pass, with what the user had.
async fn over_limit(ticket_type: &TicketType, over: OverLimit) -> laravel::Result<Error> {
    Ok(match over {
        OverLimit::TicketType { already } => Error::UserLimitExceeded {
            ticket_type: ticket_type.name.clone(),
            max: ticket_type.max_per_user.unwrap_or(0),
            already,
        },
        OverLimit::Event { already } => {
            let event = Event::find_or_fail(ticket_type.event_id).await?;
            Error::EventLimitExceeded {
                event: event.name,
                max: event.max_per_user.unwrap_or(0),
                already,
            }
        }
    })
}

/// Move an active hold to `to`, unless it's moved on already.
pub(crate) async fn transition(id: i64, from: HoldStatus, to: HoldStatus) -> laravel::Result<bool> {
    Ok(db::table(HOLDS)
        .filter(col("id").eq(id) & col("status").eq(from))
        .update(values! { status: to, updated_at: clock::now()? })
        .await?
        > 0)
}

/// What ending a hold left to do after its transaction: expire its order's checkout session.
pub(crate) struct Ended {
    session: Option<Order>,
}

/// End the active hold `id` as `Expired` or `Released`, in a transaction of its own, then
/// expire its checkout session at the gateway. Says whether this call ended it: ending a hold
/// that isn't active, or that another server is ending, does nothing.
pub(crate) async fn end(id: i64, to: HoldStatus) -> laravel::Result<bool> {
    let ended =
        db::transaction_with_attempts(5, async |_| end_in_transaction(id, to).await).await?;
    let Some(Ended { session }) = ended else {
        return Ok(false);
    };
    if let Some(order) = session
        && let Err(error) = payments::gateway().await?.expire_checkout(&order).await
    {
        tracing::warn!(order = order.id, %error, "A checkout session couldn't be expired");
    }
    Ok(true)
}

/// End the hold in the caller's transaction: give its stock back, close its unpaid order and
/// waitlist offer, offer the stock to the waitlist, and record the event.
pub(crate) async fn end_in_transaction(id: i64, to: HoldStatus) -> laravel::Result<Option<Ended>> {
    if clock::skips_locked()? {
        let mine: Option<i64> = db::table(HOLDS)
            .filter(col("id").eq(id) & col("status").eq(HoldStatus::Active))
            .lock_for_update()
            .skip_locked()
            .value("id")
            .await?;
        if mine.is_none() {
            return Ok(None);
        }
    }
    if !transition(id, HoldStatus::Active, to).await? {
        return Ok(None);
    }
    let hold = HoldRecord::find_or_fail(id).await?;
    let ticket_type = TicketType::find_or_fail(hold.ticket_type_id).await?;
    Stock::of(&ticket_type).release(hold.quantity).await?;
    if ticket_type.seated {
        seats::release(hold.id).await?;
    }
    if let Some(user) = hold.user_id {
        stock::uncount_purchase(&ticket_type, user, hold.quantity).await?;
    }
    if let Some(admission) = hold.admission_id {
        waiting_room::give_back(admission, hold.quantity).await?;
    }
    if let Some(entry) = hold.waitlist_entry_id {
        WaitlistEntry::transition(entry, WaitlistStatus::Offered, WaitlistStatus::Expired).await?;
    }
    let order = Order::query()
        .filter(Order::hold_id.eq(id) & Order::status.eq(OrderStatus::Pending))
        .first()
        .await?;
    if let Some(order) = &order {
        let closed = if to == HoldStatus::Expired {
            OrderStatus::Expired
        } else {
            OrderStatus::Cancelled
        };
        if order.transition(OrderStatus::Pending, closed).await?
            && let Some(code) = order.promo_code_id
        {
            PromoCode::release(code).await?;
        }
    }
    let (event, hold_id, ticket_type_id, user_id, quantity) = (
        outbox::id(),
        hold.id,
        hold.ticket_type_id,
        hold.user_id,
        hold.quantity,
    );
    if to == HoldStatus::Expired {
        outbox::record(&HoldExpired {
            id: event,
            hold_id,
            ticket_type_id,
            user_id,
            quantity,
        })
        .await?;
    } else {
        outbox::record(&HoldReleased {
            id: event,
            hold_id,
            ticket_type_id,
            user_id,
            quantity,
        })
        .await?;
    }
    Waitlist::offer(&ticket_type).await?;
    Ok(Some(Ended {
        session: order.filter(|order| order.gateway_session_id.is_some()),
    }))
}

/// Lock the hold's row until the transaction ends. Holds are locked before their orders.
pub(crate) async fn lock(id: i64) -> laravel::Result<()> {
    db::table(HOLDS)
        .filter(col("id").eq(id))
        .update(values! { quantity: col("quantity") })
        .await?;
    Ok(())
}

/// The active holds whose time is up by the database's clock, oldest first.
pub(crate) async fn due(limit: u64) -> laravel::Result<Vec<i64>> {
    db::table(HOLDS)
        .filter(col("status").eq(HoldStatus::Active) & col("expires_at").le(clock::now()?))
        .order_by("id")
        .limit(limit)
        .pluck("id")
        .await
}

/// Whether the hold is active and its time isn't up, by the database's clock.
pub(crate) async fn live(id: i64) -> laravel::Result<Result<(), Error>> {
    let hold = HoldRecord::find_or_fail(id).await?;
    if hold.status != HoldStatus::Active {
        return Ok(Err(Error::HoldClosed {
            hold: id,
            status: format!("{:?}", hold.status).to_lowercase(),
        }));
    }
    let running = db::table(HOLDS)
        .filter(col("id").eq(id) & col("expires_at").gt(clock::now()?))
        .exists()
        .await?;
    Ok(if running {
        Ok(())
    } else {
        Err(Error::HoldExpired { hold: id })
    })
}
