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
/// assert_eq!(Money::new(5000, "jpy").to_string(), "5000 JPY"); // yen have no smaller unit
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, db::Embed)]
pub struct Money {
    /// The amount in the currency's smallest unit, as Stripe counts it: cents for `usd`, yen for
    /// `jpy`, fils for `kwd`.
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

/// The amount in its currency's units and the code in capitals, as in `49.00 USD`, `5000 JPY` or
/// `5.125 KWD`: with as many decimals as Stripe counts the currency's smallest unit in.
impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.amount < 0 { "-" } else { "" };
        let amount = self.amount.unsigned_abs();
        let code = self.currency.to_ascii_uppercase();
        match decimals(&self.currency) {
            0 => write!(f, "{sign}{amount} {code}"),
            places => {
                let unit = 10_u64.pow(places);
                let (whole, part) = (amount / unit, amount % unit);
                write!(
                    f,
                    "{sign}{whole}.{part:0width$} {code}",
                    width = places as usize
                )
            }
        }
    }
}

/// How many decimals the currency's smallest unit has, as Stripe counts it: its zero-decimal and
/// three-decimal currencies, and two for the rest. ISK and UGX are zero-decimal by ISO 4217, but
/// Stripe takes them in hundredths, so they have two here.
fn decimals(currency: &str) -> u32 {
    match currency {
        "bif" | "clp" | "djf" | "gnf" | "jpy" | "kmf" | "krw" | "mga" | "pyg" | "rwf" | "vnd"
        | "vuv" | "xaf" | "xof" | "xpf" => 0,
        "bhd" | "jod" | "kwd" | "omr" | "tnd" => 3,
        _ => 2,
    }
}

/// The smallest amount Stripe charges or refunds in the currency, in its smallest unit: 100 for
/// ISK and UGX, which it takes in hundredths that must be `00`, 10 for its three-decimal
/// currencies, whose last digit must be `0`, and 1 for the rest. Every amount is a multiple of it.
pub(crate) fn step(currency: &str) -> i64 {
    match currency {
        "isk" | "ugx" => 100,
        "bhd" | "jod" | "kwd" | "omr" | "tnd" => 10,
        _ => 1,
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

    #[test]
    fn displays_zero_and_three_decimal_currencies_in_their_units() {
        assert_eq!(Money::new(5000, "jpy").to_string(), "5000 JPY");
        assert_eq!(Money::new(-7, "jpy").to_string(), "-7 JPY");
        assert_eq!(Money::new(5125, "kwd").to_string(), "5.125 KWD");
        assert_eq!(Money::new(-5, "kwd").to_string(), "-0.005 KWD");
        assert_eq!(Money::new(500, "isk").to_string(), "5.00 ISK");
    }
}
