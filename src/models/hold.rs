use std::collections::HashMap;
use std::collections::hash_map::Entry;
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
use crate::database::stock::{self, OverLimit, Purchases, Stock, TYPES};
use crate::events::{HoldExpired, HoldReleased, TicketsHeld, outbox};
use crate::services::batcher;
use crate::services::waiting_room::{self, Admissions};
use crate::{
    Bundle, Checkout, Error, Event, HasTickets, Money, Order, OrderStatus, Payment, PromoCode,
    Seat, SeatStatus, TicketType, TicketingConfig, Waitlist, WaitlistEntry, WaitlistStatus,
    payments,
};

pub(crate) const HOLDS: &str = "ticketing_holds";

/// The holds a buyer acts on: every hold but the other parts of a hold of a bundle.
pub(crate) fn firsts() -> db::Raw {
    db::raw!("(bundle_hold_id IS NULL OR bundle_hold_id = id)")
}

/// Where a hold is in its life. Only `Active` holds stock aside.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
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
#[non_exhaustive]
pub struct HoldRecord {
    pub id: i64,
    pub event_id: i64,
    pub ticket_type_id: i64,
    pub user_id: Option<i64>,
    pub quantity: i64,
    /// The ticket type's price when the hold was made.
    #[embed]
    pub unit_price: Money,
    /// What its tickets cost together at their prices, before any promo code, tax added at
    /// checkout or fee: the unit price for each, or for a seat with a price of its own, that price.
    #[embed]
    pub subtotal: Money,
    pub status: HoldStatus,
    /// When the hold runs out, by the database's clock.
    pub expires_at: Timestamp,
    /// The waitlist entry the hold was offered to, if it was.
    pub waitlist_entry_id: Option<i64>,
    /// The waiting room admission its tickets count against, for a sale with a waiting room.
    pub admission_id: Option<i64>,
    /// The bundle it's part of, for a hold of a bundle: one hold per ticket type in it, made
    /// together, which [`parts`](Self::parts) lists.
    pub bundle_id: Option<i64>,
    /// How many bundles the hold of a bundle holds.
    pub bundle_quantity: Option<i64>,
    /// The first of the parts of a hold of a bundle, which checkout, payment and release take:
    /// its own id for that one.
    pub bundle_hold_id: Option<i64>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub ticket_type: BelongsTo<TicketType>,
}

impl HoldRecord {
    /// The seats the hold has, every part's for a hold of a bundle, in seat order, none for a
    /// ticket type without seats or a hold that ended: a query, as a relation's is.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// for seat in hold.seats().get().await? {
    ///     println!("{}", seat.label);
    /// }
    /// # Ok(()) }
    /// ```
    pub fn seats(&self) -> db::Builder<Seat> {
        let first = self.bundle_hold_id.unwrap_or(self.id);
        let parts = db::table(HOLDS)
            .select(["id"])
            .filter(col("id").eq(first) | col("bundle_hold_id").eq(first));
        let held = db::table(EVENT_SEATS)
            .select(["seat_id"])
            .filter(col("hold_id").is_in(parts))
            .filter(col("status").is_in([SeatStatus::Held, SeatStatus::Sold]));
        Seat::query()
            .filter(Seat::id.is_in(held))
            .order_by(Seat::section_id)
            .order_by(Seat::row_index)
            .order_by(Seat::position)
    }

    /// The holds it's made of: itself, or for a hold of a bundle, one per ticket type in it, in
    /// ticket type order, the first being the one checkout takes. Each holds `bundle_quantity`
    /// times as many of its ticket type as one bundle has.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// for part in hold.parts().await? {
    ///     println!("{} of ticket type {}", part.quantity, part.ticket_type_id);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn parts(&self) -> laravel::Result<Vec<Self>> {
        match self.bundle_hold_id {
            Some(first) => {
                Self::query()
                    .filter(Self::bundle_hold_id.eq(first))
                    .order_by(Self::id)
                    .get()
                    .await
            }
            None => Ok(vec![self.clone()]),
        }
    }
}

