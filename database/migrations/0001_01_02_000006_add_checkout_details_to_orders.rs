use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // What the checkout that opened the order's session asked the gateway for: when the session
    // closes, which a retry with its idempotency key asks again, and where the buyer goes back to...
    tx.schema()
        .alter("ticketing_orders", |table| {
            table.timestamp("checkout_expires_at").nullable();
            table.text("success_url").nullable();
            table.text("cancel_url").nullable();
        })
        .await
}
