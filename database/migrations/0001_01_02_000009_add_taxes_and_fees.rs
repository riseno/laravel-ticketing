use laravel::db::{self, Driver, Transaction, col, values};
use laravel::time::Timestamp;
use laravel_currency::MoneyBlueprint;
use serde_json::{Value, json};

/// Taxes and booking fees: tax rates on events and ticket types, fees on events, and each order's
/// lines, kept as it was priced. Orders made before have a line of what they cost, and one of
/// their discount, and no tax or fee; their refunds have none either.
///
/// On MySQL each schema change commits, so a run stopped part way keeps what it did before the
/// stop, and the next run skips each step done already: a table that's there, columns that are,
/// orders with lines.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    if !tx.schema().has_table("ticketing_tax_rates").await? {
        tx.schema()
            .create("ticketing_tax_rates", |table| {
                table.id();
                table.foreign_id("event_id").nullable().references("ticketing_events").cascade_on_delete();
                table.foreign_id("ticket_type_id").nullable().references("ticketing_ticket_types").cascade_on_delete();
                table.string("name");
                table.string("percent").length(32);
                table.boolean("inclusive").default(true);
                table.timestamps();
            })
            .await?;
    }
    if !tx.schema().has_table("ticketing_fees").await? {
        tx.schema()
            .create("ticketing_fees", |table| {
                table.id();
                table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
                table.string("name");
                table.big_integer("amount").nullable();
                table.string("currency").length(8).nullable();
                table.string("percent").length(32).nullable();
                table.boolean("per_order").default(false);
                table.boolean("taxed").default(false);
                table.boolean("absorbed").default(false);
                table.boolean("refundable").default(true);
                table.timestamps();
            })
            .await?;
    }
    // No foreign keys but the order's: a line keeps what it was priced with after its ticket
    // type, seat, rate or fee is gone...
    if !tx.schema().has_table("ticketing_order_lines").await? {
        tx.schema()
            .create("ticketing_order_lines", |table| {
                table.id();
                table.foreign_id("order_id").references("ticketing_orders").cascade_on_delete();
                table.big_integer("number");
                table.string("kind").length(16);
                table.big_integer("parent").nullable();
                table.text("description");
                table.big_integer("ticket_type_id").nullable();
                table.big_integer("seat_id").nullable();
                table.big_integer("bundle_id").nullable();
                table.big_integer("tax_rate_id").nullable();
                table.big_integer("fee_id").nullable();
                table.big_integer("quantity");
                table.money("unit_price");
                table.big_integer("amount");
                table.string("currency").length(8);
                table.money("base");
                table.string("percent").length(32).nullable();
                table.boolean("inclusive").default(false);
                table.boolean("absorbed").default(false);
                table.boolean("refundable").default(false);
                table.timestamps();
                table.unique(["order_id", "number"]);
            })
            .await?;
    }
    // A refund's money in plain columns, which 0.1 named amount_amount and amount_currency. MySQL
    // won't rename a column its check uses, so there the check goes and comes back in the same
    // statement, which a stop can't split...
    if tx.schema().has_column("ticketing_refunds", "amount_amount").await? {
        if matches!(tx.driver(), Driver::MySql | Driver::MariaDb) {
            tx.query("ALTER TABLE ticketing_refunds DROP CHECK ticketing_refunds_amount, RENAME COLUMN amount_amount TO amount, RENAME COLUMN amount_currency TO currency, ADD CONSTRAINT ticketing_refunds_amount CHECK (amount >= 0 AND quantity >= 0)")
                .statement()
                .await?;
        } else {
            tx.schema()
                .alter("ticketing_refunds", |table| {
                    table.rename_column("amount_amount", "amount");
                    table.rename_column("amount_currency", "currency");
                })
                .await?;
        }
    }
    for (table, from) in [("ticketing_orders", "total_currency"), ("ticketing_refunds", "currency")] {
        if !tx.schema().has_column(table, "tax_amount").await? {
            tx.schema()
                .alter(table, |table| {
                    for money in ["tax", "fees"] {
                        table.big_integer(format!("{money}_amount")).default(0);
                        table.string(format!("{money}_currency")).length(8).default("");
                    }
                })
                .await?;
        }
        tx.query(db::AssertSqlSafe(format!(
            "UPDATE {table} SET tax_currency = {from}, fees_currency = {from}"
        )))
        .statement()
        .await?;
    }
    // A promo code's percentage off is a percent as a tax rate's is, which may have decimals...
    tx.schema()
        .alter("ticketing_promo_codes", |table| {
            (table.string("percent_off").length(32).nullable().change())
                .using(db::raw!("CAST(percent_off AS VARCHAR(32))"));
        })
        .await?;
    // A promo code's amount off is in its event's currency, when its ticket types have one; one
    // left without is in the order's, as before...
    if !tx.schema().has_column("ticketing_promo_codes", "amount_off_currency").await? {
        tx.schema()
            .alter("ticketing_promo_codes", |table| {
                table.string("amount_off_currency").length(8).nullable();
            })
            .await?;
    }
    tx.query("UPDATE ticketing_promo_codes SET amount_off_currency = (SELECT MIN(price_currency) FROM ticketing_ticket_types t WHERE t.event_id = ticketing_promo_codes.event_id) WHERE amount_off IS NOT NULL AND event_id IN (SELECT event_id FROM ticketing_ticket_types GROUP BY event_id HAVING COUNT(DISTINCT price_currency) = 1)")
        .statement()
        .await?;

    tx.scope(async |_| {
        lines().await?;
        events().await
    })
    .await
}

