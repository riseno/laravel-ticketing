use laravel::db::{self, Transaction};

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("ticketing_events", |table| {
            table.big_integer("max_per_user").nullable();
        })
        .await?;

    // What each user holds and bought of an event, across its ticket types, for its limit...
    tx.schema()
        .create("ticketing_event_purchases", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.big_integer("user_id");
            table.big_integer("quantity").default(0);
            table.unique(["event_id", "user_id"]);
            table.check("ticketing_event_purchases_quantity", db::raw!("quantity >= 0"));
        })
        .await?;

    // Each refund of an order is a row, sent to the gateway under a lease of its own...
    tx.schema()
        .create("ticketing_refunds", |table| {
            table.id();
            table.foreign_id("order_id").references("ticketing_orders").cascade_on_delete();
            table.big_integer("amount_amount");
            table.string("amount_currency").length(3);
            table.big_integer("quantity");
            table.string("reason").length(32);
            table.string("status").length(16);
            table.string("gateway_refund_id").nullable();
            table.big_integer("attempts").default(0);
            table.timestamp("locked_until").nullable();
            table.text("last_error").nullable();
            table.timestamp("refunded_at").nullable();
            table.timestamps();
            table.index(["status", "locked_until"]);
            table.check("ticketing_refunds_amount", db::raw!("amount_amount >= 0 AND quantity >= 0"));
        })
        .await?;

    // Each refund's lease replaces the order's, and the order keeps how much it gave back...
    tx.schema()
        .alter("ticketing_orders", |table| {
            table.drop_column(["gateway_refund_id", "attempts", "locked_until", "last_error"]);
        })
        .await?;
    tx.schema()
        .alter("ticketing_orders", |table| {
            table.big_integer("refunded_amount").default(0);
            table.string("refunded_currency").length(3).default("");
        })
        .await?;
    tx.query("UPDATE ticketing_orders SET refunded_currency = total_currency")
        .statement()
        .await?;

    tx.schema()
        .alter("ticketing_tickets", |table| {
            table.foreign_id("refund_id").nullable().references("ticketing_refunds");
        })
        .await
}
