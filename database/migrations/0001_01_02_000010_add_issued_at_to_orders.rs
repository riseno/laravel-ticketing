use laravel::db::Transaction;

/// When each order's tickets were issued, so the sweeper finds a paid order without them by an
/// index, where it counted every paid order's tickets. An order before has it when it has all
/// its tickets: when the last was issued.
///
/// On MySQL each schema change commits, so a run stopped part way keeps what it did, and the next
/// skips the column and the index if they're there.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    if !tx.schema().has_column("ticketing_orders", "issued_at").await? {
        tx.schema()
            .alter("ticketing_orders", |table| {
                table.timestamp("issued_at").nullable();
            })
            .await?;
    }
    if !tx.schema().has_index("ticketing_orders", ["status", "issued_at", "id"]).await? {
        tx.schema()
            .alter("ticketing_orders", |table| {
                table.index(["status", "issued_at", "id"]);
            })
            .await?;
    }
    tx.query("UPDATE ticketing_orders SET issued_at = (SELECT MAX(t.created_at) FROM ticketing_tickets t WHERE t.order_id = ticketing_orders.id) WHERE issued_at IS NULL AND quantity <= (SELECT COUNT(*) FROM ticketing_tickets t WHERE t.order_id = ticketing_orders.id)")
        .statement()
        .await?;
    Ok(())
}
