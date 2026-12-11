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
/// float, and text that isn't a number fails when the model is saved.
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
pub struct Percent(Option<Decimal>);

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

    /// Whether it's a percentage from 0 to 100, as a rate, a fee or a code must be.
    pub(crate) fn within_100(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|percent| Decimal::from(0) <= *percent && *percent <= Decimal::from(100))
    }

    /// The percentage, from 0 to 100, of one that may be past them, or 0 for none.
    pub(crate) fn clamped(&self) -> Decimal {
        self.0
            .clone()
            .unwrap_or_default()
            .clamp(Decimal::from(0), Decimal::from(100))
    }

    fn of(percent: impl Into<Decimal>) -> Self {
        Self(Some(percent.into().normalized()))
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
        match &self.0 {
            Some(percent) => percent.fmt(formatter),
            None => Ok(()),
        }
    }
}

impl Serialize for Percent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Some(percent) => serializer.collect_str(percent),
            None => serializer.serialize_none(),
        }
    }
}

impl IntoNumeric for &Percent {
    fn into_numeric(self) -> Numeric {
        self.0.clone().unwrap_or_default().into_numeric()
    }
}

// A percentage column is its decimal text, or `NULL` for none.

impl From<Percent> for Value<'_> {
    fn from(percent: Percent) -> Self {
        (&percent).into()
    }
}

impl From<&Percent> for Value<'_> {
    fn from(percent: &Percent) -> Self {
        Value::Text(
            percent
                .0
                .as_ref()
                .map(|percent| Cow::Owned(percent.to_string())),
        )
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
        Ok(match Option::<String>::decode(row, index)? {
            Some(text) => text.parse()?,
            None => Self::default(),
        })
    }
}

/// Lets a percentage's setter take decimal text or an integer, read before the model is saved.
macro_rules! fill {
    ($($kind:ty => $percent:expr),+ $(,)?) => { $(
        impl FillValue<Percent> for $kind {
            fn fill(self) -> impl Future<Output = laravel::Result<Percent>> + Send + 'static {
                let percent: fn($kind) -> Result<Percent, Error> = $percent;
                let percent = percent(self);
                async move { Ok(percent?) }
            }
        }
    )+ };
}

fill!(
    &str => |text| text.parse(),
    String => |text| text.parse(),
    &String => |text| text.parse(),
    Decimal => |percent| Ok(Percent::of(percent)),
    &Decimal => |percent| Ok(Percent::of(percent.clone())),
);

macro_rules! integers {
    ($($kind:ty),+) => {
        fill!($($kind => |percent| Ok(Percent::of(percent))),+);
    };
}

integers!(
    i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
);

#[cfg(test)]
mod tests {
    use super::*;

    async fn filled(value: impl FillValue<Percent>) -> laravel::Result<String> {
        Ok(value.fill().await?.to_string())
    }

    #[tokio::test]
    async fn takes_text_and_integers_as_money_does() {
        assert_eq!(filled("8.875").await.unwrap(), "8.875");
        assert_eq!(filled("20.0").await.unwrap(), "20");
        assert_eq!(filled(20).await.unwrap(), "20");
        assert_eq!(filled(100_u8).await.unwrap(), "100");
        let error = filled("12,5").await.unwrap_err();
        assert!(matches!(
            Error::from_laravel(&error),
            Some(Error::InvalidNumber { text }) if text == "12,5"
        ));
        assert!(!"250".parse::<Percent>().unwrap().within_100());
        assert!("0".parse::<Percent>().unwrap().within_100());
        assert!(!Percent::default().within_100());
        assert_eq!(serde_json::to_string(&Percent::default()).unwrap(), "null");
        assert_eq!(serde_json::to_string(&Percent::of(20)).unwrap(), r#""20""#);
    }
}
