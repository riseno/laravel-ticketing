use laravel::db::{self, col};
use laravel::model::{BelongsTo, Changes, Draft, Hooks, Model, model};
use laravel::time::Timestamp;
use laravel_currency::Rounding;

use crate::database::clock;
use crate::money::down_for_stripe;
use crate::{AmountOff, Error, Event, Money, Percent, TicketType};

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
    /// The percentage off the subtotal, from 0 to 100, such as `15`, and none for a code of an
    /// amount off only.
    #[default]
    pub percent_off: Percent,
    /// The amount off the subtotal, in the currency of the event's ticket types: `None` from
    /// `amount_off.money()` for a code of a percentage off.
    #[embed(prefix = "")]
    pub amount_off: AmountOff,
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
        let amount_off = AmountOff {
            amount_off: code.get(Self::amount_off.amount_off).copied().flatten(),
            amount_off_currency: code
                .get(Self::amount_off.amount_off_currency)
                .copied()
                .flatten(),
        };
        let event = code.get(Self::event_id).copied().unwrap_or_default();
        let percent_off = code.get(Self::percent_off).cloned().unwrap_or_default();
        check(
            event,
            &upper.unwrap_or_default(),
            &percent_off,
            amount_off.money(),
        )
        .await
    }

    async fn updating(&mut self, _changes: &Changes<Self>) -> laravel::Result<()> {
        self.code = self.code.trim().to_uppercase();
        check(
            self.event_id,
            &self.code,
            &self.percent_off,
            self.amount_off.money(),
        )
        .await
    }
}

/// Refuse a percentage off not from 0 to 100, or an amount off below nothing or in another
/// currency than `event`'s tickets.
async fn check(
    event: i64,
    code: &str,
    percent_off: &Percent,
    amount_off: Option<Money>,
) -> laravel::Result<()> {
    let invalid = |message: String| Error::InvalidPromoCode {
        code: code.to_owned(),
        message,
    };
    if percent_off.is_some() && !percent_off.within_100() {
        return Err(
            invalid("its percent off must be a number from 0 to 100, such as 15".into()).into(),
        );
    }
    let Some(amount_off) = amount_off else {
        return Ok(());
    };
    if amount_off.is_negative() {
        return Err(invalid("its amount off can't be less than nothing".into()).into());
    }
    match TicketType::other_currency(event, amount_off.currency).await? {
        Some(other) => Err(invalid(format!(
            "its amount off is in {}, and the event's tickets are in {other}, so take it off in {other} or make it a percentage off",
            amount_off.currency
        ))
        .into()),
        None => Ok(()),
    }
}

impl PromoCode {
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
        // Exactly, as a currency the application defines with many decimals can make a subtotal
        // that a percentage of would overflow 64 bits...
        let percent = (subtotal
            .exact()
            .multiply(self.percent_off.clamped())
            .divide(100))
        .round(Rounding::Down)
        .map_or(subtotal.amount, |off| off.amount);
        // An amount off set before 0.2 for an event of several currencies has none: the order's...
        let AmountOff {
            amount_off,
            amount_off_currency,
        } = self.amount_off;
        let amount = match (amount_off, amount_off_currency) {
            (Some(amount), None) => amount,
            (Some(amount), Some(currency)) if currency == subtotal.currency => amount,
            _ => 0,
        }
        .max(0);
        let off = percent.saturating_add(amount);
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
        let found = Self::named(event_id, code).await?;
        let claimed = Self::with_a_use_left(found.id)?
            .increment("uses", 1)
            .await?;
        if claimed == 0 {
            return Err(found.refusal().await?.into());
        }
        Ok(found)
    }

    /// `code` for an order of `event_id`, if a checkout could take a use of it now, without
    /// taking one, or why it can't be used.
    pub(crate) async fn usable(event_id: i64, code: &str) -> laravel::Result<Self> {
        let found = Self::named(event_id, code).await?;
        if !Self::with_a_use_left(found.id)?.exists().await? {
            return Err(found.refusal().await?.into());
        }
        Ok(found)
    }

    async fn named(event_id: i64, code: &str) -> laravel::Result<Self> {
        let code = code.trim().to_uppercase();
        Ok(Self::query()
            .filter(Self::event_id.eq(event_id) & Self::code.eq(&code))
            .first()
            .await?
            .ok_or(Error::PromoCodeNotFound { code })?)
    }

    /// The code's row while it has a use left and hasn't expired, by the database's clock.
    fn with_a_use_left(id: i64) -> laravel::Result<db::Builder> {
        Ok(db::table(Self::META.table)
            .filter(col("id").eq(id))
            .filter(db::raw!("(max_uses IS NULL OR uses < max_uses)"))
            .filter(col("expires_at").is_null() | col("expires_at").gt(clock::now()?)))
    }

    /// Why the code can't be used, now that it can't.
    async fn refusal(self) -> laravel::Result<Error> {
        // Expiry doesn't race, so it's read; a re-read count could be MySQL's stale snapshot...
        let expired = db::table(Self::META.table)
            .filter(col("id").eq(self.id) & col("expires_at").le(clock::now()?))
            .exists()
            .await?;
        Ok(match self.max_uses {
            Some(max_uses) if !expired => Error::PromoCodeUsedUp {
                code: self.code,
                max_uses,
            },
            _ => Error::PromoCodeExpired { code: self.code },
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn code(percent_off: Option<i64>, amount_off: Option<Money>) -> PromoCode {
        PromoCode {
            id: 1,
            event_id: 1,
            code: "EARLY".into(),
            percent_off: percent_off.map_or_else(Percent::default, |percent| {
                percent.to_string().parse().unwrap()
            }),
            amount_off: amount_off.into(),
            max_uses: None,
            uses: 0,
            expires_at: None,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            event: Default::default(),
            __connection: Default::default(),
        }
    }

    #[test]
    fn takes_a_share_of_any_subtotal_off_without_overflowing() {
        // Ten units of a currency with 17 decimals is nearly the largest amount money holds...
        let points = laravel_currency::Currency::define("TKTPT17", 17).unwrap();
        let subtotal = Money::of(10, points).unwrap();
        let off = |percent| code(Some(percent), None).discount(&subtotal).amount;
        assert_eq!(off(100), subtotal.amount);
        assert_eq!(off(50), subtotal.amount / 2);
        assert_eq!(off(0), 0);
        let most = Money::of_minor(i64::MAX, points).unwrap();
        assert_eq!(code(Some(1), Some(most)).discount(&subtotal), subtotal);
    }
}
