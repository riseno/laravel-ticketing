//! The domain events. Each is written to the outbox in the transaction that made the change, then
//! dispatched as a Laravel event, so a `#[listener]` hears it and `#[listener(queued)]` hands it to
//! the queue. Delivery is at least once: deduplicate on `id` with
//! [`Inbox::once`](crate::Inbox::once).

use laravel::event::Event;
use laravel::queue::Queueable;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::Money;

pub(crate) mod outbox;

pub use outbox::{Inbox, Outbox};

/// A domain event's name and id, as the outbox stores it.
pub trait TicketingEvent: Serialize + Send + Sync + 'static {
    /// The name the outbox stores, which is the type's name.
    const NAME: &'static str;

    /// The event's id, a ULID, the same on every delivery.
    fn id(&self) -> &str;
}

macro_rules! events {
    ($($(#[$meta:meta])* $name:ident { $($(#[$field_meta:meta])* pub $field:ident: $ty:ty,)* })*) => {
        $(
            $(#[$meta])*
            #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Event, Queueable)]
            pub struct $name {
                /// The event's id, a ULID, the same on every delivery.
                pub id: String,
                $($(#[$field_meta])* pub $field: $ty,)*
            }

            impl TicketingEvent for $name {
                const NAME: &'static str = stringify!($name);

                fn id(&self) -> &str {
                    &self.id
                }
            }
        )*

        /// Dispatch an outbox row's event by its name.
        pub(crate) async fn dispatch(name: &str, payload: &str) -> laravel::Result<()> {
            match name {
                $(stringify!($name) => laravel::event::dispatch(serde_json::from_str::<$name>(payload)?).await,)*
                other => Err(laravel::Error::msg(format!("the outbox has an event it doesn't know: `{other}`"))),
            }
        }
    };
}

events! {
    /// Stock was set aside by a hold.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::TicketsHeld;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |held: Event<TicketsHeld>| {
    ///         tracing::info!(hold = held.hold_id, quantity = held.quantity, "Tickets held");
    ///     });
    /// });
    /// ```
    TicketsHeld {
        pub hold_id: i64,
        pub ticket_type_id: i64,
        pub user_id: Option<i64>,
        pub quantity: i64,
    }

    /// A hold ran out unpaid, and its stock went back on sale.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::HoldExpired;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |expired: Event<HoldExpired>| {
    ///         tracing::info!(hold = expired.hold_id, "Hold expired");
    ///     });
    /// });
    /// ```
    HoldExpired {
        pub hold_id: i64,
        pub ticket_type_id: i64,
        pub user_id: Option<i64>,
        pub quantity: i64,
    }

    /// A hold was released before it ran out, and its stock went back on sale.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::HoldReleased;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |released: Event<HoldReleased>| {
    ///         tracing::info!(hold = released.hold_id, "Hold released");
    ///     });
    /// });
    /// ```
    HoldReleased {
        pub hold_id: i64,
        pub ticket_type_id: i64,
        pub user_id: Option<i64>,
        pub quantity: i64,
    }

    /// An order was paid for. Its [`TicketIssued`] events follow.
    ///
    /// ```no_run
    /// use laravel::event::{Event, listener};
    /// use laravel_ticketing::{Inbox, OrderPaid};
    ///
    /// #[listener(queued)]
    /// async fn send_receipt(paid: Event<OrderPaid>) -> laravel::Result<()> {
    ///     Inbox::once("send-receipt", &paid.id, async || {
    ///         // Email the receipt for paid.order_id...
    ///         Ok(())
    ///     })
    ///     .await?;
    ///     Ok(())
    /// }
    /// ```
    OrderPaid {
        pub order_id: i64,
        pub user_id: Option<i64>,
        pub total: Money,
        /// Whether the payment came after its hold ran out, and the stock was still there.
        pub late: bool,
    }

    /// A ticket was issued for a paid order.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::TicketIssued;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |issued: Event<TicketIssued>| {
    ///         tracing::info!(ticket = issued.ticket_id, "Ticket issued");
    ///     });
    /// });
    /// ```
    TicketIssued {
        pub ticket_id: i64,
        pub order_id: i64,
        pub ticket_type_id: i64,
        pub user_id: Option<i64>,
    }

    /// A ticket changed hands. The old holder's QR code no longer works.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::TicketTransferred;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |moved: Event<TicketTransferred>| {
    ///         tracing::info!(ticket = moved.ticket_id, to = moved.to_user_id, "Ticket transferred");
    ///     });
    /// });
    /// ```
    TicketTransferred {
        pub ticket_id: i64,
        pub from_user_id: Option<i64>,
        pub to_user_id: i64,
    }

    /// A ticket was scanned in at a gate.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::TicketCheckedIn;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |scan: Event<TicketCheckedIn>| {
    ///         tracing::info!(ticket = scan.ticket_id, gate = scan.gate, "Checked in");
    ///     });
    /// });
    /// ```
    TicketCheckedIn {
        pub ticket_id: i64,
        pub event_id: i64,
        pub gate: Option<String>,
    }

    /// A refund of some or all of an order reached the gateway, or needed none, or was made in
    /// the gateway's dashboard. Its tickets stopped working, and their stock went back on sale,
    /// when it was made.
    ///
    /// ```no_run
    /// use laravel::event::{Event, listener};
    /// use laravel_ticketing::{Inbox, RefundIssued};
    ///
    /// #[listener(queued)]
    /// async fn send_refund_receipt(refund: Event<RefundIssued>) -> laravel::Result<()> {
    ///     Inbox::once("refund-receipt", &refund.id, async || {
    ///         // Email refund.amount back for refund.ticket_ids...
    ///         Ok(())
    ///     })
    ///     .await?;
    ///     Ok(())
    /// }
    /// ```
    RefundIssued {
        pub refund_id: i64,
        pub order_id: i64,
        pub user_id: Option<i64>,
        pub amount: Money,
        /// The tickets it voided, none for a refund of money only.
        pub ticket_ids: Vec<i64>,
        /// `requested`, `payment_after_expiry` or `gateway`, for a refund made in the gateway's
        /// dashboard.
        pub reason: String,
    }

    /// A refund the gateway took has failed since, as when the buyer's card was closed: its
    /// money went back to the merchant, so pay the buyer back another way. Its tickets stay void,
    /// and its amount came off the order's `refunded`.
    ///
    /// ```no_run
    /// use laravel::event::{Event, listener};
    /// use laravel_ticketing::{Inbox, RefundFailed};
    ///
    /// #[listener(queued)]
    /// async fn pay_back_another_way(failed: Event<RefundFailed>) -> laravel::Result<()> {
    ///     Inbox::once("refund-failed", &failed.id, async || {
    ///         // Ask the buyer of failed.order_id how to send them failed.amount...
    ///         Ok(())
    ///     })
    ///     .await?;
    ///     Ok(())
    /// }
    /// ```
    RefundFailed {
        pub refund_id: i64,
        pub order_id: i64,
        pub user_id: Option<i64>,
        pub amount: Money,
    }

    /// An order's payment went back to the buyer in full, and its tickets stopped working: the
    /// last of its refunds reached the gateway. A [`RefundIssued`] comes with each refund.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::OrderRefunded;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |refunded: Event<OrderRefunded>| {
    ///         tracing::info!(order = refunded.order_id, reason = refunded.reason, "Refunded");
    ///     });
    /// });
    /// ```
    OrderRefunded {
        pub order_id: i64,
        pub user_id: Option<i64>,
        /// What its refunds gave back together.
        pub amount: Money,
        /// `requested`, `payment_after_expiry` or `gateway`, for a refund made in the gateway's
        /// dashboard.
        pub reason: String,
    }

    /// A paid order was cancelled without a refund. Its tickets stopped working, and its stock
    /// went back on sale.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::OrderCancelled;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |cancelled: Event<OrderCancelled>| {
    ///         tracing::info!(order = cancelled.order_id, "Order cancelled");
    ///     });
    /// });
    /// ```
    OrderCancelled {
        pub order_id: i64,
        pub user_id: Option<i64>,
    }

    /// Stock came back and was held for the next person on a waitlist.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::WaitlistOffered;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |offer: Event<WaitlistOffered>| {
    ///         // Tell offer.user_id their tickets are held until the hold expires...
    ///     });
    /// });
    /// ```
    WaitlistOffered {
        pub waitlist_entry_id: i64,
        pub hold_id: i64,
        pub ticket_type_id: i64,
        pub user_id: i64,
        pub quantity: i64,
    }

    /// A buyer was let in from an event's waiting room, and may hold up to `quantity` tickets
    /// until `expires_at`.
    ///
    /// ```no_run
    /// use laravel::event::Event;
    /// use laravel_ticketing::WaitingRoomAdmitted;
    ///
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.listen(async |admitted: Event<WaitingRoomAdmitted>| {
    ///         // Tell admitted.user_id it's their turn, until admitted.expires_at...
    ///     });
    /// });
    /// ```
    WaitingRoomAdmitted {
        pub event_id: i64,
        pub user_id: i64,
        pub quantity: i64,
        pub expires_at: Timestamp,
    }
}
