use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, Changes, Draft, HasMany, Hooks, model};
use laravel::time::Timestamp;

use laravel_currency::Currency;

use crate::database::stock::Stock;
use crate::database::{clock, latest, stock};
use crate::models::hold::{self, HOLDS};
use crate::models::order::ORDERS;
use crate::{
    Error, Event, EventSeat, Fee, HoldRequest, HoldStatus, Money, Pool, PriceTier, PromoCode,
    QuoteRequest, TaxRate, Waitlist,
};

/// What a ticket is, as the business defines it: a name, a price, a capacity, and optionally a
/// time slot, a shared [`Pool`], [`PriceTier`]s, limits per order and per user, and seats.
///
/// A ticket type with seats sells one ticket per seat, which [`add_seats`](Self::add_seats) puts
/// on sale: a hold of it takes the seats it chose, or the best side by side.
///
/// `sold` and `held` are counters the database keeps: a hold adds to `held` only while
/// `capacity - sold - held` covers it, so no number of servers can sell more than `capacity`.
///
/// An event with fixed fees or promo codes with an amount off sells in their currency: a ticket
/// type made or changed into another is refused with [`Error::InvalidFee`] or
/// [`Error::InvalidPromoCode`]. Its pool, and whether it has seats, stay while it has tickets
/// held or sold, as they give their stock back to them: an update of either is refused with
/// [`Error::TicketTypeInUse`]. One with orders, its own or a bundle's, can't be deleted:
/// `delete` fails with [`Error::NotDeletable`]. One with active holds releases them first, a
/// bundle's whole, so they give back their pool's stock and their buyers' counts. Its `deleting`
/// hook deletes it, in the transaction that checks, so `TicketType::destroy` counts none, though
/// `Deleted` still fires.
///
/// ```no_run
/// use laravel::prelude::*;
/// use laravel_ticketing::{Event, Money};
///
/// # async fn example(concert: Event, ten: laravel::time::Timestamp, half_past: laravel::time::Timestamp) -> laravel::Result<()> {
/// let ga = concert
///     .ticket_types()
///     .create()
///     .name("General admission")
///     .capacity(500)
///     .price(Money::of("49.00", "USD")?)
///     .max_per_order(4)
///     .max_per_user(6)
///     .await?;
///
/// // A timed slot is a ticket type with a start and an end.
/// let morning = concert
///     .ticket_types()
///     .create()
///     .name("10:00 entry")
///     .capacity(50)
///     .price(Money::of("15.00", "USD")?)
///     .slot_starts_at(ten)
///     .slot_ends_at(half_past)
///     .await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_ticket_types", hooks)]
#[non_exhaustive]
pub struct TicketType {
    pub id: i64,
    pub event_id: i64,
    pub pool_id: Option<i64>,
    pub name: String,
    /// The price when no [`PriceTier`] is on.
    #[embed]
    pub price: Money,
    /// How many it sells: for a ticket type with seats, its number of seats, which adding seats
    /// sets.
    pub capacity: i64,
    /// Paid for, kept up to date by the database.
    #[default]
    pub sold: i64,
    /// Set aside by holds that haven't been paid for or released yet.
    #[default]
    pub held: i64,
    /// The most one hold may take.
    pub max_per_order: Option<i64>,
    /// The most one user may hold and buy, together.
    pub max_per_user: Option<i64>,
    /// When a timed slot starts, for a ticket type that is one.
    pub slot_starts_at: Option<Timestamp>,
    pub slot_ends_at: Option<Timestamp>,
    /// Whether it sells seats, which adding seats makes it.
    #[default]
    pub seated: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub event: BelongsTo<Event>,
    #[belongs_to]
    pub pool: BelongsTo<Option<Pool>>,
    #[has_many]
    pub price_tiers: HasMany<PriceTier>,
    /// Its seats on sale, for a ticket type with seats.
    #[has_many]
    pub seats: HasMany<EventSeat>,
    /// Its own taxes, which it's taxed by in place of its event's.
    #[has_many]
    pub tax_rates: HasMany<TaxRate>,
}

