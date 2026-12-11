//! What an order costs, line by line: its tickets, seats or bundles, the promo code's discount on
//! them, their taxes, and the event's fees with theirs, worked out once at checkout and kept with
//! the order. Each tax is rounded half up, on its own line, to an amount Stripe takes, and the
//! totals are the lines' sums.

use std::collections::{HashMap, HashSet};

use laravel::numeric::Decimal;
use laravel::time::Timestamp;
use laravel_currency::{Currency, ExactMoney, Money, Rounding};

use crate::money::{round_for_stripe, shares};
use crate::{Error, Fee, LineKind, OrderLine, Percent, TaxRate, Ticket};

/// A ticket, seat or bundle line to price, with the taxes on it, or for a bundle, its ticket
/// lines with theirs.
#[derive(Debug)]
pub(crate) struct Sold {
    pub line: OrderLine,
    pub rates: Vec<TaxRate>,
    pub parts: Vec<Sold>,
}

/// An order's lines, numbered, and what they add up to.
#[derive(Debug)]
pub(crate) struct Priced {
    pub lines: Vec<OrderLine>,
    pub subtotal: Money,
    pub discount: Money,
    pub tax: Money,
    pub fees: Money,
    pub total: Money,
}

/// A line of `kind`, for `quantity` at `unit_price`, to be numbered and stored.
pub(crate) fn line(
    kind: LineKind,
    description: impl Into<String>,
    quantity: i64,
    unit_price: Money,
    amount: Money,
) -> OrderLine {
    OrderLine {
        id: 0,
        order_id: 0,
        number: 0,
        kind,
        parent: None,
        description: description.into(),
        ticket_type_id: None,
        seat_id: None,
        bundle_id: None,
        tax_rate_id: None,
        fee_id: None,
        quantity,
        unit_price,
        amount,
        base: Money {
            amount: 0,
            ..amount
        },
        percent: Percent::default(),
        inclusive: false,
        absorbed: false,
        refundable: false,
        created_at: Timestamp::UNIX_EPOCH,
        updated_at: Timestamp::UNIX_EPOCH,
        // The connection a model was read through, which `#[model]` adds; this one wasn't...
        __connection: Default::default(),
    }
}

