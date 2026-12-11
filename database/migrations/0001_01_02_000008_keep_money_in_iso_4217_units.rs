use laravel::db::{self, AssertSqlSafe, Transaction, col, values};
use laravel_currency::{Currency, Money};
use serde_json::Value;

/// Each table's money, as its amount and currency columns.
const MONEY: &[(&str, &[(&str, &str)])] = &[
    ("ticketing_ticket_types", &[("price_amount", "price_currency")]),
    ("ticketing_price_tiers", &[("price_amount", "price_currency")]),
    ("ticketing_bundles", &[("price_amount", "price_currency")]),
    (
        "ticketing_holds",
        &[
            ("unit_price_amount", "unit_price_currency"),
            ("subtotal_amount", "subtotal_currency"),
        ],
    ),
    (
        "ticketing_orders",
        &[
            ("subtotal_amount", "subtotal_currency"),
            ("discount_amount", "discount_currency"),
            ("total_amount", "total_currency"),
            ("refunded_amount", "refunded_currency"),
        ],
    ),
    ("ticketing_refunds", &[("amount_amount", "amount_currency")]),
    ("ticketing_tickets", &[("price_amount", "price_currency")]),
];

/// The currencies whose Stripe amounts aren't in ISO 4217's minor units, and what turns one into
/// the other: times the first, over the second, to the nearest unit. ISK and UGX are whole units
/// that Stripe takes in hundredths, as it does UYI; MGA is zero-decimal at Stripe, CLF and UYW
/// have four decimals and IQD and LYD three, where Stripe has two.
const RESCALED: &[(&str, i64, i64)] = &[
    ("ISK", 1, 100),
    ("UGX", 1, 100),
    ("UYI", 1, 100),
    ("MGA", 100, 1),
    ("CLF", 100, 1),
    ("UYW", 100, 1),
    ("IQD", 10, 1),
    ("LYD", 10, 1),
];

/// laravel-ticketing 0.1 kept money in Stripe's units, with Stripe's lowercase codes; 0.2 keeps
/// laravel-currency's `Money`, in ISO 4217's minor units, with codes in capitals. So every code
/// goes to capitals, and the amounts of the eight currencies whose units differ are rescaled:
/// the money columns, the seats' own prices and the promo codes' amounts off in their ticket
/// types' currency, and the events and webhooks still to be handled. The rest is history the
/// package doesn't read again.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.scope(async |_| {
        for (table, money) in MONEY {
            for (_, currency) in *money {
                let codes: Vec<String> = db::table(*table).distinct().pluck(*currency).await?;
                if let Some(code) = codes.iter().find(|code| Currency::of(code).is_err()) {
                    return Err(laravel::Error::msg(format!(
                        "{table}.{currency} has money in `{code}`, which laravel-currency doesn't know: define it first, with Currency::define(\"{}\", 2) in your application's configure(), then migrate again",
                        code.to_ascii_uppercase()
                    )));
                }
            }
        }
        let parted = parted().await?;
        for (table, money) in MONEY {
            let columns: Vec<String> = (money.iter())
                .map(|(amount, currency)| {
                    format!(
                        "{amount} = {}, {currency} = UPPER({currency})",
                        rescaled(amount, currency)
                    )
                })
                .collect();
            statement(format!("UPDATE {table} SET {}", columns.join(", "))).await?;
        }
        for (order, refunds) in &parted {
            order.add_up(refunds).await?;
        }

        let rescaled_codes = (RESCALED.iter())
            .map(|(code, ..)| format!("'{code}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let currency = "(SELECT price_currency FROM ticketing_ticket_types t WHERE t.id = ticketing_event_seats.ticket_type_id)";
        statement(format!(
            "UPDATE ticketing_event_seats SET price = {}, held_price = {} WHERE ticket_type_id IN (SELECT id FROM ticketing_ticket_types WHERE UPPER(price_currency) IN ({rescaled_codes}))",
            rescaled("price", currency),
            rescaled("held_price", currency),
        ))
        .await?;
        // A promo code's amount off is in its event's currency, when its ticket types have one...
        let currency = "(SELECT MIN(UPPER(price_currency)) FROM ticketing_ticket_types t WHERE t.event_id = ticketing_promo_codes.event_id)";
        statement(format!(
            "UPDATE ticketing_promo_codes SET amount_off = {} WHERE amount_off IS NOT NULL AND event_id IN (SELECT event_id FROM ticketing_ticket_types GROUP BY event_id HAVING COUNT(DISTINCT UPPER(price_currency)) = 1 AND MIN(UPPER(price_currency)) IN ({rescaled_codes}))",
            rescaled("amount_off", currency),
        ))
        .await?;

        let events: Vec<(i64, String)> = db::table("ticketing_outbox")
            .select(["id", "payload"])
            .filter(col("published_at").is_null())
            .get()
            .await?;
        for (id, payload) in events {
            if let Some(payload) = converted(&payload)? {
                db::table("ticketing_outbox")
                    .filter(col("id").eq(id))
                    .update(values! { payload: payload })
                    .await?;
            }
        }
        let webhooks: Vec<(String, String, String)> = db::table("ticketing_webhook_events")
            .select(["gateway", "id", "payload"])
            .filter(col("processed_at").is_null())
            .get()
            .await?;
        for (gateway, id, payload) in webhooks {
            if let Some(payload) = converted(&payload)? {
                db::table("ticketing_webhook_events")
                    .filter(col("gateway").eq(gateway) & col("id").eq(id))
                    .update(values! { payload: payload })
                    .await?;
            }
        }
        Ok(())
    })
    .await
}