/// A hold whose tickets aren't paid for yet. It's the only state [`TicketType::hold`](crate::TicketType::hold)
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
            .filter(firsts())
            .first()
            .await?
            .map(Self::unpaid))
    }

    /// Start paying for the hold: an [`Order`] and a checkout session at the application's
    /// [`PaymentGateway`](crate::PaymentGateway). For a hold of a bundle, the order is for every
    /// one of its [`parts`](HoldRecord::parts), at the bundle's price.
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

    /// Give the hold's stock back now, before it runs out, every part's for a hold of a bundle.
    /// Releasing a hold that's already paid for or expired does nothing.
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
    /// paid, once the checkout session the buyer may have open at the gateway is closed, so they
    /// can't pay twice. A payment that lands after the hold expired keeps its tickets while the
    /// stock is still there and the buyer's limits and admission allow them, and fails with
    /// [`Error::SoldOut`], or the limit it would pass, when not.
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
    /// Fails with [`Error::Gateway`] when the buyer's checkout session couldn't be closed, so take
    /// no money until it can; with [`Error::PaidElsewhere`] when the buyer paid at it already, or
    /// the order was paid by another payment; with [`Error::SoldOut`], [`Error::UserLimitExceeded`],
    /// [`Error::EventLimitExceeded`] or [`Error::AdmissionUsedUp`] as above; or when the database
    /// can't be written.
    pub async fn pay(self, payment: Payment) -> laravel::Result<Hold<Paid>> {
        let id = self.id;
        let open = Order::query()
            .filter(Order::hold_id.eq(id) & Order::status.eq(OrderStatus::Pending))
            .filter(Order::gateway_session_id.is_not_null())
            .first()
            .await?;
        if let Some(order) = open {
            payments::gateway().await?.expire_checkout(&order).await?;
        }
        let paid = db::transaction_with_attempts(5, async |_| {
            crate::models::event::share(self.record.event_id).await?;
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
            payments::Settled::Elsewhere(order) => {
                Err(Error::PaidElsewhere { order: order.id }.into())
            }
            // Its order is recorded as refunded, as a late gateway payment's would be...
            payments::Settled::Refund(order, refusal) => {
                payments::refund_pending(order.id).await?;
                Err(refusal.into())
            }
        }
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
    /// Fails with [`Error::OrderNotPaid`] when the order was refunded or cancelled since it was
    /// paid, or when the database can't be written.
    pub async fn issue(self) -> laravel::Result<Vec<crate::Ticket>> {
        let order = self.state.order;
        db::transaction_with_attempts(5, async |_| crate::models::ticket::issue(&order).await).await
    }
}

/// A hold being made: [`TicketType::hold`](crate::TicketType::hold) starts it, and awaiting it makes it.
///
/// ```no_run
/// use laravel::prelude::*;
/// use laravel_ticketing::Tickets;
///
/// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
/// let hold = ga.hold(2).for_user(&user).expires_in(10.minutes()).await?;
/// # Ok(()) }
/// ```
#[must_use = "a hold request does nothing until it's awaited"]
pub struct HoldRequest<'a> {
    sale: Sale<'a>,
    quantity: i64,
    seats: Option<Vec<i64>>,
    accessible: bool,
    user: Option<i64>,
    expires_in: Option<ExactDuration>,
    admission: Option<String>,
}