/// Price what's `sold`, less `promo`'s discount (its code and amount), with `fees`, in
/// `currency`.
pub(crate) fn price(
    sold: Vec<Sold>,
    promo: Option<(&str, Money)>,
    fees: &[Fee],
    currency: Currency,
) -> laravel::Result<Priced> {
    let zero = Money::zero(currency)?;
    let mut lines: Vec<OrderLine> = Vec::new();
    // The lines a discount and taxes go on: a ticket's or a seat's, or a bundle's ticket lines...
    let mut taxed: Vec<(usize, Vec<TaxRate>)> = Vec::new();
    for item in sold {
        let at = push(&mut lines, item.line, None);
        if item.parts.is_empty() {
            taxed.push((at, item.rates));
        }
        for part in item.parts {
            let parent = Some(lines[at].number);
            taxed.push((push(&mut lines, part.line, parent), part.rates));
        }
    }
    let subtotal = Money::sum(
        lines
            .iter()
            .filter(|line| line.counts())
            .map(|line| line.amount),
    )
    .unwrap_or(zero);

    let weights: Vec<i64> = taxed
        .iter()
        .map(|(at, _)| lines[*at].amount.amount)
        .collect();
    let discounts = match promo {
        Some((_, discount)) if discount.is_positive() => shares(discount, &weights),
        _ => vec![zero; taxed.len()],
    };
    let mut bases = Vec::with_capacity(taxed.len());
    for ((at, rates), discount) in taxed.iter().zip(&discounts) {
        let (on, ticket_type_id) = (Some(lines[*at].number), lines[*at].ticket_type_id);
        if let Some((code, _)) = promo.filter(|_| discount.is_positive()) {
            let off = discount.negate();
            let mut line = line(LineKind::Discount, code, 1, off, off);
            line.ticket_type_id = ticket_type_id;
            push(&mut lines, line, on);
        }
        let base = lines[*at].amount.subtract(*discount)?;
        for (rate, net, tax) in taxes(base, rates)? {
            let mut line = tax_line(rate, net, tax);
            line.ticket_type_id = ticket_type_id;
            push(&mut lines, line, on);
        }
        bases.push(base);
    }

    // Fees, but none on tickets that cost nothing...
    let tickets: i64 = taxed.iter().map(|(at, _)| lines[*at].quantity).sum();
    let charged = Money::sum(&bases).unwrap_or(zero);
    let weights: Vec<i64> = bases.iter().map(|base| base.amount).collect();
    for fee in fees.iter().filter(|_| charged.is_positive()) {
        let invalid = |message: String| Error::InvalidFee {
            fee: fee.name.clone(),
            message,
        };
        let percent = Some(&fee.percent).filter(|percent| percent.is_some());
        let (quantity, unit, base) = match (fee.amount.money(), percent) {
            (Some(amount), _) if amount.currency != currency => {
                return Err(invalid(format!(
                    "it's in {}, and this order is in {currency}, so charge it in {currency} or make it a percentage",
                    amount.currency
                ))
                .into());
            }
            // Only a write past the model's checks stores one, which mustn't pay the buyer...
            (Some(amount), _) if amount.is_negative() => {
                return Err(invalid("its amount is less than nothing".into()).into());
            }
            (Some(amount), _) if fee.per_order => (1, amount, zero),
            (Some(amount), _) => (tickets, amount, zero),
            (None, Some(percent)) if !percent.within_100() => {
                return Err(invalid(format!(
                    "its percent, {percent}, isn't a number from 0 to 100"
                ))
                .into());
            }
            (None, Some(percent)) => {
                let amount = charged.exact().multiply(percent).divide(100);
                (1, round_for_stripe(amount, Rounding::HalfUp)?, charged)
            }
            (None, None) => continue,
        };
        let mut line = line(
            LineKind::Fee,
            &fee.name,
            quantity,
            unit,
            unit.times(quantity)?,
        );
        line.fee_id = Some(fee.id);
        line.base = base;
        line.percent.clone_from(&fee.percent);
        line.absorbed = fee.absorbed;
        line.refundable = fee.refundable;
        let amount = line.amount;
        let at = push(&mut lines, line, None);
        if !fee.taxed || fee.absorbed {
            continue;
        }
        // Taxed as the tickets it's charged on are: split by what they cost, each part at their
        // rates, summed by rate, then rounded once, as a tax on tickets is...
        let mut by_rate: Vec<(TaxRate, ExactMoney, ExactMoney)> = Vec::new();
        for ((_, rates), weight) in taxed.iter().zip(&weights) {
            let part = amount.exact().multiply(*weight).divide(charged.amount);
            for (rate, net, tax) in exact_taxes(part, rates)? {
                match by_rate.iter_mut().find(|(seen, ..)| seen.id == rate.id) {
                    Some((_, base, sum)) => {
                        *base = base.clone().add(net);
                        *sum = sum.clone().add(tax);
                    }
                    None => by_rate.push((rate, net, tax)),
                }
            }
        }
        let parent = Some(lines[at].number);
        for (rate, net, tax) in by_rate {
            let (net, tax) = rounded(net, tax)?;
            push(&mut lines, tax_line(rate, net, tax), parent);
        }
    }

    let sum = |kept: &dyn Fn(&OrderLine) -> bool| {
        Money::sum(
            lines
                .iter()
                .filter(|line| kept(line))
                .map(|line| line.amount),
        )
        .unwrap_or(zero)
    };
    Ok(Priced {
        subtotal,
        discount: sum(&|line| line.kind == LineKind::Discount).negate(),
        tax: sum(&|line| line.kind == LineKind::Tax),
        fees: sum(&|line| line.kind == LineKind::Fee && line.counts()),
        total: sum(&OrderLine::counts),
        lines,
    })
}

/// Number `line`, put it under `parent`, add it, and return where it is.
fn push(lines: &mut Vec<OrderLine>, mut line: OrderLine, parent: Option<i64>) -> usize {
    line.number = i64::try_from(lines.len()).unwrap_or(i64::MAX) + 1;
    line.parent = parent;
    lines.push(line);
    lines.len() - 1
}

