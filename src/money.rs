//! The amounts the package works out itself, discounts and shares, as amounts Stripe takes.
//! `Money` is laravel-currency's.

use laravel_currency::{Currency, Error, ExactMoney, Money, Rounding};

/// An amount kept in two nullable columns, as money, as `#[embed]` takes no `Option<Money>` yet.
pub(crate) fn nullable(amount: Option<i64>, currency: Option<Currency>) -> Option<Money> {
    Some(Money {
        amount: amount?,
        currency: currency?,
    })
}

/// `amount` rounded down to one Stripe takes, such as whole krónur for ISK or tens of fils for
/// KWD, or as it is in a currency Stripe doesn't have, such as one the application defined.
pub(crate) fn down_for_stripe(amount: Money) -> Money {
    amount.for_stripe(Rounding::Down).unwrap_or(amount)
}

/// `exact` rounded once, by `rounding`, to an amount Stripe takes, such as tens of fils for KWD,
/// or to the minor unit in a currency Stripe doesn't have, such as one the application defined.
pub(crate) fn round_for_stripe(exact: ExactMoney, rounding: Rounding) -> Result<Money, Error> {
    let unit = (Money::of_minor(1, exact.currency())?.for_stripe(Rounding::Up))
        .map_or(1, |unit| unit.amount);
    exact.divide(unit).round(rounding)?.times(unit)
}

/// `total` shared by `weights`, each share an amount Stripe takes, adding up to the total exactly;
/// the last also takes what's left of a total Stripe doesn't take as it is. Without a weight above
/// zero, the shares are equal.
pub(crate) fn shares(total: Money, weights: &[i64]) -> Vec<Money> {
    let mut weights: Vec<u64> = (weights.iter())
        .map(|&weight| weight.max(0).cast_unsigned())
        .collect();
    if weights.iter().all(|&weight| weight == 0) {
        weights.fill(1);
    }
    let chargeable = down_for_stripe(total);
    let mut shares = (chargeable.allocate_for_stripe(&weights))
        .or_else(|_| total.allocate(&weights))
        .unwrap_or_default();
    if let Some(last) = shares.last_mut() {
        last.amount += total.amount - chargeable.amount;
    }
    shares
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amounts(total: Money, weights: &[i64]) -> Vec<i64> {
        shares(total, weights)
            .iter()
            .map(|share| share.amount)
            .collect()
    }

    #[test]
    fn shares_add_up_to_the_total() {
        let usd = |cents| Money::of_minor(cents, "USD").unwrap();
        assert_eq!(amounts(usd(10_000), &[1, 1, 1]), [3334, 3333, 3333]);
        assert_eq!(amounts(usd(9_999), &[1; 7]).iter().sum::<i64>(), 9_999);
        assert_eq!(amounts(usd(1), &[1, 1]), [1, 0]);
        assert_eq!(amounts(usd(0), &[1, 1]), [0, 0]);
        assert_eq!(amounts(usd(5), &[0, 0]), [3, 2]);
        // Seats at $79 and $49, 20% off: each gives back its own price, less the discount...
        assert_eq!(amounts(usd(10_240), &[7900, 4900]), [6320, 3920]);
        assert_eq!(
            amounts(usd(9_999), &[7900, 4900, 4900]).iter().sum::<i64>(),
            9_999
        );
    }

    #[test]
    fn shares_are_amounts_stripe_takes_in_the_currency() {
        // 100 ISK for three tickets is whole krónur each, and 10 KWD in tens of fils...
        let isk = Money::of(100, "ISK").unwrap();
        assert_eq!(amounts(isk, &[1, 1, 1]), [34, 33, 33]);
        let kwd = Money::of("10.000", "KWD").unwrap();
        assert_eq!(amounts(kwd, &[1, 1, 1]), [3340, 3330, 3330]);
        // ...and a total Stripe doesn't take as it is leaves its odd fils to the last...
        let odd = Money::of("10.005", "KWD").unwrap();
        assert_eq!(amounts(odd, &[1, 1, 1]), [3340, 3330, 3335]);
        // ...while a currency the application defined is shared in its own units.
        let points = laravel_currency::Currency::define("TKTPTS", 0).unwrap();
        assert_eq!(
            amounts(Money::of(10, points).unwrap(), &[1, 1, 1]),
            [4, 3, 3]
        );
    }

    #[test]
    fn rounds_once_to_amounts_stripe_takes() {
        let round = |amount: &str, currency| {
            round_for_stripe(ExactMoney::of(amount, currency).unwrap(), Rounding::HalfUp)
                .unwrap()
                .to_string()
        };
        assert_eq!(round("1.2345", "KWD"), "1.230 KWD");
        assert_eq!(round("1.235", "KWD"), "1.240 KWD");
        assert_eq!(round("8.165", "USD"), "8.17 USD");
        assert_eq!(round("100.495", "MGA"), "100.00 MGA");
        assert_eq!(round("7.5", "ISK"), "8 ISK");
    }

    #[test]
    fn discounts_round_down_to_amounts_stripe_takes() {
        let money = |amount, currency| Money::of(amount, currency).unwrap();
        assert_eq!(
            down_for_stripe(money("5.125", "KWD")),
            money("5.120", "KWD")
        );
        assert_eq!(
            down_for_stripe(money("100.50", "MGA")),
            money("100.00", "MGA")
        );
        assert_eq!(
            down_for_stripe(money("49.99", "USD")),
            money("49.99", "USD")
        );
    }
}
