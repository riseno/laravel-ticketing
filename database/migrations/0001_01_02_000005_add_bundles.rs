use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("ticketing_bundles", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.string("name");
            table.big_integer("price_amount");
            table.string("price_currency").length(3);
            table.timestamps();
        })
        .await?;

    tx.schema()
        .create("ticketing_bundle_items", |table| {
            table.id();
            table.foreign_id("bundle_id").references("ticketing_bundles").cascade_on_delete();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.big_integer("quantity");
            table.timestamps();
            table.unique(["bundle_id", "ticket_type_id"]);
        })
        .await?;

    // A hold of a bundle is a hold per ticket type, each naming the first, whose own id it is too.
    // No foreign keys, as for `admission_id`: they'd make deleting an event depend on the order
    // its rows are deleted in...
    tx.schema()
        .alter("ticketing_holds", |table| {
            table.big_integer("bundle_id").nullable();
            table.big_integer("bundle_quantity").nullable();
            table.big_integer("bundle_hold_id").nullable();
            table.index(["bundle_hold_id"]);
        })
        .await?;
    tx.schema()
        .alter("ticketing_orders", |table| {
            table.big_integer("bundle_id").nullable();
        })
        .await?;
    tx.schema()
        .alter("ticketing_tickets", |table| {
            table.big_integer("bundle_number").nullable();
        })
        .await
}