/// The taxes on `price` by `rates`, each with what it's a percentage of: the price without the
/// taxes it includes. Every rate is a percentage of that same amount, and each tax is rounded
/// half up, once, to an amount Stripe takes.
fn taxes(price: Money, rates: &[TaxRate]) -> laravel::Result<Vec<(TaxRate, Money, Money)>> {
    let mut taxes = Vec::with_capacity(rates.len());
    for (rate, net, tax) in exact_taxes(price.exact(), rates)? {
        let (net, tax) = rounded(net, tax)?;
        taxes.push((rate, net, tax));
    }
    Ok(taxes)
}

/// [`taxes`], before rounding, for a price that's a part of what's taxed.
fn exact_taxes(
    price: ExactMoney,
    rates: &[TaxRate],
) -> laravel::Result<Vec<(TaxRate, ExactMoney, ExactMoney)>> {
    if let Some(rate) = rates.iter().find(|rate| !rate.percent.within_100()) {
        return Err(Error::InvalidTaxRate {
            tax_rate: rate.name.clone(),
            message: format!(
                "its percent, {}, isn't a number from 0 to 100",
                rate.percent
            ),
        }
        .into());
    }
    let included: Decimal = (rates.iter())
        .filter(|rate| rate.inclusive)
        .map(|rate| rate.percent.clamped())
        .sum();
    let whole = Decimal::from(100) + included;
    Ok(rates
        .iter()
        .map(|rate| {
            let net = price.clone().multiply(100).divide(whole.clone());
            let tax = price.clone().multiply(&rate.percent).divide(whole.clone());
            (rate.clone(), net, tax)
        })
        .collect())
}

/// A tax's base, rounded half up, and the tax, rounded half up to an amount Stripe takes.
fn rounded(net: ExactMoney, tax: ExactMoney) -> laravel::Result<(Money, Money)> {
    Ok((
        net.round(Rounding::HalfUp)?,
        round_for_stripe(tax, Rounding::HalfUp)?,
    ))
}

/// The line of `rate`'s `tax` on `base`.
fn tax_line(rate: TaxRate, base: Money, tax: Money) -> OrderLine {
    let mut line = line(LineKind::Tax, rate.name, 1, tax, tax);
    line.tax_rate_id = Some(rate.id);
    line.base = base;
    line.percent = rate.percent;
    line.inclusive = rate.inclusive;
    line
}

/// What a refund of a ticket gives back: its share of the total, less the fees that aren't
/// refundable and their taxes, and of that, the tax and the fees.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Share {
    pub amount: i64,
    pub tax: i64,
    pub fees: i64,
}

