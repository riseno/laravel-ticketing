use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // Two gateways may give events the same id, so each event is stored once per gateway. The id
    // is changed too, as SQLite keeps a column's own primary key until the column changes...
    tx.schema()
        .alter("ticketing_webhook_events", |table| {
            table.string("id").change();
            table.drop_primary();
            table.primary(["gateway", "id"]);
        })
        .await
}
