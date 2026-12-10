use laravel::db::Transaction;

// An application's own migration, made before the package's tables were, that changes one of
// them: the package's migrations run first whatever the application's dates.
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .alter("ticketing_events", |table| {
            table.index(["name"]);
        })
        .await
}