impl TicketType {
    /// Start holding `quantity` of the ticket type: the best seats side by side for a ticket type
    /// with seats. Awaiting it takes the stock in one conditional update, or fails with
    /// [`Error::SoldOut`](crate::Error::SoldOut), so no number of buyers on any number of servers
    /// takes more than there is.
    ///
    /// ```no_run
    /// use laravel::prelude::*;
    ///
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let hold = ga.hold(2).for_user(&user).expires_in(10.minutes()).await?;
    /// # Ok(()) }
    /// ```
    pub const fn hold(&self, quantity: i64) -> HoldRequest<'_> {
        HoldRequest::new(self, quantity)
    }

    /// Start holding these seats of a ticket type with seats, by their ids, as the seat map gives
    /// them: one ticket each. Awaiting it holds every one of them or none, and fails with
    /// [`Error::SeatTaken`](crate::Error::SeatTaken), naming the seats another buyer has, on any
    /// number of servers.
    ///
    /// ```no_run
    /// # async fn example(reserved: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let hold = reserved.hold_seats([12, 13]).for_user(&user).await?;
    /// # Ok(()) }
    /// ```
    pub fn hold_seats(&self, seats: impl IntoIterator<Item = i64>) -> HoldRequest<'_> {
        HoldRequest::of_seats(self, seats)
    }

    /// Start pricing `quantity` of the ticket type as checkout would now, with its tax rates and
    /// the event's fees, without holding them: awaiting it gives the [`Quote`](crate::Quote)'s
    /// lines and totals. It checks no stock or limits, so the hold can still refuse. A ticket type
    /// with seats is priced at the best seats side by side a hold would take now.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let quote = ga.quote(2).with_promo("EARLY").await?;
    /// println!("2 tickets: {}, {} of it tax", quote.total, quote.tax);
    /// # Ok(()) }
    /// ```
    pub const fn quote(&self, quantity: i64) -> QuoteRequest<'_> {
        QuoteRequest::new(self, quantity)
    }

    /// Start pricing these seats of a ticket type with seats, by their ids, as checkout would
    /// now, each at its own price or the ticket type's, without holding them. It checks no stock,
    /// so a seat may be taken by the time it's held.
    ///
    /// ```no_run
    /// # async fn example(reserved: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let quote = reserved.quote_seats([12, 13]).await?;
    /// # Ok(()) }
    /// ```
    pub fn quote_seats(&self, seats: impl IntoIterator<Item = i64>) -> QuoteRequest<'_> {
        QuoteRequest::of_seats(self, seats)
    }

    /// The tax rates its tickets are taxed by: its own, when it has any, or else its event's,
    /// read in one query. A query, as a relation's is.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// for rate in ga.applicable_tax_rates().get().await? {
    ///     let included = if rate.inclusive { "included" } else { "added at checkout" };
    ///     println!("{} {}%, {included}", rate.name, rate.percent);
    /// }
    /// # Ok(()) }
    /// ```
    pub fn applicable_tax_rates(&self) -> db::Builder<TaxRate> {
        let own = db::table("ticketing_tax_rates")
            .select(["id"])
            .filter(col("ticket_type_id").eq(self.id));
        TaxRate::query()
            .filter(
                TaxRate::ticket_type_id.eq(self.id)
                    | (TaxRate::event_id.eq(self.event_id) & !db::exists(own)),
            )
            .order_by(TaxRate::id)
    }

    /// The booking fees its tickets pay: its event's, as fees are an event's. A query, as a
    /// relation's is.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// for fee in ga.fees().get().await? {
    ///     println!("{}: {}{}", fee.name, fee.amount.money().map(|amount| amount.to_string()).unwrap_or_default(), fee.percent);
    /// }
    /// # Ok(()) }
    /// ```
    pub fn fees(&self) -> db::Builder<Fee> {
        Fee::query()
            .filter(Fee::event_id.eq(self.event_id))
            .order_by(Fee::id)
    }

    /// What's left to hold, as of when the ticket type was loaded. A shared [`Pool`] may have
    /// less.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let left = ga.fresh().await?.map_or(0, |ga| ga.available());
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub const fn available(&self) -> i64 {
        self.capacity - self.sold - self.held
    }

    /// The price now, by the database's clock: the tier on sale now that started last, or
    /// `price` when the ticket type has no tiers. `None` when it has tiers and none is on.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// if let Some(price) = ga.current_price().await? {
    ///     println!("{} for {price}", ga.name);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn current_price(&self) -> laravel::Result<Option<Money>> {
        let now = clock::now()?;
        let tiers = || db::table("ticketing_price_tiers").filter(col("ticket_type_id").eq(self.id));
        let on = |column: &str| {
            (tiers().select([column]))
                .filter(col("starts_at").is_null() | col("starts_at").le(now.clone()))
                .filter(col("ends_at").is_null() | col("ends_at").gt(now.clone()))
                .order_by(db::raw!("starts_at IS NULL"))
                .order_by(col("starts_at").desc())
                .order_by(col("id").desc())
                .limit(1)
        };
        // One read: whether it has tiers, and the price of the one on...
        let read: Option<(i64, Option<i64>, Option<String>)> = db::table(stock::TYPES)
            .select([
                tiers().select([col("id").count()]).alias("tiers"),
                on("price_amount").alias("amount"),
                on("price_currency").alias("currency"),
            ])
            .filter(col("id").eq(self.id))
            .first()
            .await?;
        Ok(match read {
            Some((tiers, amount, currency)) if tiers > 0 => match (amount, currency) {
                (Some(amount), Some(currency)) => Some(Money::of_minor(amount, currency.as_str())?),
                _ => None,
            },
            _ => Some(self.price),
        })
    }

    /// The waitlist for this ticket type, which offers stock that comes back to the people on
    /// it, oldest first.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// ga.waitlist().join(&user).await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub const fn waitlist(&self) -> Waitlist<'_> {
        Waitlist::new(self)
    }

    /// A currency other than `currency` that a ticket type of `event` is priced in, if one is,
    /// for a fee or an amount off that must be in the tickets' currency.
    pub(crate) async fn other_currency(
        event: i64,
        currency: Currency,
    ) -> laravel::Result<Option<Currency>> {
        Ok(Self::query()
            .filter(Self::event_id.eq(event) & Self::price.currency.ne(currency))
            .first()
            .await?
            .map(|ticket_type| ticket_type.price.currency))
    }
}

