use laravel::db::{self, col, values};
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use super::{LEASE, Payment, Settled, backoff, refund_pending, refunded, settle_and_issue};
use crate::Money;
use crate::database::clock;
use crate::models::{HoldStatus, Order, hold, order};

const WEBHOOKS: &str = "ticketing_webhook_events";

/// A payment event, as every gateway's webhooks come to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PaymentEvent {
    /// The checkout session was paid. `order_id` is the session's reference, which finds the
    /// order when a crash kept the session's id from being stored.
    Paid {
        session_id: String,
        payment_id: Option<String>,
        order_id: Option<i64>,
    },
    /// The checkout session expired unpaid.
    Expired {
        session_id: String,
        order_id: Option<i64>,
    },
    /// The payment was refunded, all or part, by the package or in the gateway's dashboard.
    /// `amount_refunded` is how much of it has been refunded in all, or `None` for all of it.
    Refunded {
        payment_id: String,
        amount_refunded: Option<Money>,
    },
}

/// A gateway's webhook, verified and read: its id, which is stored once, and the payment event,
/// or `None` for one the package doesn't handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Webhook {
    /// The gateway's id for the event, such as Stripe's `evt_...`.
    pub id: String,
    pub gateway: String,
    /// The gateway's name for the event, such as `checkout.session.completed`.
    pub kind: String,
    pub event: Option<PaymentEvent>,
}

/// What [`Webhooks::receive`] did with a webhook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// Stored and handled.
    Handled,
    /// Seen before: stored already, so nothing was done.
    Duplicate,
    /// Stored, but handling it failed. The sweeper tries again.
    Deferred(String),
    /// Not an event the package handles.
    Ignored,
}

/// Where gateways' webhooks come in.
///
/// ```no_run
/// use laravel_ticketing::{PaymentEvent, Webhook, Webhooks};
///
/// # async fn example() -> laravel::Result<()> {
/// let received = Webhooks::receive(Webhook {
///     id: "evt_123".into(),
///     gateway: "paddle".into(),
///     kind: "transaction.completed".into(),
///     event: Some(PaymentEvent::Paid {
///         session_id: "txn_123".into(),
///         payment_id: Some("txn_123".into()),
///         order_id: None,
///     }),
/// })
/// .await?;
/// # Ok(()) }
/// ```
pub struct Webhooks;

impl Webhooks {
    /// Store the webhook under its id, once, then handle it: settle a paid order and issue its
    /// tickets, release an expired session's hold, or record a refund. A repeat of a stored
    /// webhook does nothing. A webhook whose handling fails is kept, and the sweeper tries it
    /// again, so the gateway may be told it arrived.
    ///
    /// ```no_run
    /// # async fn example(webhook: laravel_ticketing::Webhook) -> laravel::Result<()> {
    /// let received = laravel_ticketing::Webhooks::receive(webhook).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written, so the gateway sends the webhook again.
    pub async fn receive(webhook: Webhook) -> laravel::Result<Received> {
        let Some(event) = &webhook.event else {
            return Ok(Received::Ignored);
        };
        let stored = db::table(WEBHOOKS)
            .insert_or_ignore(values! {
                id: &webhook.id,
                gateway: &webhook.gateway,
                "type": &webhook.kind,
                payload: serde_json::to_string(event)?,
                created_at: clock::now()?,
            })
            .await?;
        if stored == 0 {
            return Ok(Received::Duplicate);
        }
        Ok(match handle(&webhook.id).await? {
            None => Received::Duplicate,
            Some(Ok(())) => Received::Handled,
            Some(Err(error)) => Received::Deferred(error),
        })
    }
}

/// Handle a stored webhook under a lease: `None` when another server has it or it's handled.
pub(crate) async fn handle(id: &str) -> laravel::Result<Option<Result<(), String>>> {
    let claimed = db::table(WEBHOOKS)
        .filter(col("id").eq(id) & col("processed_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    if claimed == 0 {
        return Ok(None);
    }
    let (payload, attempts): (String, i64) = db::table(WEBHOOKS)
        .select(["payload", "attempts"])
        .filter(col("id").eq(id))
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("webhook `{id}` disappeared")))?;
    let outcome = match serde_json::from_str::<PaymentEvent>(&payload) {
        Ok(event) => process(&event).await,
        Err(error) => Err(error.into()),
    };
    match outcome {
        Ok(()) => {
            db::table(WEBHOOKS)
                .filter(col("id").eq(id))
                .update(values! { processed_at: clock::now()?, locked_until: None::<Timestamp>, last_error: None::<String> })
                .await?;
            Ok(Some(Ok(())))
        }
        Err(error) => {
            tracing::warn!(webhook = id, %error, "A payment webhook couldn't be handled yet");
            db::table(WEBHOOKS)
                .filter(col("id").eq(id))
                .update(values! { locked_until: clock::later(backoff(attempts))?, last_error: error.to_string() })
                .await?;
            Ok(Some(Err(error.to_string())))
        }
    }
}

/// The webhooks waiting to be handled again, oldest first: those that failed, and those whose
/// receiver went down before it took them. A webhook just stored is its receiver's.
pub(crate) async fn due_webhooks(limit: u64) -> laravel::Result<Vec<String>> {
    db::table(WEBHOOKS)
        .filter(col("processed_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .filter(col("attempts").gt(0) | col("created_at").le(clock::later(-LEASE)?))
        .order_by("created_at")
        .limit(limit)
        .pluck("id")
        .await
}

async fn process(event: &PaymentEvent) -> laravel::Result<()> {
    match event {
        PaymentEvent::Paid {
            session_id,
            payment_id,
            order_id,
        } => {
            let order = find_by_session(session_id, *order_id)
                .await?
                .ok_or_else(|| {
                    laravel::Error::msg(format!("no order has checkout session `{session_id}` yet"))
                })?;
            let payment = Payment {
                gateway: order.gateway.clone(),
                reference: payment_id.clone(),
            };
            if let Settled::Refund(order) = settle_and_issue(&order, &payment).await? {
                refund_pending(order.id).await?;
            }
            Ok(())
        }
        PaymentEvent::Expired {
            session_id,
            order_id,
        } => {
            let Some(order) = find_by_session(session_id, *order_id).await? else {
                return Ok(());
            };
            db::transaction_with_attempts(5, async |_| {
                hold::end_in_transaction(order.hold_id, HoldStatus::Released)
                    .await
                    .map(drop)
            })
            .await
        }
        PaymentEvent::Refunded {
            payment_id,
            amount_refunded,
        } => {
            let order = Order::first_where(Order::gateway_payment_id.eq(payment_id))
                .await?
                .ok_or_else(|| {
                    laravel::Error::msg(format!("no order has payment `{payment_id}` yet"))
                })?;
            db::transaction_with_attempts(5, async |_| {
                refunded(&order, amount_refunded.as_ref()).await
            })
            .await
        }
    }
}

/// The order whose checkout session this is, by its stored id or else by the session's
/// reference, which then stores the id.
async fn find_by_session(
    session_id: &str,
    order_id: Option<i64>,
) -> laravel::Result<Option<Order>> {
    if let Some(order) = Order::first_where(Order::gateway_session_id.eq(session_id)).await? {
        return Ok(Some(order));
    }
    let Some(order) = order_id else {
        return Ok(None);
    };
    db::table(order::ORDERS)
        .filter(col("id").eq(order) & col("gateway_session_id").is_null())
        .update(values! { gateway_session_id: session_id })
        .await?;
    Order::first_where(Order::id.eq(order) & Order::gateway_session_id.eq(session_id)).await
}
