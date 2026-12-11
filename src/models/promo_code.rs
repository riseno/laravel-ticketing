use laravel::db::{self, col};
use laravel::model::{BelongsTo, Draft, Hooks, Model, model};
use laravel::time::Timestamp;
use laravel_currency::Currency;

use crate::database::clock;
use crate::money::{down_for_stripe, nullable};
use crate::{Error, Event, Money, TicketType};

/// A discount for an event's orders: a percentage or a fixed amount off, with an optional limit
/// on its uses and an optional expiry. Codes are stored in capitals and matched without regard to
/// case.
///
/// A use is taken when checkout starts, by one conditional update, so two buyers racing for the
/// last use leave one with it and the other with [`Error::PromoCodeUsedUp`]. A use comes back when
/// the order expires unpaid.
///
/// The discount comes off the tickets' prices before tax is worked out on them, as in Pretix: off
/// the price with tax for a rate the prices include, and off the price before tax for a rate added
/// at checkout. Fees aren't discounted.
///
/// ```no_run
/// use laravel_ticketing::{Event, Money};
///
/// # async fn example(concert: Event) -> laravel::Result<()> {
/// concert.promo_codes().create().code("EARLY").percent_off(20).max_uses(100).await?;
/// concert.promo_codes().create().code("FRIENDS").amount_off(Money::of("10.00", "USD")?).await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_promo_codes", hooks)]
#[non_exhaustive]
pub struct PromoCode {
    pub id: i64,
    pub event_id: i64,
    pub code: String,
    /// The percentage off the subtotal, from 1 to 100.
    pub percent_off: Option<i64>,
    /// The amount off the subtotal in its currency's minor units, which
    /// [`amount_off`](Self::amount_off) reads as money.
    #[column("amount_off")]
    #[serde(skip)]
    pub amount_off_amount: Option<i64>,
    #[serde(skip)]
    pub amount_off_currency: Option<Currency>,
    /// How many orders may use the code, or `None` for any number.
    pub max_uses: Option<i64>,
    /// How many orders have it now.
    #[default]
    pub uses: i64,
    /// When the code stops working, by the database's clock.
    pub expires_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub event: BelongsTo<Event>,
}

impl Hooks for PromoCode {
    async fn creating(code: &mut Draft<Self>) -> laravel::Result<()> {
        let upper = code.get(Self::code).map(|code| code.trim().to_uppercase());
        if let Some(upper) = &upper {
            code.set(Self::code, upper.clone());
        }
        let amount_off = nullable(
            code.get(Self::amount_off_amount).copied().flatten(),
            code.get(Self::amount_off_currency).copied().flatten(),
        );
        let event = code.get(Self::event_id).copied().unwrap_or_default();
        if let Some(amount_off) = amount_off
            && let Some(other) = TicketType::other_currency(event, amount_off.currency).await?
        {
            return Err(Error::InvalidPromoCode {
                code: upper.unwrap_or_default(),
                message: format!(
                    "its amount off is in {}, and the event's tickets are in {other}",
                    amount_off.currency
                ),
            }
            .into());
        }
        Ok(())
    }
}

impl PromoCodeCreate {
    /// Take `amount` off the subtotal, in the currency of the event's ticket types.
    ///
    /// ```no_run
    /// use laravel_ticketing::{Event, Money};
    ///
    /// # async fn example(concert: Event) -> laravel::Result<()> {
    /// concert.promo_codes().create().code("FRIENDS").amount_off(Money::of("10.00", "USD")?).await?;
    /// # Ok(()) }
    /// ```
    pub fn amount_off(self, amount: Money) -> Self {
        self.amount_off_amount(amount.amount)
            .amount_off_currency(amount.currency)
    }
}

impl PromoCode {
    /// The amount the code takes off, for a code that takes an amount off.
    ///
    /// ```no_run
    /// # fn example(code: laravel_ticketing::PromoCode) {
    /// if let Some(off) = code.amount_off() {
    ///     println!("{} takes {off} off", code.code);
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn amount_off(&self) -> Option<Money> {
        nullable(self.amount_off_amount, self.amount_off_currency)
    }

    /// What the code takes off `subtotal`: never more than the subtotal, and rounded down to an
    /// amount Stripe takes in the currency, such as tens of fils for KWD, so the total is one too.
    /// An amount off in another currency than the subtotal's takes nothing off.
    ///
    /// ```
    /// use laravel_ticketing::Money;
    /// # fn example(code: laravel_ticketing::PromoCode) -> laravel::Result<()> {
    /// let off = code.discount(&Money::of("98.00", "USD")?);
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn discount(&self, subtotal: &Money) -> Money {
        let percent = self
            .percent_off
            .map_or(0, |percent| subtotal.amount * percent.clamp(0, 100) / 100);
        // An amount off set before 0.2 for an event of several currencies has none: the order's...
        let amount = match (self.amount_off_amount, self.amount_off_currency) {
            (Some(amount), None) => amount,
            (Some(amount), Some(currency)) if currency == subtotal.currency => amount,
            _ => 0,
        }
        .max(0);
        let off = percent + amount;
        if off >= subtotal.amount {
            return *subtotal;
        }
        down_for_stripe(Money {
            amount: off,
            ..*subtotal
        })
    }

    /// Take one use of `code` for an order of `event_id`, or say why it can't be used.
    pub(crate) async fn claim(event_id: i64, code: &str) -> laravel::Result<Self> {
        let code = code.trim().to_uppercase();
        let found = Self::query()
            .filter(Self::event_id.eq(event_id) & Self::code.eq(&code))
            .first()
            .await?
            .ok_or_else(|| Error::PromoCodeNotFound { code: code.clone() })?;
        let claimed = db::table(Self::META.table)
            .filter(col("id").eq(found.id))
            .filter(db::raw!("(max_uses IS NULL OR uses < max_uses)"))
            .filter(col("expires_at").is_null() | col("expires_at").gt(clock::now()?))
            .increment("uses", 1)
            .await?;
        if claimed == 0 {
            // Expiry doesn't race, so it's read; a re-read count could be MySQL's stale snapshot...
            let expired = db::table(Self::META.table)
                .filter(col("id").eq(found.id) & col("expires_at").le(clock::now()?))
                .exists()
                .await?;
            let error = match found.max_uses {
                Some(max_uses) if !expired => Error::PromoCodeUsedUp { code, max_uses },
                _ => Error::PromoCodeExpired { code },
            };
            return Err(error.into());
        }
        Ok(found)
    }

    /// Take a use again for a late payment whose order gave its use back, if the limit allows,
    /// and return how many were taken.
    pub(crate) async fn reclaim(id: i64) -> laravel::Result<u64> {
        db::table(Self::META.table)
            .filter(col("id").eq(id))
            .filter(db::raw!("(max_uses IS NULL OR uses < max_uses)"))
            .increment("uses", 1)
            .await
    }

    /// Give back a use that an order took and didn't keep.
    pub(crate) async fn release(id: i64) -> laravel::Result<()> {
        db::table(Self::META.table)
            .filter(col("id").eq(id) & col("uses").gt(0))
            .decrement("uses", 1)
            .await?;
        Ok(())
    }
}
