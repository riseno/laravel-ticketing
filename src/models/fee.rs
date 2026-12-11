use laravel::model::{BelongsTo, Changes, Draft, Hooks, model};
use laravel::time::Timestamp;
use laravel_currency::Currency;

use crate::models::tax_rate;
use crate::money::nullable;
use crate::{Error, Event, Money, TicketType};

/// A booking fee on an event's orders: a fixed amount per ticket, a fixed amount per order, or a
/// percentage of what the tickets cost after their discount. An order shows each fee as a line of
/// its own, and its `fees` adds them up.
///
/// A fee is passed to the buyer, unless it's `absorbed(true)`: then the organiser pays it, and the
/// order records it without charging it. It's untaxed, unless it's `taxed(true)`: then it's
/// taxed as the tickets it's charged on are, split by what they cost. And a refund of tickets
/// gives back their share of it, unless it's `refundable(false)`. An order keeps its fees as they
/// were when it was made.
///
/// A fee costs nothing on an order whose tickets cost nothing after their discount, such as with
/// a code for all of it.
///
/// ```no_run
/// use laravel_ticketing::{Event, Money};
///
/// # async fn example(concert: Event) -> laravel::Result<()> {
/// concert.fees().create().name("Booking fee").amount(Money::of("1.50", "USD")?).await?;
/// concert.fees().create().name("Service fee").amount(Money::of("2.00", "USD")?).per_order(true).await?;
/// concert.fees().create().name("Card fee").percent("2.5").refundable(false).await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_fees", hooks)]
#[non_exhaustive]
pub struct Fee {
    pub id: i64,
    pub event_id: i64,
    /// What the buyer sees, such as `Booking fee`.
    pub name: String,
    /// A fixed fee's amount in its currency's minor units, which [`amount`](Self::amount) reads as
    /// money.
    #[serde(skip)]
    pub amount_amount: Option<i64>,
    #[serde(skip)]
    pub amount_currency: Option<Currency>,
    /// A percentage fee's rate, in percent, as decimal text, such as `"2.5"`.
    pub percent: Option<String>,
    /// Whether a fixed fee is charged once an order, rather than once a ticket.
    #[default]
    pub per_order: bool,
    /// Whether it's taxed, as the tickets it's charged on are.
    #[default]
    pub taxed: bool,
    /// Whether the organiser pays it, so the buyer doesn't.
    #[default]
    pub absorbed: bool,
    /// Whether a refund of tickets gives back their share of it, which it does unless it says
    /// `false`.
    #[default]
    pub refundable: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub event: BelongsTo<Event>,
}

impl Fee {
    /// A fixed fee's amount, per ticket or, with `per_order`, per order: `None` for a percentage.
    ///
    /// ```no_run
    /// # fn example(fee: laravel_ticketing::Fee) {
    /// match fee.amount() {
    ///     Some(amount) => println!("{} {amount}", fee.name),
    ///     None => println!("{} {}%", fee.name, fee.percent.unwrap_or_default()),
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn amount(&self) -> Option<Money> {
        nullable(self.amount_amount, self.amount_currency)
    }
}

impl FeeCreate {
    /// A fixed fee of `amount`, charged once a ticket, or with `per_order(true)`, once an order.
    /// It must be in the currency of the event's ticket types.
    ///
    /// ```no_run
    /// use laravel_ticketing::{Event, Money};
    ///
    /// # async fn example(concert: Event) -> laravel::Result<()> {
    /// concert.fees().create().name("Booking fee").amount(Money::of("1.50", "USD")?).await?;
    /// # Ok(()) }
    /// ```
    pub fn amount(self, amount: Money) -> Self {
        self.amount_amount(amount.amount)
            .amount_currency(amount.currency)
    }
}

impl Hooks for Fee {
    async fn creating(fee: &mut Draft<Self>) -> laravel::Result<()> {
        check(
            fee.get(Self::event_id).copied().unwrap_or_default(),
            &fee.get(Self::name).cloned().unwrap_or_default(),
            nullable(
                fee.get(Self::amount_amount).copied().flatten(),
                fee.get(Self::amount_currency).copied().flatten(),
            ),
            fee.get(Self::percent).cloned().flatten(),
            fee.get(Self::per_order).copied().unwrap_or_default(),
        )
        .await
    }

    async fn updating(&mut self, _changes: &Changes<Self>) -> laravel::Result<()> {
        check(
            self.event_id,
            &self.name,
            self.amount(),
            self.percent.clone(),
            self.per_order,
        )
        .await
    }
}

/// Refuse a fee without a name, with both an amount and a percent or neither, a percent per order
/// or not from 0 to 100, or an amount below nothing or in another currency than `event`'s tickets.
async fn check(
    event: i64,
    name: &str,
    amount: Option<Money>,
    percent: Option<String>,
    per_order: bool,
) -> laravel::Result<()> {
    let invalid = |message: &str| Error::InvalidFee {
        fee: name.to_owned(),
        message: message.to_owned(),
    };
    if name.trim().is_empty() {
        return Err(invalid("give it the name buyers see, such as Booking fee").into());
    }
    match (amount, percent) {
        (Some(_), Some(_)) | (None, None) => Err(invalid(
            "give it an amount or a percent, and only one: a fee of both is two fees",
        )
        .into()),
        (None, Some(_)) if per_order => {
            Err(invalid("a percentage is of the order's tickets, so leave out per_order").into())
        }
        (None, Some(percent)) if tax_rate::percent(&percent).is_none() => {
            Err(invalid("its percent must be a number from 0 to 100, such as 2.5").into())
        }
        (Some(amount), None) if amount.is_negative() => {
            Err(invalid("its amount can't be less than nothing").into())
        }
        (Some(amount), None) => match TicketType::other_currency(event, amount.currency).await? {
            Some(other) => Err(invalid(&format!(
                "it's in {}, and the event's tickets are in {other}",
                amount.currency
            ))
            .into()),
            None => Ok(()),
        },
        (None, Some(_)) => Ok(()),
    }
}