/// An order made before 0.2, with what its lines need.
#[derive(Debug, db::FromRow)]
struct Before {
    id: i64,
    quantity: i64,
    ticket_type_id: i64,
    bundle_id: Option<i64>,
    bundles: Option<i64>,
    subtotal_amount: i64,
    subtotal_currency: String,
    discount_amount: i64,
    ticket_type: String,
    bundle: Option<String>,
    code: Option<String>,
    created_at: Timestamp,
    updated_at: Timestamp,
}

/// A line for each order without lines of what it cost, its ticket type's tickets or its
/// bundles, and one of its discount under it.
async fn lines() -> laravel::Result<()> {
    let mut after = 0;
    loop {
        let orders: Vec<Before> = db::table("ticketing_orders as o")
            .join("ticketing_holds as h", col("h.id").eq(col("o.hold_id")))
            .join("ticketing_ticket_types as t", col("t.id").eq(col("o.ticket_type_id")))
            .left_join("ticketing_bundles as b", col("b.id").eq(col("o.bundle_id")))
            .left_join("ticketing_promo_codes as p", col("p.id").eq(col("o.promo_code_id")))
            .select([
                "o.id",
                "o.quantity",
                "o.ticket_type_id",
                "o.bundle_id",
                "h.bundle_quantity as bundles",
                "o.subtotal_amount",
                "o.subtotal_currency",
                "o.discount_amount",
                "t.name as ticket_type",
                "b.name as bundle",
                "p.code as code",
                "o.created_at",
                "o.updated_at",
            ])
            .filter(col("o.id").gt(after))
            .filter(db::raw!("NOT EXISTS (SELECT 1 FROM ticketing_order_lines l WHERE l.order_id = o.id)"))
            .order_by("o.id")
            .limit(500)
            .get()
            .await?;
        let Some(last) = orders.last() else {
            return Ok(());
        };
        after = last.id;
        let mut rows = Vec::with_capacity(orders.len() * 2);
        for order in &orders {
            let currency = order.subtotal_currency.as_str();
            let (kind, quantity, description) = match (&order.bundle, order.bundle_id) {
                (Some(bundle), Some(_)) => ("bundle", order.bundles.unwrap_or(1), bundle.clone()),
                _ => ("ticket", order.quantity, order.ticket_type.clone()),
            };
            let ticket_type = (kind == "ticket").then_some(order.ticket_type_id);
            let quantity = quantity.max(1);
            // Half up, for a subtotal that doesn't divide evenly...
            let unit = (2 * order.subtotal_amount + quantity) / (2 * quantity);
            rows.push(values! {
                order_id: order.id,
                number: 1,
                kind: kind,
                parent: None::<i64>,
                description: description,
                ticket_type_id: ticket_type,
                bundle_id: order.bundle_id,
                quantity: quantity,
                unit_price_amount: unit,
                unit_price_currency: currency,
                amount: order.subtotal_amount,
                currency: currency,
                base_amount: 0,
                base_currency: currency,
                created_at: order.created_at,
                updated_at: order.updated_at,
            });
            if order.discount_amount > 0 {
                rows.push(values! {
                    order_id: order.id,
                    number: 2,
                    kind: "discount",
                    parent: Some(1_i64),
                    description: order.code.clone().unwrap_or_else(|| "Discount".into()),
                    ticket_type_id: ticket_type,
                    bundle_id: None::<i64>,
                    quantity: 1,
                    unit_price_amount: -order.discount_amount,
                    unit_price_currency: currency,
                    amount: -order.discount_amount,
                    currency: currency,
                    base_amount: 0,
                    base_currency: currency,
                    created_at: order.created_at,
                    updated_at: order.updated_at,
                });
            }
        }
        db::table("ticketing_order_lines").insert(rows).await?;
    }
}

/// The events not published yet carry the totals events have now: `OrderPaid` its order's
/// subtotal and discount and no tax or fee, `RefundIssued` its refund's amount, which migration 8
/// may have shared out again, and no tax or fee.
async fn events() -> laravel::Result<()> {
    let events: Vec<(i64, String, String)> = db::table("ticketing_outbox")
        .select(["id", "name", "payload"])
        .filter(col("published_at").is_null() & col("name").is_in(["OrderPaid", "RefundIssued"]))
        .get()
        .await?;
    for (id, name, payload) in events {
        let mut event: Value = serde_json::from_str(&payload)?;
        let money = if name == "OrderPaid" { "total" } else { "amount" };
        let nothing = json!({ "amount": 0, "currency": event[money]["currency"] });
        if name == "OrderPaid" {
            let order: Option<(i64, String, i64)> = db::table("ticketing_orders")
                .select(["subtotal_amount", "subtotal_currency", "discount_amount"])
                .filter(col("id").eq(event["order_id"].as_i64().unwrap_or_default()))
                .first()
                .await?;
            let (subtotal, currency, discount) = order.unwrap_or_default();
            event["subtotal"] = json!({ "amount": subtotal, "currency": currency });
            event["discount"] = json!({ "amount": discount, "currency": currency });
        } else {
            let amount: Option<i64> = db::table("ticketing_refunds")
                .filter(col("id").eq(event["refund_id"].as_i64().unwrap_or_default()))
                .value("amount")
                .await?;
            if let Some(amount) = amount {
                event["amount"]["amount"] = amount.into();
            }
        }
        event["tax"] = nothing.clone();
        event["fees"] = nothing;
        db::table("ticketing_outbox")
            .filter(col("id").eq(id))
            .update(values! { payload: serde_json::to_string(&event)? })
            .await?;
    }
    Ok(())
}