impl Hooks for TicketType {
    async fn creating(ticket_type: &mut Draft<Self>) -> laravel::Result<()> {
        let (Some(event), Some(currency)) = (
            ticket_type.get(Self::event_id).copied(),
            ticket_type.get(Self::price.currency).copied(),
        ) else {
            return Ok(());
        };
        let name = ticket_type.get(Self::name).cloned().unwrap_or_default();
        one_currency(event, &name, currency).await
    }

    async fn updating(&mut self, changes: &Changes<Self>) -> laravel::Result<()> {
        one_currency(self.event_id, &self.name, self.price.currency).await?;
        let change = match (changes.has(Self::pool_id), changes.has(Self::seated)) {
            (true, _) => "pool",
            (_, true) => "seats",
            _ => return Ok(()),
        };
        // Holds and orders give their stock back to the pool and seats the ticket type has then,
        // so they're kept while it has any: changed in one update that a hold taking stock at
        // once waits for, which then sees what it took, or makes take none...
        let kept = db::table(stock::TYPES)
            .filter(col("id").eq(self.id) & col("held").eq(0) & col("sold").eq(0))
            .update(values! { pool_id: self.pool_id, seated: self.seated })
            .await?;
        if kept == 0 {
            // ...but MySQL counts only the rows an update changes, so this one may have found
            // them changed already, by another copy of the ticket type.
            let now = Self::find_or_fail(self.id).await?;
            if (now.pool_id, now.seated) != (self.pool_id, self.seated) {
                return Err(Error::TicketTypeInUse {
                    ticket_type: self.name.clone(),
                    change,
                }
                .into());
            }
        }
        Ok(())
    }

