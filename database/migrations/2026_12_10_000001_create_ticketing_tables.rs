use laravel::db::{self, Transaction};

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("ticketing_events", |table| {
            table.id();
            table.string("name");
            table.timestamp("starts_at").nullable();
            table.timestamp("ends_at").nullable();
            table.timestamps();
        })
        .await?;

    // `sold` and `held` change only by conditional updates, and the checks back them up...
    tx.schema()
        .create("ticketing_pools", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.string("name");
            table.big_integer("capacity");
            table.big_integer("sold").default(0);
            table.big_integer("held").default(0);
            table.timestamps();
            table.check("ticketing_pools_stock", db::raw!("sold >= 0 AND held >= 0 AND sold + held <= capacity"));
        })
        .await?;

    tx.schema()
        .create("ticketing_ticket_types", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.foreign_id("pool_id").nullable().references("ticketing_pools");
            table.string("name");
            table.big_integer("price_amount");
            table.string("price_currency").length(3);
            table.big_integer("capacity");
            table.big_integer("sold").default(0);
            table.big_integer("held").default(0);
            table.big_integer("max_per_order").nullable();
            table.big_integer("max_per_user").nullable();
            table.timestamp("slot_starts_at").nullable();
            table.timestamp("slot_ends_at").nullable();
            table.timestamps();
            table.check(
                "ticketing_ticket_types_stock",
                db::raw!("sold >= 0 AND held >= 0 AND sold + held <= capacity"),
            );
        })
        .await?;

    tx.schema()
        .create("ticketing_price_tiers", |table| {
            table.id();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.string("name");
            table.big_integer("price_amount");
            table.string("price_currency").length(3);
            table.timestamp("starts_at").nullable();
            table.timestamp("ends_at").nullable();
            table.timestamps();
        })
        .await?;

    tx.schema()
        .create("ticketing_promo_codes", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.string("code").length(64);
            table.big_integer("percent_off").nullable();
            table.big_integer("amount_off").nullable();
            table.big_integer("max_uses").nullable();
            table.big_integer("uses").default(0);
            table.timestamp("expires_at").nullable();
            table.timestamps();
            table.unique(["event_id", "code"]);
            table.check(
                "ticketing_promo_codes_uses",
                db::raw!("uses >= 0 AND (max_uses IS NULL OR uses <= max_uses)"),
            );
        })
        .await?;

    // What each user holds and bought of a ticket type, for its per-user limit...
    tx.schema()
        .create("ticketing_purchases", |table| {
            table.id();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.big_integer("user_id");
            table.big_integer("quantity").default(0);
            table.unique(["ticket_type_id", "user_id"]);
            table.check("ticketing_purchases_quantity", db::raw!("quantity >= 0"));
        })
        .await?;

    tx.schema()
        .create("ticketing_holds", |table| {
            table.id();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.big_integer("user_id").nullable();
            table.big_integer("quantity");
            table.big_integer("unit_price_amount");
            table.string("unit_price_currency").length(3);
            table.string("status").length(16);
            table.timestamp("expires_at");
            table.big_integer("waitlist_entry_id").nullable();
            table.timestamps();
            table.index(["status", "expires_at"]);
            table.index(["user_id", "status"]);
        })
        .await?;

    tx.schema()
        .create("ticketing_orders", |table| {
            table.id();
            table.foreign_id("hold_id").unique().references("ticketing_holds");
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.big_integer("user_id").nullable();
            table.string("email").nullable();
            table.big_integer("quantity");
            table.big_integer("subtotal_amount");
            table.string("subtotal_currency").length(3);
            table.big_integer("discount_amount");
            table.string("discount_currency").length(3);
            table.big_integer("total_amount");
            table.string("total_currency").length(3);
            table.big_integer("promo_code_id").nullable();
            table.string("status").length(16);
            table.string("gateway").length(32);
            table.string("gateway_session_id").nullable().unique();
            table.string("gateway_payment_id").nullable().index();
            table.text("checkout_url").nullable();
            table.string("refund_reason").length(32).nullable();
            table.string("gateway_refund_id").nullable();
            table.big_integer("attempts").default(0);
            table.timestamp("locked_until").nullable();
            table.text("last_error").nullable();
            table.timestamp("paid_at").nullable();
            table.timestamp("refunded_at").nullable();
            table.timestamps();
            table.index(["status", "locked_until"]);
        })
        .await?;

    tx.schema()
        .create("ticketing_idempotency_keys", |table| {
            table.string("key").primary();
            table.foreign_id("order_id").references("ticketing_orders").cascade_on_delete();
            table.timestamp("created_at").nullable();
        })
        .await?;

    tx.schema()
        .create("ticketing_tickets", |table| {
            table.id();
            table.foreign_id("order_id").references("ticketing_orders").cascade_on_delete();
            table.foreign_id("event_id").references("ticketing_events").cascade_on_delete();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.big_integer("user_id").nullable();
            table.big_integer("number");
            table.string("code").length(64).unique();
            table.string("status").length(16);
            table.timestamp("checked_in_at").nullable();
            table.string("checked_in_gate").nullable();
            table.timestamps();
            table.unique(["order_id", "number"]);
            table.index(["user_id", "status"]);
        })
        .await?;

    tx.schema()
        .create("ticketing_waitlist_entries", |table| {
            table.id();
            table.foreign_id("ticket_type_id").references("ticketing_ticket_types").cascade_on_delete();
            table.big_integer("user_id");
            table.big_integer("quantity");
            table.string("status").length(16);
            table.big_integer("hold_id").nullable();
            table.timestamp("offered_at").nullable();
            table.timestamps();
            table.unique(["ticket_type_id", "user_id"]);
            table.index(["ticket_type_id", "status", "id"]);
        })
        .await?;

    // Each webhook is kept once under its gateway's event ID, until it's been handled...
    tx.schema()
        .create("ticketing_webhook_events", |table| {
            table.string("id").primary();
            table.string("gateway").length(32);
            table.string("type");
            table.long_text("payload");
            table.big_integer("attempts").default(0);
            table.timestamp("locked_until").nullable();
            table.timestamp("processed_at").nullable();
            table.text("last_error").nullable();
            table.timestamp("created_at").nullable();
            table.index(["processed_at", "locked_until"]);
        })
        .await?;

    tx.schema()
        .create("ticketing_outbox", |table| {
            table.id();
            table.string("event_id").length(26).unique();
            table.string("name").length(64);
            table.long_text("payload");
            table.big_integer("attempts").default(0);
            table.timestamp("locked_until").nullable();
            table.timestamp("published_at").nullable();
            table.text("last_error").nullable();
            table.timestamp("created_at").nullable();
            table.index(["published_at", "id"]);
        })
        .await?;

    tx.schema()
        .create("ticketing_inbox", |table| {
            table.string("consumer").length(128);
            table.string("event_id").length(26);
            table.timestamp("created_at").nullable();
            table.primary(["consumer", "event_id"]);
        })
        .await
}