/// Each of `tickets`' share of the order's `lines`: every line split across the tickets it's for
/// by their prices, with a fixed fee split evenly, so the shares of every ticket add up to the
/// lines exactly. A seat's lines are its ticket's, and the others every ticket's.
pub(crate) fn split(lines: &[OrderLine], tickets: &[Ticket]) -> Vec<Share> {
    let mut split = vec![Share::default(); tickets.len()];
    let by_number: HashMap<i64, &OrderLine> =
        lines.iter().map(|line| (line.number, line)).collect();
    let priced = |line: &OrderLine| {
        matches!(
            line.kind,
            LineKind::Ticket | LineKind::Seat | LineKind::Bundle
        )
    };
    // A bundle's line is its ticket lines', which are split instead...
    let containers: HashSet<i64> = lines
        .iter()
        .filter(|line| priced(line))
        .filter_map(|line| line.parent)
        .collect();
    for line in lines {
        // What the line hangs from: the ticket, seat, bundle or fee it's on...
        let mut on = line;
        while matches!(on.kind, LineKind::Discount | LineKind::Tax)
            && let Some(up) = on.parent.and_then(|parent| by_number.get(&parent))
        {
            on = up;
        }
        let fee = (on.kind == LineKind::Fee).then_some(on);
        if fee.is_some_and(|fee| fee.absorbed || !fee.refundable) {
            continue;
        }
        let (amount, tax, fees) = match line.kind {
            _ if priced(line) && containers.contains(&line.number) => continue,
            LineKind::Tax if line.inclusive => (0, line.amount.amount, 0),
            LineKind::Tax => (line.amount.amount, line.amount.amount, 0),
            LineKind::Fee => (line.amount.amount, 0, line.amount.amount),
            _ => (line.amount.amount, 0, 0),
        };
        // A seat's lines are its ticket's; the rest every ticket's, as an order has one ticket
        // type but for a bundle's, which is refunded a bundle at a time...
        let covered: Vec<usize> = (0..tickets.len())
            .filter(|&nth| on.kind != LineKind::Seat || tickets[nth].seat_id == on.seat_id)
            .collect();
        let covered = if covered.is_empty() {
            (0..tickets.len()).collect()
        } else {
            covered
        };
        let weights: Vec<i64> = if fee.is_some_and(|fee| !fee.percent.is_some()) {
            vec![1; covered.len()]
        } else {
            covered
                .iter()
                .map(|&nth| tickets[nth].price.amount)
                .collect()
        };
        // Shared as a positive amount, as a discount's is negative...
        let parts = |value: i64| -> Vec<i64> {
            shares(
                Money {
                    amount: value.abs(),
                    ..line.amount
                },
                &weights,
            )
            .iter()
            .map(|part| part.amount * value.signum())
            .collect()
        };
        let (amounts, taxes, fees) = (parts(amount), parts(tax), parts(fees));
        for (at, &nth) in covered.iter().enumerate() {
            split[nth].amount += amounts[at];
            split[nth].tax += taxes[at];
            split[nth].fees += fees[at];
        }
    }
    split
}

/// What the order's fees that aren't refundable come to, with the taxes added to them, which a
/// refund of its tickets keeps.
pub(crate) fn kept(lines: &[OrderLine]) -> i64 {
    let by_number: HashMap<i64, &OrderLine> =
        lines.iter().map(|line| (line.number, line)).collect();
    let fee = |line: &OrderLine| line.kind == LineKind::Fee && !line.absorbed && !line.refundable;
    lines
        .iter()
        .filter(|line| line.counts())
        .filter(|line| {
            let parent = line.parent.and_then(|parent| by_number.get(&parent));
            fee(line) || (line.kind == LineKind::Tax && parent.is_some_and(|parent| fee(parent)))
        })
        .map(|line| line.amount.amount)
        .sum()
}