/// What a hold is of.
#[derive(Clone, Copy)]
enum Sale<'a> {
    TicketType(&'a TicketType),
    Bundle(&'a Bundle),
}

impl<'a> HoldRequest<'a> {
    pub(crate) const fn new(ticket_type: &'a TicketType, quantity: i64) -> Self {
        Self::of(Sale::TicketType(ticket_type), quantity)
    }

    pub(crate) const fn of_bundle(bundle: &'a Bundle, quantity: i64) -> Self {
        Self::of(Sale::Bundle(bundle), quantity)
    }

    const fn of(sale: Sale<'a>, quantity: i64) -> Self {
        Self {
            sale,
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
    /// let hold = reserved.hold(2).accessible().await?;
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
    /// let hold = ga.hold(1).for_user(&user).await?;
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
    /// let hold = ga.hold(1).expires_in(5.minutes()).await?;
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
    /// let hold = ga.hold(2).for_user(&user).admission(&token).await?;
    /// # Ok(()) }
    /// ```
    pub fn admission(mut self, token: impl Into<String>) -> Self {
        self.admission = Some(token.into());
        self
    }

    async fn make(self) -> laravel::Result<Hold> {
        let config = laravel::config();
        let config = config.section::<TicketingConfig>();
        let lasts = self.expires_in.unwrap_or(config.hold_for);
        let mut ask = Ask {
            seats: self.seats.clone(),
            accessible: self.accessible,
            user: self.user,
            seconds: i64::try_from(lasts.as_secs()).unwrap_or(i64::MAX),
            admission: None,
        };
        let unit = match self.sale {
            Sale::TicketType(ticket_type) => {
                check_quantity(ticket_type, self.quantity)?;
                ask.admission = self.admission_of(ticket_type.event_id)?;
                Unit::Parts(vec![ask.spec(ticket_type.clone(), self.quantity, None)])
            }
            Sale::Bundle(bundle) => {
                if self.quantity < 1 {
                    return Err(Error::InvalidQuantity {
                        quantity: self.quantity,
                    }
                    .into());
                }
                ask.admission = self.admission_of(bundle.event_id)?;
                Unit::Bundle(Box::new(bundle.clone()), self.quantity, ask)
            }
        };
        // Inside the app's own transaction, the hold is made in it: the batcher's transaction
        // would commit apart from it, and wait for any lock it holds.
        let mut parts = if config.batch_holds && !db::in_transaction()? {
            batcher::hold(unit).await?
        } else {
            let unit = parts(vec![unit]).await?.swap_remove(0)?;
            db::transaction_with_attempts(5, async |_| reserve(&unit).await).await?
        };
        Ok(Hold::unpaid(parts.swap_remove(0)))
    }

    /// The admission the hold counts against, from its token, once its signature, event and
    /// buyer are right.
    fn admission_of(&self, event: i64) -> laravel::Result<Option<i64>> {
        (self.admission.as_deref())
            .map(|token| waiting_room::verify(event, self.user, token))
            .transpose()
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

/// A hold to make: its parts, or for a hold of a bundle, the bundle, how many, and what the buyer
/// asked, whose parts [`parts`] reads.
pub(crate) enum Unit {
    Parts(Vec<Spec>),
    Bundle(Box<Bundle>, i64, Ask),
}

/// What a buyer asked of each part of a hold, but its ticket type and how many.
#[derive(Clone, Debug)]
pub(crate) struct Ask {
    seats: Option<Vec<i64>>,
    accessible: bool,
    user: Option<i64>,
    seconds: i64,
    admission: Option<i64>,
}

impl Ask {
    fn spec(&self, ticket_type: TicketType, quantity: i64, bundle: Option<InBundle>) -> Spec {
        Spec {
            ticket_type,
            quantity,
            seats: self.seats.clone(),
            accessible: self.accessible,
            user: self.user,
            seconds: self.seconds,
            waitlist_entry: None,
            admission: self.admission,
            bundle,
        }
    }
}

/// Each hold's parts, or why it can't be held, reading each bundle's ticket types once for them
/// all: a hold of a bundle is a hold of each of its ticket types, in id order.
pub(crate) async fn parts(units: Vec<Unit>) -> laravel::Result<Vec<Result<Vec<Spec>, Error>>> {
    let mut contents: HashMap<i64, Vec<(TicketType, i64)>> = HashMap::new();
    let mut parts = Vec::with_capacity(units.len());
    for unit in units {
        let (bundle, quantity, ask) = match unit {
            Unit::Parts(specs) => {
                parts.push(Ok(specs));
                continue;
            }
            Unit::Bundle(bundle, quantity, ask) => (bundle, quantity, ask),
        };
        if let Entry::Vacant(read) = contents.entry(bundle.id) {
            read.insert(bundle.contents().await?);
        }
        let contents = &contents[&bundle.id];
        if contents.is_empty() {
            parts.push(Err(
                bundle.invalid("it has no ticket types; put some in it first")
            ));
            continue;
        }
        parts.push(
            (contents.iter())
                .map(|(ticket_type, each)| {
                    let n = each.saturating_mul(quantity);
                    check_quantity(ticket_type, n)?;
                    let part = InBundle {
                        id: bundle.id,
                        price: bundle.price,
                        quantity,
                        each: *each,
                    };
                    Ok(ask.spec(ticket_type.clone(), n, Some(part)))
                })
                .collect(),
        );
    }
    Ok(parts)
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
    /// For a part of a hold of a bundle, the bundle.
    pub bundle: Option<InBundle>,
}

/// A part's bundle: what one costs, how many the hold holds, and how many of the part's ticket
/// type one has.
#[derive(Clone, Debug)]
pub(crate) struct InBundle {
    pub id: i64,
    /// What one bundle costs.
    pub price: Money,
    /// How many bundles the hold holds.
    pub quantity: i64,
    /// How many of the part's ticket type one bundle has.
    pub each: i64,
}

/// A hold of a batch that got its stock: its seats, and the admission it counted against.
struct Granted<'a> {
    spec: &'a Spec,
    places: Vec<Place>,
    admission: Option<i64>,
}

/// Make a hold, of one ticket type or a bundle's, in the caller's transaction, as a batch of
/// one, and return its parts: see [`reserve_all`].
pub(crate) async fn reserve(unit: &[Spec]) -> laravel::Result<Vec<HoldRecord>> {
    reserve_all(&[unit])
        .await?
        .pop()
        .unwrap_or_else(|| Err(laravel::Error::msg("the hold wasn't made; hold again")))
}

/// Make holds in the caller's transaction, each as it would be made alone, one after another in
/// the order given, and return each hold's parts or its refusal. Each hold is of one ticket type,
/// or of a bundle's: a part per ticket type, the same ticket types, in id order, for every hold
/// of the batch.
///
/// First, for each ticket type, one conditional update takes the stock for all the holds' parts
/// of it, ticket type then pool, so on SQLite the transaction's first statement takes the write
/// lock; holds of several ticket types with pools lock all their rows first, ticket types then
/// pools. When there isn't that much, a part alone is refused, and for several the rows are
/// locked and read, and what's left is shared out first come, first served: each hold that fits
/// gets its tickets, and one that doesn't is [`Error::SoldOut`] without stopping a smaller one
/// behind it. A ticket type with seats then reads its seats, under its row lock, and each part
/// gets the seats it chose, or the best side by side, or a refusal. The users' counts against
/// their limits, and the admissions, of the parts that may get their stock are read once, and
/// shared out the same way: each part is counted on its own, and one that would pass a limit or
/// its admission is refused without stopping one behind it. A hold gets every part or none: one
/// refused gives back what its other parts got, so the next hold may have it. The counts are then
/// a statement per table, the parts and their [`TicketsHeld`] events one insert per ticket type,
/// and their seats one update. A whole batch fails only with [`Error::NotOnSale`], or a database
/// error, which rolls the transaction back.
pub(crate) async fn reserve_all(
    units: &[&[Spec]],
) -> laravel::Result<Vec<laravel::Result<Vec<HoldRecord>>>> {
    let Some(first) = units.first() else {
        return Ok(Vec::new());
    };
    // The event's row first, as its foreign keys would lock it after the ticket types' rows,
    // which a ticket type deleted at once waits for under it.
    crate::models::event::share(first[0].ticket_type.event_id).await?;
    if first.len() > 1 {
        let stocks: Vec<Stock> = first
            .iter()
            .map(|spec| Stock::of(&spec.ticket_type))
            .collect();
        Stock::lock_all(&stocks).await?;
    }
    let parts: Vec<Vec<&Spec>> = (0..first.len())
        .map(|part| units.iter().map(|unit| &unit[part]).collect())
        .collect();
    let mut lanes = Vec::with_capacity(parts.len());
    for specs in &parts {
        lanes.push(Lane::open(specs).await?);
    }
    let pools = pools(&lanes);
    for (lane, specs) in lanes.iter_mut().zip(&parts) {
        lane.read(specs, &pools).await?;
    }
    // The counts and admissions of the holds that may get their stock, read once...
    let fitting: Vec<(&TicketType, &Spec)> = (units.iter())
        .flat_map(|unit| lanes.iter().zip(*unit))
        .filter(|(lane, spec)| spec.quantity <= lane.available(&pools))
        .map(|(lane, spec)| (lane.ticket_type, spec))
        .collect();
    let buyers: Vec<(&TicketType, i64)> = (fitting.iter())
        .filter_map(|(ticket_type, spec)| spec.user.map(|user| (*ticket_type, user)))
        .collect();
    let entries: Vec<i64> = fitting
        .iter()
        .filter_map(|(_, spec)| spec.admission)
        .collect();
    // The admissions first, as every transaction takes them before the event's counts...
    let admissions = Admissions::read(first[0].ticket_type.event_id, entries).await?;
    let mut shared = Shared {
        pools,
        purchases: Purchases::read(&buyers).await?,
        admissions,
    };
    let mut outcomes = Vec::with_capacity(units.len());
    for unit in units {
        let mut parts = Vec::with_capacity(unit.len());
        let mut refusal = None;
        for (lane, spec) in lanes.iter_mut().zip(*unit) {
            match lane.grant(spec, &mut shared).await? {
                Ok(granted) => parts.push(granted),
                Err(refused) => {
                    refusal = Some(refused);
                    break;
                }
            }
        }
        outcomes.push(match refusal {
            Some(refusal) => {
                for (lane, granted) in lanes.iter_mut().zip(parts) {
                    lane.revoke(granted, &mut shared);
                }
                Err(refusal)
            }
            None => Ok(parts),
        });
    }
    // ...and written once...
    shared.purchases.write().await?;
    shared.admissions.write().await?;
    // What a ticket type gives back first, so a pool it shares has it for the others...
    for lane in &lanes {
        lane.give_back().await?;
    }
    for lane in &lanes {
        lane.take().await?;
    }
    let mut records = write_holds(&lanes, &outcomes).await?.into_iter();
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

/// What's left of each pool for the holds of a batch, when a ticket type in it couldn't take its
/// stock, which they share out as they do their ticket types': what the pool had when the first
/// such ticket type read it, with every row locked, and what the ticket types before it took. A
/// pool several ticket types share is so counted once.
fn pools(lanes: &[Lane<'_>]) -> HashMap<i64, i64> {
    let mut pools = HashMap::new();
    for (n, lane) in lanes.iter().enumerate() {
        let (Some(pool), Some(left)) = (lane.stock.pool, lane.pool_left) else {
            continue;
        };
        let before = lanes[..n]
            .iter()
            .filter(|other| other.stock.pool == Some(pool));
        let taken: i64 = before.map(|other| other.taken).sum();
        pools.entry(pool).or_insert(left.saturating_add(taken));
    }
    pools
}

/// What the holds of a batch share out besides their ticket types' stock: what's left of each
/// pool, and their buyers' counts against their limits and admissions.
struct Shared {
    pools: HashMap<i64, i64>,
    purchases: Purchases,
    admissions: Admissions,
}

/// Whether a hold was neither let in from a waiting room nor offered from the waitlist.
const fn unqueued(spec: &Spec) -> bool {
    spec.admission.is_none() && spec.waitlist_entry.is_none()
}

/// A batch's holds of one ticket type: the stock its update took, what's left to share out, and
/// the seats, limits and admissions each hold gets in turn.
struct Lane<'a> {
    ticket_type: &'a TicketType,
    stock: Stock,
    /// What the batch's stock update took.
    taken: i64,
    /// What's left of the ticket type for the holds still to come.
    left: i64,
    /// What was left of the pool when the update didn't take enough, for `pools` to share out.
    pool_left: Option<i64>,
    /// What the holds given their tickets have.
    held: i64,
    /// Whether none of its holds was let in from a waiting room or offered from the waitlist.
    outside: bool,
    /// The refusal of holds without an admission, when the sale has a waiting room.
    required: Option<Error>,
    seating: Option<Seating>,
}

impl<'a> Lane<'a> {
    /// Take the stock for `specs`, holds of one ticket type, and read what sharing it out needs.
    async fn open(specs: &[&'a Spec]) -> laravel::Result<Self> {
        let ticket_type = &specs[0].ticket_type;
        let stock = Stock::of(ticket_type);
        // Saturating, so holds asking for absurd numbers are refused one by one below...
        let total = specs
            .iter()
            .map(|spec| spec.quantity)
            .fold(0, i64::saturating_add);
        // Holds none of which was let in from a waiting room, nor offered from the waitlist, take
        // stock only while the sale has no waiting room, at no cost...
        let outside = specs.iter().all(|spec| unqueued(spec));
        let event = ticket_type.event_id;
        let mut required = None;
        let (taken, left, pool_left) = if stock.hold(total, outside.then_some(event)).await? {
            (total, total, None)
        } else if let [spec] = specs {
            // A hold alone that doesn't fit has nothing to share, so it needs no lock, and what's
            // left is only for its refusal...
            let left = stock.available(false).await?;
            if left >= spec.quantity {
                if outside && waiting_room::exists(event).await? {
                    required = Some(waiting_room::required(event).await?);
                } else {
                    changed_since(ticket_type).await?;
                }
            }
            (0, left.min(spec.quantity - 1), None)
        } else {
            let (left, pool_left) = stock.left(true).await?;
            if pool_left.map_or(left, |pool| left.min(pool)) >= total {
                changed_since(ticket_type).await?;
            }
            (0, left, pool_left)
        };
        Ok(Self {
            ticket_type,
            stock,
            taken,
            left,
            pool_left,
            held: 0,
            outside,
            required,
            seating: None,
        })
    }

    /// Read what sharing out the stock to `specs` needs, only when one of them may get some, so a
    /// sold-out rush reads nothing: whether holds without an admission are refused, when the sale
    /// has a waiting room, and the seats.
    async fn read(&mut self, specs: &[&'a Spec], pools: &HashMap<i64, i64>) -> laravel::Result<()> {
        let event = self.ticket_type.event_id;
        let left = self.available(pools);
        if self.required.is_none()
            && !(self.outside && self.taken > 0)
            && specs
                .iter()
                .any(|spec| unqueued(spec) && spec.quantity <= left)
            && waiting_room::exists(event).await?
        {
            self.required = Some(waiting_room::required(event).await?);
        }
        if self.stock.seated && specs.iter().any(|spec| spec.quantity <= left) {
            self.seating = Some(Seating::read(self.ticket_type, specs).await?);
        }
        Ok(())
    }

    /// What's left for the next hold: of the ticket type, or of its pool, if that's less.
    fn available(&self, pools: &HashMap<i64, i64>) -> i64 {
        let pool = self.stock.pool.and_then(|pool| pools.get(&pool));
        pool.map_or(self.left, |pool| self.left.min(*pool))
    }

    /// Give `spec`, the next hold of the batch, its tickets, seats and counts, or say why not.
    async fn grant(
        &mut self,
        spec: &'a Spec,
        shared: &mut Shared,
    ) -> laravel::Result<Result<Granted<'a>, Error>> {
        let ticket_type = self.ticket_type;
        if let Some(refusal) = self.required.as_ref().filter(|_| unqueued(spec)) {
            return Ok(Err(refusal.clone()));
        }
        if let (false, Some(seats)) = (self.stock.seated, &spec.seats) {
            return Ok(Err(Error::SeatNotForSale {
                ticket_type: ticket_type.name.clone(),
                seat: seats.first().copied().unwrap_or(0),
            }));
        }
        let left = self.available(&shared.pools);
        if spec.quantity > left {
            return Ok(Err(Error::SoldOut {
                ticket_type: ticket_type.name.clone(),
                requested: spec.quantity,
                available: left,
            }));
        }
        let places = match &mut self.seating {
            Some(seating) => match seating.take(spec).await? {
                Ok(places) => places,
                Err(refusal) => return Ok(Err(refusal)),
            },
            None => Vec::new(),
        };
        if let Some(user) = spec.user
            && let Err(over) = shared.purchases.count(ticket_type, user, spec.quantity)
        {
            if let Some(seating) = &mut self.seating {
                seating.put_back(&places);
            }
            return Ok(Err(over_limit(ticket_type, over).await?));
        }
        // The admission after the counts, which a refusal of it gives back...
        let admission = match spec.admission {
            Some(admission) => match shared.admissions.take(admission, spec.quantity).await? {
                Ok(counted) => counted.then_some(admission),
                Err(refusal) => {
                    if let Some(user) = spec.user {
                        shared.purchases.uncount(ticket_type, user, spec.quantity);
                    }
                    if let Some(seating) = &mut self.seating {
                        seating.put_back(&places);
                    }
                    return Ok(Err(refusal));
                }
            },
            None => None,
        };
        self.count(spec.quantity, &mut shared.pools);
        Ok(Ok(Granted {
            spec,
            places,
            admission,
        }))
    }

    /// Give back what `grant` gave a part of a hold of a bundle whose other part was refused.
    fn revoke(&mut self, granted: Granted<'a>, shared: &mut Shared) {
        let spec = granted.spec;
        if let Some(admission) = granted.admission {
            shared.admissions.give_back(admission, spec.quantity);
        }
        if let Some(user) = spec.user {
            shared
                .purchases
                .uncount(self.ticket_type, user, spec.quantity);
        }
        if let Some(seating) = &mut self.seating {
            seating.put_back(&granted.places);
        }
        self.count(-spec.quantity, &mut shared.pools);
    }

    /// Count `quantity` more as held, from what's left of the ticket type and any pool it shares.
    fn count(&mut self, quantity: i64, pools: &mut HashMap<i64, i64>) {
        if let Some(pool) = self.stock.pool.and_then(|pool| pools.get_mut(&pool)) {
            *pool -= quantity;
        }
        self.left -= quantity;
        self.held += quantity;
    }

    /// Give back what the batch took and its holds don't have.
    async fn give_back(&self) -> laravel::Result<()> {
        if self.held < self.taken {
            self.stock.release(self.taken - self.held).await?;
        }
        Ok(())
    }

    /// Take what the batch shared out and didn't take.
    async fn take(&self) -> laravel::Result<()> {
        if self.held > self.taken && !self.stock.hold(self.held - self.taken, None).await? {
            changed_since(self.ticket_type).await?;
            return Err(laravel::Error::msg(
                "the stock changed while its rows were locked; hold again",
            ));
        }
        Ok(())
    }
}

/// Refuse holds made with a ticket type loaded before its seats, its pool or its limits per order
/// or per user changed, whose stock update found the row changed, where what's left would have
/// been enough.
async fn changed_since(ticket_type: &TicketType) -> laravel::Result<()> {
    let unchanged = db::table(TYPES)
        .filter(col("id").eq(ticket_type.id))
        .filter(Stock::of(ticket_type).unchanged())
        .exists()
        .await?;
    if !unchanged {
        return Err(laravel::Error::msg(format!(
            "{}'s seats, pool or limits changed after it was loaded; load it again and hold again",
            ticket_type.name
        )));
    }
    Ok(())
}

/// Write the holds that got every part, with each ticket type's parts priced once and inserted in
/// one statement, their seats and their [`TicketsHeld`] events, and return each hold's parts in
/// the same order.
async fn write_holds(
    lanes: &[Lane<'_>],
    outcomes: &[Result<Vec<Granted<'_>>, Error>],
) -> laravel::Result<Vec<Vec<HoldRecord>>> {
    let holds: Vec<&[Granted]> = outcomes
        .iter()
        .filter_map(|outcome| outcome.as_deref().ok())
        .collect();
    if holds.is_empty() {
        return Ok(Vec::new());
    }
    let mut prices = Vec::with_capacity(lanes.len());
    for lane in lanes {
        let Some(price) = lane.ticket_type.current_price().await? else {
            return Err(Error::NotOnSale {
                ticket_type: lane.ticket_type.name.clone(),
            }
            .into());
        };
        prices.push(price);
    }
    let now = clock::now()?;
    let mut written: Vec<Vec<HoldRecord>> = holds.iter().map(|_| Vec::new()).collect();
    for (part, (lane, price)) in lanes.iter().zip(&prices).enumerate() {
        let ticket_type = lane.ticket_type;
        let rows = holds
            .iter()
            .zip(&written)
            .map(|(parts, done)| {
                let (spec, places) = (parts[part].spec, &parts[part].places);
                let subtotal = match &spec.bundle {
                    Some(bundle) => {
                        let each: Vec<i64> = (parts.iter())
                            .map(|granted| {
                                granted.spec.bundle.as_ref().map_or(1, |bundle| bundle.each)
                            })
                            .collect();
                        bundle_shares(bundle.price, bundle.quantity, &each, &prices)[part]
                    }
                    None if places.is_empty() => price.times(spec.quantity)?,
                    None => Money {
                        amount: places
                            .iter()
                            .map(|place| place.price.unwrap_or(price.amount))
                            .sum(),
                        ..*price
                    },
                };
                Ok(values! {
                    event_id: ticket_type.event_id,
                    ticket_type_id: ticket_type.id,
                    user_id: spec.user,
                    quantity: spec.quantity,
                    unit_price_amount: price.amount,
                    unit_price_currency: &price.currency,
                    subtotal_amount: subtotal.amount,
                    subtotal_currency: &subtotal.currency,
                    status: HoldStatus::Active,
                    expires_at: clock::later(spec.seconds)?,
                    waitlist_entry_id: spec.waitlist_entry,
                    admission_id: parts[part].admission,
                    bundle_id: spec.bundle.as_ref().map(|bundle| bundle.id),
                    bundle_quantity: spec.bundle.as_ref().map(|bundle| bundle.quantity),
                    // The other parts name the first, which names itself below...
                    bundle_hold_id: done.first().map(|first| first.id),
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
            .limit(holds.len() as u64)
            .get()
            .await?;
        records.reverse();
        let seated: Vec<(i64, &[Place])> = records
            .iter()
            .zip(&holds)
            .map(|(record, parts)| (record.id, parts[part].places.as_slice()))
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
        for (parts, record) in written.iter_mut().zip(records) {
            parts.push(record);
        }
    }
    let firsts: Vec<&mut HoldRecord> = written
        .iter_mut()
        .filter_map(|parts| parts.first_mut())
        .filter(|first| first.bundle_id.is_some())
        .collect();
    if !firsts.is_empty() {
        let ids: Vec<i64> = firsts.iter().map(|first| first.id).collect();
        db::table(HOLDS)
            .filter(col("id").is_in(ids))
            .update(values! { bundle_hold_id: col("id") })
            .await?;
        for first in firsts {
            first.bundle_hold_id = Some(first.id);
        }
    }
    Ok(written)
}

/// What each part of a hold of `quantity` bundles at `price` costs, part by part, `each` of its
/// ticket type a bundle at `prices` alone: the bundles' price split by what each would cost alone,
/// so the parts add up to it.
pub(crate) fn bundle_shares(
    price: Money,
    quantity: i64,
    each: &[i64],
    prices: &[Money],
) -> Vec<Money> {
    let mut weights: Vec<i64> = (each.iter().zip(prices))
        .map(|(each, price)| price.amount.saturating_mul(*each))
        .collect();
    // Ticket types that cost nothing alone share it by how many there are...
    if weights.iter().all(|weight| *weight == 0) {
        weights = each.to_vec();
    }
    (crate::money::shares(price, &weights).into_iter())
        .map(|one| Money {
            amount: one.amount.saturating_mul(quantity),
            ..price
        })
        .collect()
}

/// The refusal for a limit the hold would pass, with what the user had.
pub(crate) async fn over_limit(
    ticket_type: &TicketType,
    over: OverLimit,
) -> laravel::Result<Error> {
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
/// that isn't active, or that another server is ending, does nothing. Boxed, as a webhook's
/// handling is, so the requests and sweeps waiting on it keep their stack small in debug builds.
pub(crate) fn end(
    id: i64,
    to: HoldStatus,
) -> Pin<Box<dyn Future<Output = laravel::Result<bool>> + Send>> {
    Box::pin(async move {
        let ended =
            db::transaction_with_attempts(5, async |_| end_in_transaction(id, to, None).await)
                .await?;
        let Some(Ended { session }) = ended else {
            return Ok(false);
        };
        if let Some(order) = session
            && let Err(error) = payments::gateway().await?.expire_checkout(&order).await
        {
            tracing::warn!(order = order.id, %error, "A checkout session couldn't be expired");
        }
        Ok(true)
    })
}

/// End the hold in the caller's transaction: give its stock back, close its unpaid order and
/// waitlist offer, offer the stock to the waitlist, but not `deleting`'s, the ticket type being
/// deleted, and record the event.
pub(crate) async fn end_in_transaction(
    id: i64,
    to: HoldStatus,
    deleting: Option<i64>,
) -> laravel::Result<Option<Ended>> {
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
    // A hold of a bundle ends every part, under the first's row lock, each by its id: an update
    // by `bundle_hold_id` would lock gaps on MySQL that a batch holding the ticket types inserts
    // its holds in...
    let parts = hold.parts().await?;
    for part in &parts[1..] {
        transition(part.id, HoldStatus::Active, to).await?;
    }
    let ticket_types = ticket_types(&parts).await?;
    for (part, ticket_type) in parts.iter().zip(&ticket_types) {
        Stock::of(ticket_type).release(part.quantity).await?;
        if ticket_type.seated {
            seats::release(part.id).await?;
        }
        if let Some(admission) = part.admission_id {
            waiting_room::give_back(admission, part.quantity).await?;
        }
        if let Some(user) = part.user_id {
            stock::uncount_purchase(ticket_type, user, part.quantity).await?;
        }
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
    for part in &parts {
        let (event, hold_id, ticket_type_id, user_id, quantity) = (
            outbox::id(),
            part.id,
            part.ticket_type_id,
            part.user_id,
            part.quantity,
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
    }
    for ticket_type in ticket_types.iter().filter(|kept| Some(kept.id) != deleting) {
        Waitlist::offer(ticket_type).await?;
    }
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

/// The ticket types of a hold's parts, in the caller's transaction, with their rows locked first
/// for several, as [`Stock::lock_all`] locks them.
pub(crate) async fn ticket_types(parts: &[HoldRecord]) -> laravel::Result<Vec<TicketType>> {
    let ids: Vec<i64> = parts.iter().map(|part| part.ticket_type_id).collect();
    let read = TicketType::query()
        .filter(TicketType::id.is_in(ids))
        .get()
        .await?;
    let mut ticket_types = Vec::with_capacity(parts.len());
    for part in parts {
        match read
            .iter()
            .find(|ticket_type| ticket_type.id == part.ticket_type_id)
        {
            Some(ticket_type) => ticket_types.push(ticket_type.clone()),
            // Gone, so it fails as it did...
            None => ticket_types.push(TicketType::find_or_fail(part.ticket_type_id).await?),
        }
    }
    if ticket_types.len() > 1 {
        let stocks: Vec<Stock> = ticket_types.iter().map(Stock::of).collect();
        Stock::lock_all(&stocks).await?;
    }
    Ok(ticket_types)
}

/// The active holds whose time is up by the database's clock, oldest first: a hold of a bundle by
/// its first part, which ends them all.
pub(crate) async fn due(limit: u64) -> laravel::Result<Vec<i64>> {
    db::table(HOLDS)
        .filter(col("status").eq(HoldStatus::Active) & col("expires_at").le(clock::now()?))
        .filter(firsts())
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
