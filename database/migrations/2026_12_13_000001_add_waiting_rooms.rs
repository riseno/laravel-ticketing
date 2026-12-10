use laravel::db::{self, Transaction};

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // One per event. Each turn is taken by moving `batches` on from the value a server read, and
    // the rooms whose turn has come are found by `next_batch_at`...
    tx.schema()
        .create("ticketing_waiting_rooms", |table| {
            table.id();
            table.foreign_id("event_id").unique().references("ticketing_events").cascade_on_delete();
            table.timestamp("opens_at");
            table.big_integer("admit");
            table.big_integer("every_ms");
            table.big_integer("lasts_seconds");
            table.big_integer("max_per_admission");
            table.timestamp("next_batch_at");
            table.big_integer("batches").default(0);
            table.big_integer("admitted").default(0);
            table.timestamps();
            table.index(["next_batch_at"]);
        })
        .await?;

    // One per event and buyer: their place, then their admission. The next batch is the waiting
    // entries in `(draw, id)` order, which the index reads in order...
    tx.schema()
        .create("ticketing_waiting_room_entries", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.big_integer("user_id");
            table.big_integer("draw");
            table.string("status").length(16);
            table.big_integer("quantity");
            table.big_integer("used").default(0);
            table.timestamp("admitted_at").nullable();
            table.timestamp("expires_at").nullable();
            table.timestamps();
            table.unique(["event_id", "user_id"]);
            table.index(["event_id", "status", "draw", "id"]);
            table.check("ticketing_waiting_room_entries_used", db::raw!("used >= 0"));
        })
        .await?;

    // The admission a hold's tickets count against, given back when it ends unpaid...
    tx.schema()
        .alter("ticketing_holds", |table| {
            table.big_integer("admission_id").nullable();
        })
        .await
}