/// An order in a currency 0.1 kept in hundredths of its unit, as ISK, which 0.1.0 discounted or
/// refunded to a fraction of the unit: its amounts before they're rescaled.
#[derive(db::FromRow)]
struct Parted {
    id: i64,
    subtotal_amount: i64,
    discount_amount: i64,
    total_amount: i64,
    refunded_amount: i64,
    total_currency: String,
}

/// The orders whose amounts rounded each on its own wouldn't add up any more, a discount and a
/// total that aren't whole units, or refunds that aren't, each with its refunds that count, by
/// id.
async fn parted() -> laravel::Result<Vec<(Parted, Vec<(i64, i64)>)>> {
    let codes = (RESCALED.iter())
        .filter(|(_, times, over)| *times == 1 && *over > 1)
        .map(|(code, ..)| format!("'{code}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let orders: Vec<Parted> = db::table("ticketing_orders")
        .select(["id", "subtotal_amount", "discount_amount", "total_amount", "refunded_amount", "total_currency"])
        .filter(db::raw!(AssertSqlSafe(format!("UPPER(total_currency) IN ({codes})"))))
        .filter(db::raw!("(discount_amount % 100 <> 0 OR total_amount % 100 <> 0 OR refunded_amount % 100 <> 0)"))
        .order_by("id")
        .get()
        .await?;
    let mut refunds_of = Vec::with_capacity(orders.len());
    for chunk in orders.chunks(500) {
        let ids: Vec<i64> = chunk.iter().map(|order| order.id).collect();
        let refunds: Vec<(i64, i64, i64)> = db::table("ticketing_refunds")
            .select(["id", "order_id", "amount_amount"])
            .filter(col("order_id").is_in(ids) & col("status").ne("failed"))
            .order_by("id")
            .get()
            .await?;
        for order in chunk {
            refunds_of.push(
                (refunds.iter())
                    .filter(|(_, of, _)| *of == order.id)
                    .map(|(id, _, amount)| (*id, *amount))
                    .collect(),
            );
        }
    }
    Ok(orders.into_iter().zip(refunds_of).collect())
}

impl Parted {
    /// Round the sums, the subtotal and what was refunded, and share each out to its parts by
    /// laravel-currency's allocation, as 0.2 shares money: the total and the discount, so the
    /// order's lines add up to its total, and `refunds`.
    async fn add_up(&self, refunds: &[(i64, i64)]) -> laravel::Result<()> {
        let currency = Currency::of(&self.total_currency)?;
        let rounded = |amount| Money {
            amount: rescale(amount, currency.code()),
            currency,
        };
        if self.total_amount + self.discount_amount == self.subtotal_amount {
            let parts = [self.total_amount, self.discount_amount].map(i64::cast_unsigned);
            if let [total, discount] = rounded(self.subtotal_amount).allocate(&parts)?[..] {
                db::table("ticketing_orders")
                    .filter(col("id").eq(self.id))
                    .update(values! { total_amount: total.amount, discount_amount: discount.amount })
                    .await?;
            }
        }
        let given: i64 = refunds.iter().map(|(_, amount)| amount).sum();
        if given == self.refunded_amount && given > 0 {
            let parts: Vec<u64> = (refunds.iter())
                .map(|(_, amount)| amount.cast_unsigned())
                .collect();
            let shares = rounded(self.refunded_amount).allocate(&parts)?;
            for ((id, _), share) in refunds.iter().zip(shares) {
                db::table("ticketing_refunds")
                    .filter(col("id").eq(*id))
                    .update(values! { amount_amount: share.amount })
                    .await?;
            }
        }
        Ok(())
    }
}

async fn statement(sql: String) -> laravel::Result<()> {
    db::default_connection()?
        .query(AssertSqlSafe(sql))
        .statement()
        .await?;
    Ok(())
}

/// SQL for `amount` in ISO's units, given its Stripe amount and its `currency`, an expression.
/// Each division is of a multiple, so it's exact on every database, and rounds to the nearest
/// unit as `rescale` does.
fn rescaled(amount: &str, currency: &str) -> String {
    let cases: String = (RESCALED.iter())
        .map(|(code, times, over)| {
            let value = if *over == 1 {
                format!("{amount} * {times}")
            } else {
                let (rest, half) = (format!("{amount} % {over}"), over / 2);
                format!(
                    "({amount} - {rest}) / {over} + CASE WHEN {rest} >= {half} THEN 1 WHEN {rest} <= -{half} THEN -1 ELSE 0 END"
                )
            };
            format!(" WHEN '{code}' THEN {value}")
        })
        .collect();
    format!("CASE UPPER({currency}){cases} ELSE {amount} END")
}

/// A Stripe amount in ISO 4217's minor units of `code`, in capitals, to the nearest unit.
fn rescale(amount: i64, code: &str) -> i64 {
    match RESCALED.iter().find(|(rescaled, ..)| *rescaled == code) {
        Some((_, times, 1)) => amount.saturating_mul(*times),
        Some((_, _, over)) => {
            let rest = amount % over;
            amount / over + i64::from(rest >= over / 2) - i64::from(rest <= -over / 2)
        }
        None => amount,
    }
}

/// The JSON with every money in it, `{"amount": .., "currency": ..}`, in ISO's units and
/// capitals, or `None` when it has none to change.
fn converted(payload: &str) -> laravel::Result<Option<String>> {
    let mut value: Value = serde_json::from_str(payload)?;
    Ok(if convert(&mut value) {
        Some(serde_json::to_string(&value)?)
    } else {
        None
    })
}

fn convert(value: &mut Value) -> bool {
    match value {
        Value::Array(items) => items.iter_mut().fold(false, |changed, item| convert(item) | changed),
        Value::Object(object) => {
            let amount = object.get("amount").and_then(Value::as_i64);
            let code = object.get("currency").and_then(Value::as_str);
            if let (Some(amount), Some(code), 2) = (amount, code, object.len()) {
                let upper = code.to_ascii_uppercase();
                let rescaled = rescale(amount, &upper);
                let changed = upper != code || rescaled != amount;
                object.insert("amount".into(), rescaled.into());
                object.insert("currency".into(), upper.into());
                return changed;
            }
            object.values_mut().fold(false, |changed, item| convert(item) | changed)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use laravel_currency::Money;

    use super::*;

    #[test]
    fn rescales_stripe_amounts_to_iso_units_as_laravel_currency_reads_them() {
        // Every ISO currency, by its code: a Stripe amount laravel-currency reads gives the same
        // minor units as `rescale`...
        let mut iso = 0;
        for n in 0..26_u16.pow(3) {
            let code = [n / 676, n / 26 % 26, n % 26].map(|letter| b'A' + letter as u8);
            let code = std::str::from_utf8(&code).unwrap();
            let Some(currency) = Currency::of(code).ok().filter(|currency| currency.is_iso()) else {
                continue;
            };
            iso += 1;
            let stripe = 123_000;
            let money = Money::from_stripe(stripe, currency).unwrap();
            assert_eq!(rescale(stripe, code), money.amount, "{code}");
        }
        assert_eq!(iso, 165);
        // ...and an amount that isn't a whole krona goes to the nearest.
        assert_eq!(rescale(1_250, "ISK"), 13);
        assert_eq!(rescale(1_249, "ISK"), 12);
        assert_eq!(rescale(-1_250, "UGX"), -13);
    }

    #[test]
    fn converts_the_money_in_events_and_webhooks() {
        let json = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let event = r#"{"id":"01J","order_id":7,"user_id":null,"total":{"amount":500000,"currency":"isk"},"late":false}"#;
        assert_eq!(
            json(&converted(event).unwrap().unwrap()),
            json(r#"{"id":"01J","order_id":7,"user_id":null,"total":{"amount":5000,"currency":"ISK"},"late":false}"#)
        );
        let webhook = r#"{"type":"refunded","payment_id":"pi_1","amount_refunded":{"amount":1500,"currency":"usd"}}"#;
        assert_eq!(
            json(&converted(webhook).unwrap().unwrap())["amount_refunded"],
            json(r#"{"amount":1500,"currency":"USD"}"#)
        );
        assert_eq!(converted(r#"{"type":"expired","session_id":"cs_1","order_id":7}"#).unwrap(), None);
        assert_eq!(converted(r#"{"total":{"amount":4900,"currency":"USD"}}"#).unwrap(), None);
    }

    #[test]
    fn rescales_in_sql_as_in_rust() {
        let sql = rescaled("price_amount", "price_currency");
        assert!(sql.starts_with("CASE UPPER(price_currency) WHEN 'ISK' THEN (price_amount - price_amount % 100) / 100 + CASE WHEN price_amount % 100 >= 50 THEN 1 WHEN price_amount % 100 <= -50 THEN -1 ELSE 0 END"), "{sql}");
        assert!(sql.contains(" WHEN 'MGA' THEN price_amount * 100") && sql.ends_with(" ELSE price_amount END"), "{sql}");
    }
}
