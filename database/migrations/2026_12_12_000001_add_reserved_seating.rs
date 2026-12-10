use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("ticketing_venues", |table| {
            table.id();
            table.string("name");
            table.timestamps();
        })
        .await?;

    tx.schema()
        .create("ticketing_sections", |table| {
            table.id();
            table.foreign_id("venue_id").references("ticketing_venues").cascade_on_delete();
            table.string("name");
            table.timestamps();
        })
        .await?;

    // A row is its seats: each seat names its row, and where the row and the seat are...
    tx.schema()
        .create("ticketing_seats", |table| {
            table.id();
            table.foreign_id("venue_id").references("ticketing_venues").cascade_on_delete();
            table.foreign_id("section_id").references("ticketing_sections").cascade_on_delete();
            table.string("row").length(32);
            table.string("number").length(32);
            table.string("label");
            table.big_integer("row_index");
            table.big_integer("position");
            table.big_integer("rank");
            table.boolean("accessible").default(false);
            table.boolean("companion").default(false);
            table.double("x");
            table.double("y");
            table.timestamps();
            table.unique(["section_id", "row", "number"]);
            table.index(["venue_id", "section_id", "row_index", "position"]);
        })
        .await?;

    // One row per event and seat, so a seat is sold once per event. The best seats on sale are
    // read in rank order, and a hold's seats by its id...
    tx.schema()
        .create("ticketing_event_seats", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.foreign_id("seat_id").references("ticketing_seats").cascade_on_delete();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.big_integer("rank");
            table.big_integer("price").nullable();
            table.string("status").length(16);
            table.big_integer("hold_id").nullable();
            table.big_integer("held_price").nullable();
            table.unique(["event_id", "seat_id"]);
            table.index(["ticket_type_id", "status", "rank"]);
            table.index(["hold_id"]);
        })
        .await?;

    tx.schema()
        .alter("ticketing_events", |table| {
            table.foreign_id("venue_id").nullable().references("ticketing_venues");
        })
        .await?;
    tx.schema()
        .alter("ticketing_ticket_types", |table| {
            table.boolean("seated").default(false);
        })
        .await?;

    // A hold of seats priced on their own costs their sum, and each ticket its seat's price...
    tx.schema()
        .alter("ticketing_holds", |table| {
            table.big_integer("subtotal_amount").default(0);
            table.string("subtotal_currency").length(3).default("");
        })
        .await?;
    tx.query(
        "UPDATE ticketing_holds SET subtotal_amount = unit_price_amount * quantity, subtotal_currency = unit_price_currency",
    )
    .statement()
    .await?;
    tx.schema()
        .alter("ticketing_tickets", |table| {
            table.foreign_id("seat_id").nullable().references("ticketing_seats");
            table.string("seat_label").nullable();
            table.big_integer("price_amount").default(0);
            table.string("price_currency").length(3).default("");
        })
        .await?;
    tx.query(
        "UPDATE ticketing_tickets SET \
         price_amount = (SELECT o.subtotal_amount / o.quantity FROM ticketing_orders o WHERE o.id = ticketing_tickets.order_id), \
         price_currency = (SELECT o.subtotal_currency FROM ticketing_orders o WHERE o.id = ticketing_tickets.order_id)",
    )
    .statement()
    .await?;
    Ok(())
}