    async fn deleting(&self) -> laravel::Result<()> {
        // A bundle's order is its first hold's, and each part's hold names the first...
        let id = self.id;
        let ordered = db::table(ORDERS).filter(db::raw!(
            "hold_id IN (SELECT COALESCE(bundle_hold_id, id) FROM ticketing_holds WHERE ticket_type_id = {id})"
        ));
        let shared = Self::query().filter(db::raw!(
            "id = {id} OR id IN (SELECT ticket_type_id FROM ticketing_bundle_items WHERE bundle_id IN (SELECT bundle_id FROM ticketing_bundle_items WHERE ticket_type_id = {id}))"
        ));
        let active = db::table(HOLDS)
            .select(["id", "bundle_hold_id"])
            .filter(col("ticket_type_id").eq(id) & col("status").eq(HoldStatus::Active));
        // ...and its foreign keys only the first part's ticket type, so it's the event's row that's
        // locked, as deleting the event locks it.
        db::transaction_with_attempts(5, async |_| {
            crate::models::event::lock(self.event_id).await?;
            if latest(ordered.clone())?.exists().await? {
                return Err(Error::NotDeletable {
                    name: self.name.clone(),
                }
                .into());
            }
            // Its active holds would go with it and keep their stock, a pool's and a bundle's
            // other parts' too, so they're released first, each whole by its first part, locked
            // as the sweeper locks one. A hold made at once waits for the event's row, so a plain
            // read finds them all. Then the rows of every ticket type they can be of, its own and
            // its bundles', and their pools' are locked, in the order holding takes them, as
            // ending several changes them in its own.
            let mut holds: Vec<i64> = (active.get::<(i64, Option<i64>)>().await?.into_iter())
                .map(|(part, first)| first.unwrap_or(part))
                .collect();
            holds.sort_unstable();
            holds.dedup();
            for &first in &holds {
                hold::lock(first).await?;
            }
            if !holds.is_empty() {
                let stocks: Vec<Stock> = shared.get().await?.iter().map(Stock::of).collect();
                Stock::lock_every(&stocks).await?;
            }
            for first in holds {
                hold::end_in_transaction(first, HoldStatus::Released, Some(id)).await?;
            }
            Self::query().filter(Self::id.eq(id)).delete().await?;
            Ok(())
        })
        .await
    }
}

/// Refuse a ticket type of `event` in `currency` when the event's fixed fees or amounts off are
/// in another, as they must be in its tickets' currency.
async fn one_currency(event: i64, name: &str, currency: Currency) -> laravel::Result<()> {
    let other = |kept: Currency, instead: &str| {
        format!(
            "it's in {kept}, and the ticket type {name} would be in {currency}, so price {name} in {kept}, or {instead} first"
        )
    };
    let fee = Fee::query()
        .filter(Fee::event_id.eq(event) & Fee::amount.currency.ne(currency))
        .first()
        .await?;
    if let Some(fee) = fee {
        let message = other(
            fee.amount.currency.unwrap_or(currency),
            "make the fee a percentage or delete it",
        );
        return Err(Error::InvalidFee {
            fee: fee.name,
            message,
        }
        .into());
    }
    let code = PromoCode::query()
        .filter(
            PromoCode::event_id.eq(event) & PromoCode::amount_off.amount_off_currency.ne(currency),
        )
        .first()
        .await?;
    match code {
        Some(code) => {
            let message = other(
                code.amount_off.amount_off_currency.unwrap_or(currency),
                "make the code a percentage off or delete it",
            );
            Err(Error::InvalidPromoCode {
                code: code.code,
                message,
            }
            .into())
        }
        None => Ok(()),
    }
}