/// The tax and the fees in `amount` given back as money, in `currency`, in proportion to what's
/// `left` of each to give back: all that's left of them for all that's left.
pub(crate) fn proportion(left: Share, currency: Currency, amount: i64) -> Share {
    if amount == left.amount {
        return left;
    }
    let weights = [
        left.tax,
        left.fees,
        (left.amount - left.tax - left.fees).max(0),
    ];
    let parts = shares(Money { amount, currency }, &weights);
    let part = |nth: usize| parts.get(nth).map_or(0, |part| part.amount);
    Share {
        amount,
        tax: part(0),
        fees: part(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usd(cents: i64) -> Money {
        Money::of_minor(cents, "USD").unwrap()
    }

    fn rate(id: i64, name: &str, percent: &str, inclusive: bool) -> TaxRate {
        TaxRate {
            id,
            event_id: Some(1),
            ticket_type_id: None,
            name: name.into(),
            percent: percent.parse().unwrap(),
            inclusive,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            __connection: Default::default(),
        }
    }

    fn fee(id: i64, amount: Option<Money>, percent: Option<&str>) -> Fee {
        Fee {
            id,
            event_id: 1,
            name: format!("Fee {id}"),
            amount: amount.into(),
            percent: percent.map_or_else(Percent::default, |percent| percent.parse().unwrap()),
            per_order: false,
            taxed: false,
            absorbed: false,
            refundable: true,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            event: Default::default(),
            __connection: Default::default(),
        }
    }

    /// `quantity` tickets of ticket type `id` at `cents` each, taxed by `rates`.
    fn tickets(id: i64, quantity: i64, cents: i64, rates: Vec<TaxRate>) -> Sold {
        let mut line = line(
            LineKind::Ticket,
            format!("Type {id}"),
            quantity,
            usd(cents),
            usd(cents * quantity),
        );
        line.ticket_type_id = Some(id);
        Sold {
            line,
            rates,
            parts: Vec::new(),
        }
    }

    fn priced(sold: Vec<Sold>, promo: Option<Money>, fees: &[Fee]) -> Priced {
        let currency = Currency::of("USD").unwrap();
        price(sold, promo.map(|off| ("EARLY", off)), fees, currency).unwrap()
    }

    fn taxes_of(priced: &Priced) -> Vec<(String, i64, i64, bool)> {
        (priced.lines.iter())
            .filter(|line| line.kind == LineKind::Tax)
            .map(|line| {
                (
                    line.description.clone(),
                    line.base.amount,
                    line.amount.amount,
                    line.inclusive,
                )
            })
            .collect()
    }

    fn totals(priced: &Priced) -> [i64; 5] {
        [
            priced.subtotal.amount,
            priced.discount.amount,
            priced.tax.amount,
            priced.fees.amount,
            priced.total.amount,
        ]
    }

    #[test]
    fn a_rate_the_prices_include_is_in_them_and_one_added_comes_on_top() {
        let vat = priced(
            vec![tickets(1, 2, 4900, vec![rate(1, "VAT", "20", true)])],
            None,
            &[],
        );
        assert_eq!(taxes_of(&vat), [("VAT".into(), 8167, 1633, true)]);
        assert_eq!(totals(&vat), [9800, 0, 1633, 0, 9800]);
        let sales = priced(
            vec![tickets(
                1,
                2,
                4900,
                vec![rate(1, "Sales tax", "8.875", false)],
            )],
            None,
            &[],
        );
        assert_eq!(taxes_of(&sales), [("Sales tax".into(), 9800, 870, false)]);
        assert_eq!(totals(&sales), [9800, 0, 870, 0, 10670]);
    }

    #[test]
    fn several_rates_are_each_a_percentage_of_the_same_price() {
        let state_and_city = vec![
            rate(1, "State", "6.25", false),
            rate(2, "City", "2.5", false),
        ];
        let added = priced(vec![tickets(1, 1, 10_000, state_and_city)], None, &[]);
        assert_eq!(
            taxes_of(&added),
            [
                ("State".into(), 10_000, 625, false),
                ("City".into(), 10_000, 250, false)
            ]
        );
        assert_eq!(added.total, usd(10_875));
        // Both in the price: each is a percentage of the price without them...
        let both = vec![rate(1, "A", "10", true), rate(2, "B", "5", true)];
        let included = priced(vec![tickets(1, 1, 10_000, both)], None, &[]);
        assert_eq!(
            taxes_of(&included),
            [("A".into(), 8696, 870, true), ("B".into(), 8696, 435, true)]
        );
        assert_eq!(included.total, usd(10_000));
        // ...and one added to a price with another in it is a percentage of the price without it.
        let mixed = vec![rate(1, "VAT", "20", true), rate(2, "Levy", "5", false)];
        let mixed = priced(vec![tickets(1, 1, 12_000, mixed)], None, &[]);
        assert_eq!(
            taxes_of(&mixed),
            [
                ("VAT".into(), 10_000, 2000, true),
                ("Levy".into(), 10_000, 500, false)
            ]
        );
        assert_eq!(totals(&mixed), [12_000, 0, 2500, 0, 12_500]);
        // A zero-rated ticket has its line, at nothing...
        let zero = priced(
            vec![tickets(1, 1, 1000, vec![rate(1, "VAT", "0", true)])],
            None,
            &[],
        );
        assert_eq!(taxes_of(&zero), [("VAT".into(), 1000, 0, true)]);
    }

    #[test]
    fn a_promo_code_comes_off_before_tax_and_off_the_price_with_tax_in_it() {
        let added = priced(
            vec![tickets(1, 1, 10_000, vec![rate(1, "Tax", "8", false)])],
            Some(usd(2000)),
            &[],
        );
        assert_eq!(taxes_of(&added), [("Tax".into(), 8000, 640, false)]);
        assert_eq!(totals(&added), [10_000, 2000, 640, 0, 8640]);
        let included = priced(
            vec![tickets(1, 1, 12_000, vec![rate(1, "VAT", "20", true)])],
            Some(usd(2000)),
            &[],
        );
        assert_eq!(taxes_of(&included), [("VAT".into(), 8333, 1667, true)]);
        assert_eq!(totals(&included), [12_000, 2000, 1667, 0, 10_000]);
        // Two ticket types share the discount by what they cost, each taxed at its own rate...
        let two = priced(
            vec![
                tickets(1, 1, 6000, vec![rate(1, "VAT", "20", false)]),
                tickets(2, 1, 4000, vec![rate(2, "VAT", "0", false)]),
            ],
            Some(usd(1000)),
            &[],
        );
        let off: Vec<i64> = (two.lines.iter())
            .filter(|line| line.kind == LineKind::Discount)
            .map(|line| line.amount.amount)
            .collect();
        assert_eq!(off, [-600, -400]);
        assert_eq!(totals(&two), [10_000, 1000, 1080, 0, 10_080]);
    }

    #[test]
    fn fees_are_lines_of_their_own_per_ticket_per_order_or_a_percentage() {
        let mut per_order = fee(2, Some(usd(200)), None);
        per_order.per_order = true;
        let mut absorbed = fee(4, Some(usd(100)), None);
        absorbed.absorbed = true;
        let fees = [
            fee(1, Some(usd(150)), None),
            per_order,
            fee(3, None, Some("2.5")),
            absorbed,
        ];
        let order = priced(
            vec![tickets(1, 3, 4900, Vec::new())],
            Some(usd(1470)),
            &fees,
        );
        let lines: Vec<(i64, i64, i64, bool)> = (order.lines.iter())
            .filter(|line| line.kind == LineKind::Fee)
            .map(|line| {
                (
                    line.quantity,
                    line.unit_price.amount,
                    line.amount.amount,
                    line.absorbed,
                )
            })
            .collect();
        // 3 × 1.50, 2.00, 2.5% of 132.30 after the discount, and 1.00 the organiser pays...
        assert_eq!(
            lines,
            [
                (3, 150, 450, false),
                (1, 200, 200, false),
                (1, 331, 331, false),
                (3, 100, 300, true)
            ]
        );
        assert_eq!(totals(&order), [14_700, 1470, 0, 981, 14_211]);
        // ...and none on tickets that cost nothing.
        let free = priced(
            vec![tickets(1, 3, 4900, Vec::new())],
            Some(usd(14_700)),
            &fees,
        );
        assert_eq!(totals(&free), [14_700, 14_700, 0, 0, 0]);
    }

    #[test]
    fn a_taxed_fee_is_taxed_as_the_tickets_it_is_charged_on() {
        let mut booking = fee(1, Some(usd(300)), None);
        booking.taxed = true;
        let order = priced(
            vec![
                tickets(1, 2, 3000, vec![rate(1, "VAT", "20", false)]),
                tickets(2, 1, 6000, vec![rate(2, "VAT reduced", "5", false)]),
            ],
            None,
            &[booking],
        );
        let on_fee: Vec<(String, i64, i64)> = (order.lines.iter())
            .filter(|line| line.kind == LineKind::Tax && line.parent == Some(3 + 2))
            .map(|line| {
                (
                    line.description.clone(),
                    line.base.amount,
                    line.amount.amount,
                )
            })
            .collect();
        // 9.00 of fees, split 6.00 and 3.00 by what the tickets cost...
        assert_eq!(
            on_fee,
            [("VAT".into(), 450, 90), ("VAT reduced".into(), 450, 23)]
        );
        assert_eq!(totals(&order), [12_000, 0, 1200 + 300 + 113, 900, 14_513]);
    }

    #[test]
    fn a_taxed_fee_is_rounded_once_whatever_tickets_it_is_on() {
        let isk = |amount| Money::of(amount, "ISK").unwrap();
        let mut booking = fee(1, Some(isk(350)), None);
        booking.taxed = true;
        let vat = || vec![rate(1, "VAT", "11", true)];
        let adults = |rates| {
            let mut line = line(LineKind::Ticket, "Adult", 2, isk(6000), isk(12_000));
            line.ticket_type_id = Some(1);
            Sold {
                line,
                rates,
                parts: Vec::new(),
            }
        };
        let night = |id, rates| {
            let mut line = line(LineKind::Ticket, "Night", 1, isk(6000), isk(6000));
            line.ticket_type_id = Some(id);
            Sold {
                line,
                rates,
                parts: Vec::new(),
            }
        };
        let mut pass = line(LineKind::Bundle, "Pass", 1, isk(12_000), isk(12_000));
        pass.bundle_id = Some(7);
        let pass = Sold {
            line: pass,
            rates: Vec::new(),
            parts: vec![night(1, vat()), night(2, vat())],
        };
        let on_fee = |sold| {
            let currency = Currency::of("ISK").unwrap();
            let order = price(vec![sold], None, std::slice::from_ref(&booking), currency).unwrap();
            let fee = order.lines.iter().find(|line| line.kind == LineKind::Fee);
            let number = fee.map(|fee| fee.number);
            (order.lines.iter())
                .filter(|line| line.kind == LineKind::Tax && line.parent == number)
                .map(|line| (line.base.amount, line.amount.amount))
                .collect::<Vec<_>>()
        };
        // 700 ISK of fees with 11% in them is 69.37 of VAT, on two tickets of one ticket type or
        // a bundle's two, not 34.68 twice rounded up...
        assert_eq!(on_fee(adults(vat())), [(631, 69)]);
        assert_eq!(on_fee(pass), [(631, 69)]);
    }

    #[test]
    fn a_bundle_is_a_line_with_its_ticket_types_under_it_each_taxed_at_its_rates() {
        let mut bundle = line(LineKind::Bundle, "Weekend", 2, usd(12_900), usd(25_800));
        bundle.bundle_id = Some(7);
        let order = priced(
            vec![Sold {
                line: bundle,
                rates: Vec::new(),
                parts: vec![
                    tickets(1, 2, 9900, vec![rate(1, "VAT", "20", true)]),
                    tickets(2, 2, 3000, vec![rate(2, "VAT", "0", true)]),
                ],
            }],
            Some(usd(2580)),
            &[],
        );
        let counted: Vec<(LineKind, Option<i64>, i64)> = (order.lines.iter())
            .map(|line| (line.kind, line.parent, line.amount.amount))
            .collect();
        assert_eq!(
            counted,
            [
                (LineKind::Bundle, None, 25_800),
                (LineKind::Ticket, Some(1), 19_800),
                (LineKind::Ticket, Some(1), 6000),
                (LineKind::Discount, Some(2), -1980),
                (LineKind::Tax, Some(2), 2970),
                (LineKind::Discount, Some(3), -600),
                (LineKind::Tax, Some(3), 0),
            ]
        );
        assert_eq!(totals(&order), [25_800, 2580, 2970, 0, 23_220]);
    }

    fn ticket(number: i64, ticket_type_id: i64, seat_id: Option<i64>, cents: i64) -> Ticket {
        Ticket {
            id: number,
            order_id: 1,
            event_id: 1,
            ticket_type_id,
            user_id: None,
            number,
            seat_id,
            seat_label: None,
            price: usd(cents),
            bundle_number: None,
            code: String::new(),
            status: crate::TicketStatus::Valid,
            checked_in_at: None,
            checked_in_gate: None,
            refund_id: None,
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            order: Default::default(),
            event: Default::default(),
            ticket_type: Default::default(),
            __connection: Default::default(),
        }
    }

    #[test]
    fn each_ticket_gets_its_share_of_every_line_and_the_shares_add_up_to_them() {
        let mut seat = line(LineKind::Seat, "Front", 1, usd(7900), usd(7900));
        (seat.ticket_type_id, seat.seat_id) = (Some(2), Some(12));
        let seat = Sold {
            line: seat,
            rates: vec![rate(1, "Tax", "8", false)],
            parts: Vec::new(),
        };
        let mut per_order = fee(2, Some(usd(200)), None);
        (per_order.per_order, per_order.refundable, per_order.taxed) = (true, false, true);
        let mut card = fee(3, None, Some("2.5"));
        card.taxed = true;
        let order = priced(
            vec![tickets(1, 3, 4900, vec![rate(1, "Tax", "8", false)]), seat],
            Some(usd(100)),
            &[fee(1, Some(usd(150)), None), per_order, card],
        );
        let sold = [
            ticket(1, 1, None, 4900),
            ticket(2, 1, None, 4900),
            ticket(3, 1, None, 4900),
            ticket(4, 2, Some(12), 7900),
        ];
        let split = split(&order.lines, &sold);
        let sum = |part: fn(&Share) -> i64| split.iter().map(part).sum::<i64>();
        // Every line is shared out, but the fee per order that isn't refundable and its tax...
        let kept = kept(&order.lines);
        assert_eq!(kept, 200 + 16);
        assert_eq!(sum(|share| share.amount) + kept, order.total.amount);
        assert_eq!(sum(|share| share.tax) + 16, order.tax.amount);
        assert_eq!(sum(|share| share.fees) + 200, order.fees.amount);
        // ...each standing ticket the same but for odd cents, and the seat its own.
        let amounts: Vec<i64> = split.iter().map(|share| share.amount).collect();
        let (low, high) = (amounts[..3].iter().min(), amounts[..3].iter().max());
        assert!(
            high.zip(low).is_some_and(|(high, low)| high - low <= 3),
            "{amounts:?}"
        );
        assert!(amounts[3] > amounts[0] + 2900, "{amounts:?}");
        assert_eq!(
            split[3].fees,
            150 + 197,
            "1.50, and 7,900 of 22,600 of 5.63"
        );
    }

    #[test]
    fn a_seats_refund_is_its_own_seats_lines() {
        let seats: Vec<Sold> = [(1, 2500), (2, 4900), (3, 2500)]
            .into_iter()
            .map(|(id, cents)| {
                let mut seat = line(LineKind::Seat, "Seat", 1, usd(cents), usd(cents));
                (seat.ticket_type_id, seat.seat_id) = (Some(1), Some(id));
                Sold {
                    line: seat,
                    rates: Vec::new(),
                    parts: Vec::new(),
                }
            })
            .collect();
        let order = priced(seats, None, &[]);
        let sold = [
            ticket(1, 1, Some(1), 2500),
            ticket(2, 1, Some(2), 4900),
            ticket(3, 1, Some(3), 2500),
        ];
        // Split by price across every ticket instead, they'd give back 25.00, 49.01 and 24.99...
        let amounts: Vec<i64> = (split(&order.lines, &sold).iter())
            .map(|share| share.amount)
            .collect();
        assert_eq!(amounts, [2500, 4900, 2500]);
    }

    #[test]
    fn money_given_back_carries_the_tax_and_fees_left_in_proportion() {
        let order = priced(
            vec![tickets(1, 2, 5000, vec![rate(1, "VAT", "20", false)])],
            None,
            &[fee(1, Some(usd(500)), None)],
        );
        assert_eq!(totals(&order), [10_000, 0, 2000, 1000, 13_000]);
        let left = |amount, tax, fees| Share { amount, tax, fees };
        let proportion = |of, amount| proportion(of, order.total.currency, amount);
        assert_eq!(
            proportion(left(13_000, 2000, 1000), 13_000),
            left(13_000, 2000, 1000)
        );
        assert_eq!(
            proportion(left(13_000, 2000, 1000), 1300),
            left(1300, 200, 100)
        );
        // ...of what's left of each, so all that's left is the fee a refund of the tickets kept.
        assert_eq!(proportion(left(1000, 0, 1000), 1000), left(1000, 0, 1000));
        assert_eq!(proportion(left(1000, 0, 1000), 400), left(400, 0, 400));
    }
}
