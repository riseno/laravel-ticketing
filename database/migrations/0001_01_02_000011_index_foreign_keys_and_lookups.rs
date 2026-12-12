use laravel::db::Transaction;

/// What's looked up by and joined on without an index: a buyer's orders, newest first, a
/// refund by the gateway's id, a ticket type's check-ins, its newest holds, an event's tickets by
/// status, and the foreign keys deleting an event cascades through or checks. MySQL makes an
/// index for each foreign key, which these find, so there they're only the composite ones;
/// PostgreSQL and SQLite make none, so deleting an event read every refund, ticket and order.
///
/// On MySQL each schema change commits, so a run stopped part way keeps the indexes it made, and
/// the next skips them.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let indexes: [(&str, &[&str]); 19] = [
        ("ticketing_orders", &["user_id", "id"]),
        ("ticketing_orders", &["event_id"]),
        ("ticketing_orders", &["ticket_type_id"]),
        ("ticketing_refunds", &["gateway_refund_id"]),
        ("ticketing_refunds", &["order_id"]),
        ("ticketing_tickets", &["ticket_type_id", "checked_in_at"]),
        ("ticketing_tickets", &["event_id", "status"]),
        ("ticketing_tickets", &["refund_id"]),
        ("ticketing_holds", &["ticket_type_id", "id"]),
        ("ticketing_holds", &["event_id"]),
        ("ticketing_idempotency_keys", &["order_id"]),
        ("ticketing_pools", &["event_id"]),
        ("ticketing_ticket_types", &["event_id"]),
        ("ticketing_price_tiers", &["ticket_type_id"]),
        ("ticketing_bundles", &["event_id"]),
        ("ticketing_bundle_items", &["ticket_type_id"]),
        ("ticketing_tax_rates", &["event_id"]),
        ("ticketing_tax_rates", &["ticket_type_id"]),
        ("ticketing_fees", &["event_id"]),
    ];
    for (table, columns) in indexes {
        if !tx.schema().has_index(table, columns).await? {
            tx.schema()
                .alter(table, |blueprint| {
                    blueprint.index(columns);
                })
                .await?;
        }
    }
    Ok(())
}
