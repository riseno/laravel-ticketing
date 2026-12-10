use std::fmt;

use laravel::db;
use serde::{Deserialize, Serialize};

/// An amount in a currency's smallest unit, such as cents, stored in two columns: a model field
/// `price: Money` is `price_amount` and `price_currency`.
///
/// ```
/// use laravel_ticketing::Money;
///
/// let price = Money::usd(4900);
///
/// assert_eq!(price.amount, 4900);
/// assert_eq!(price.to_string(), "49.00 USD");
/// assert_eq!(price.times(2), Money::usd(9800));
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, db::Embed)]
pub struct Money {
    /// The amount in the currency's smallest unit, as Stripe counts it: cents for `usd`.
    pub amount: i64,
    /// The ISO 4217 code in lowercase, as Stripe writes it, such as `usd`.
    pub currency: String,
}

impl Money {
    /// An amount in `currency`, which is lowercased.
    ///
    /// ```
    /// use laravel_ticketing::Money;
    ///
    /// assert_eq!(Money::new(1500, "GBP").currency, "gbp");
    /// ```
    #[must_use]
    pub fn new(amount: i64, currency: impl AsRef<str>) -> Self {
        Self {
            amount,
            currency: currency.as_ref().to_ascii_lowercase(),
        }
    }

    /// US cents: `Money::usd(4900)` is $49.00.
    ///
    /// ```
    /// use laravel_ticketing::Money;
    ///
    /// assert_eq!(Money::usd(4900), Money::new(4900, "usd"));
    /// ```
    #[must_use]
    pub fn usd(cents: i64) -> Self {
        Self::new(cents, "usd")
    }

    /// Euro cents: `Money::eur(2500)` is €25.00.
    ///
    /// ```
    /// use laravel_ticketing::Money;
    ///
    /// assert_eq!(Money::eur(2500).currency, "eur");
    /// ```
    #[must_use]
    pub fn eur(cents: i64) -> Self {
        Self::new(cents, "eur")
    }

    /// The same currency with `amount`.
    ///
    /// ```
    /// use laravel_ticketing::Money;
    ///
    /// assert_eq!(Money::usd(4900).with_amount(0), Money::usd(0));
    /// ```
    #[must_use]
    pub fn with_amount(&self, amount: i64) -> Self {
        Self {
            amount,
            currency: self.currency.clone(),
        }
    }

    /// The amount `quantity` times over.
    ///
    /// ```
    /// use laravel_ticketing::Money;
    ///
    /// assert_eq!(Money::usd(4900).times(3), Money::usd(14700));
    /// ```
    #[must_use]
    pub fn times(&self, quantity: i64) -> Self {
        self.with_amount(self.amount * quantity)
    }
}

/// Two decimal places and the code in capitals, as in `49.00 USD`.
impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.amount < 0 { "-" } else { "" };
        let cents = self.amount.unsigned_abs();
        write!(
            f,
            "{sign}{}.{:02} {}",
            cents / 100,
            cents % 100,
            self.currency.to_ascii_uppercase()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_negative_and_small_amounts() {
        assert_eq!(Money::usd(5).to_string(), "0.05 USD");
        assert_eq!(Money::usd(-1250).to_string(), "-12.50 USD");
    }
}
