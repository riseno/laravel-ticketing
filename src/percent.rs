//! Percentages, as tax rates, percentage fees and promo codes take them.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use laravel::db::{Decode, Nullable, Row, Value};
use laravel::model::FillValue;
use laravel::numeric::Decimal;
use laravel_currency::{Error, IntoNumeric, Numeric};
use serde::{Serialize, Serializer};

/// A percentage, exactly, or none: a tax rate's `20` or `8.875`, a percentage fee's `2.5`, a
/// promo code's `15` off, and none for a fixed fee, a code of an amount off, or a line without a
/// rate. Its setters take what laravel-currency's money takes, decimal text or an integer, never a
/// float. Text that isn't a number is refused by the model, as a percent past 100 is.
///
/// It's stored as its decimal text, or `NULL`, and its JSON is that text, such as `"8.875"`, or
/// `null`; it shows as the number, or nothing.
///
/// ```no_run
/// use laravel_ticketing::{Event, Percent};
///
/// # async fn example(concert: Event) -> laravel::Result<()> {
/// let vat = concert.tax_rates().create().name("VAT").percent(20).await?;
/// let sales = concert.tax_rates().create().name("Sales tax").percent("8.875").inclusive(false).await?;
/// let code = concert.promo_codes().create().code("EARLY").percent_off(15).await?;
/// assert_eq!(format!("{}%", vat.percent), "20%");
/// assert_eq!(sales.percent, "8.875".parse::<Percent>()?);
/// assert!(code.percent_off.is_some());
/// # Ok(()) }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Percent(Option<String>);

impl Percent {
    /// Whether it's a percentage, not none.
    ///
    /// ```
    /// use laravel_ticketing::Percent;
    ///
    /// assert!("2.5".parse::<Percent>()?.is_some());
    /// assert!(!Percent::default().is_some());
    /// # Ok::<_, laravel_currency::Error>(())
    /// ```
    #[must_use]
    pub const fn is_some(&self) -> bool {
        self.0.is_some()
    }

    /// The number, when it's one.
    fn number(&self) -> Option<Decimal> {
        self.0.as_deref()?.parse().ok()
    }

    /// Whether it's a number from 0 to 100, as a rate, a fee or a code must be.
    pub(crate) fn within_100(&self) -> bool {
        self.number()
            .is_some_and(|percent| Decimal::from(0) <= percent && percent <= Decimal::from(100))
    }

    /// The number, from 0 to 100, of one that may be past them, or 0 for none.
    pub(crate) fn clamped(&self) -> Decimal {
        (self.number().unwrap_or_default()).clamp(Decimal::from(0), Decimal::from(100))
    }

    fn of(percent: impl Into<Decimal>) -> Self {
        Self(Some(percent.into().normalized().to_string()))
    }

    /// `text` as its number, or as it is when it isn't one, for the model to refuse.
    fn read(text: &str) -> Self {
        text.parse()
            .unwrap_or_else(|_| Self(Some(text.trim().to_owned())))
    }
}

impl FromStr for Percent {
    type Err = Error;

    /// Decimal text, such as `"8.875"`.
    ///
    /// ```
    /// let rate: laravel_ticketing::Percent = "8.875".parse()?;
    /// assert_eq!(rate.to_string(), "8.875");
    /// # Ok::<_, laravel_currency::Error>(())
    /// ```
    fn from_str(text: &str) -> Result<Self, Error> {
        text.trim()
            .parse::<Decimal>()
            .map(Self::of)
            .map_err(|_| Error::InvalidNumber {
                text: text.to_owned(),
            })
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0.as_deref().unwrap_or_default())
    }
}

impl Serialize for Percent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl IntoNumeric for &Percent {
    fn into_numeric(self) -> Numeric {
        self.0.as_deref().unwrap_or("0").into_numeric()
    }
}

// A percentage column is its decimal text, or `NULL` for none.

impl From<Percent> for Value<'_> {
    fn from(percent: Percent) -> Self {
        Value::Text(percent.0.map(Cow::Owned))
    }
}

impl From<&Percent> for Value<'_> {
    fn from(percent: &Percent) -> Self {
        percent.clone().into()
    }
}

impl Nullable for Percent {
    fn null() -> Value<'static> {
        Value::Text(None)
    }
}

impl Decode for Percent {
    const NULLABLE: bool = true;

    fn decode(row: &Row, index: usize) -> laravel::Result<Self> {
        Ok(Self(Option::<String>::decode(row, index)?))
    }
}

/// Lets a percentage's setter take decimal text or an integer.
macro_rules! fill {
    ($($kind:ty => $percent:expr),+ $(,)?) => { $(
        impl FillValue<Percent> for $kind {
            fn fill(self) -> impl Future<Output = laravel::Result<Percent>> + Send + 'static {
                let percent: fn($kind) -> Percent = $percent;
                std::future::ready(Ok(percent(self)))
            }
        }
    )+ };
}

fill!(
    &str => Percent::read,
    String => |text| Percent::read(&text),
    &String => |text| Percent::read(text),
    Decimal => Percent::of,
    &Decimal => |percent| Percent::of(percent.clone()),
);

macro_rules! integers {
    ($($kind:ty),+) => {
        fill!($($kind => Percent::of),+);
    };
}

integers!(
    i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
);

#[cfg(test)]
mod tests {
    use super::*;

    async fn filled(value: impl FillValue<Percent>) -> Percent {
        value.fill().await.unwrap()
    }

    #[tokio::test]
    async fn takes_text_and_integers_as_money_does() {
        assert_eq!(filled("8.875").await.to_string(), "8.875");
        assert_eq!(filled(" 20.0").await.to_string(), "20");
        assert_eq!(filled(20).await.to_string(), "20");
        assert_eq!(filled(100_u8).await, "100".parse().unwrap());
        // Text that isn't a number is kept for the model to refuse, as one past 100 is...
        let comma = filled("12,5").await;
        assert!(comma.is_some() && !comma.within_100());
        assert!(!filled("250").await.within_100());
        assert!(filled("0").await.within_100());
        assert!(!Percent::default().within_100());
        assert_eq!(serde_json::to_string(&Percent::default()).unwrap(), "null");
        assert_eq!(serde_json::to_string(&Percent::of(20)).unwrap(), r#""20""#);
    }
}
