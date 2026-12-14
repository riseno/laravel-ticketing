use std::future::Future;
use std::pin::Pin;

use laravel::db::{self, col, values};
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use super::{LEASE, Payment, Settled, backoff, refund_pending, refunded, settle_and_issue};
use crate::Money;
use crate::database::clock;
use crate::models::{HoldStatus, Order, Refund, hold, order, refund};

const WEBHOOKS: &str = "ticketing_webhook_events";

/// A payment event, as every gateway's webhooks come to it. More may come, so a `match` on one
/// needs a `_` arm, as on the package's other enums:
///
/// ```compile_fail
/// use laravel_ticketing::PaymentEvent;
///
/// fn kind(event: &PaymentEvent) -> &'static str {
///     match event {
///         PaymentEvent::Paid { .. } => "paid",
///         PaymentEvent::Expired { .. } => "expired",
///         PaymentEvent::Refunded { .. } => "refunded",
///         PaymentEvent::RefundFailed { .. } => "refund failed",
///     }
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PaymentEvent {
    /// The checkout session was paid. `order_id` is the order it was opened for, which finds
    /// the order when a crash kept the session's id from being stored, and `amount` what it
    /// charged: a payment of another amount than the order's total is left unsettled, with an
    /// error logged, so give it when the gateway says.
    Paid {
        session_id: String,
        payment_id: Option<String>,
        order_id: Option<i64>,
        amount: Option<Money>,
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
    /// A refund the gateway took has failed since, so its money went back to the merchant and
    /// not the buyer. `refund_id` is the gateway's id for it, as
    /// [`PaymentGateway::refund`](crate::PaymentGateway::refund) returned it.
    RefundFailed { refund_id: String },
}

/// A gateway's webhook, verified and read: its id, which is stored once for its gateway, and the
/// payment event, or `None` for one the package doesn't handle.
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
#[non_exhaustive]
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
///         amount: Some(laravel_ticketing::Money::of("98.00", "USD")?),
///     }),
/// })
/// .await?;
/// # Ok(()) }
/// ```
pub struct Webhooks;

impl Webhooks {
    /// Store the webhook under its gateway and id, once, then handle it: settle a paid order and
    /// issue its tickets, release an expired session's hold, or record a refund. A repeat of a
    /// stored webhook does nothing, and another gateway's event with the same id is its own. A
    /// webhook whose handling fails is kept, and the sweeper tries it again, so the gateway may be
    /// told it arrived.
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
        Ok(match handle(&webhook.gateway, &webhook.id).await? {
            None => Received::Duplicate,
            Some(Ok(())) => Received::Handled,
            Some(Err(error)) => Received::Deferred(error),
        })
    }
}

/// Handle a gateway's stored webhook under a lease: `None` when another server has it or it's
/// handled.
pub(crate) async fn handle(gateway: &str, id: &str) -> laravel::Result<Option<Result<(), String>>> {
    let row = db::table(WEBHOOKS).filter(col("gateway").eq(gateway) & col("id").eq(id));
    let claimed = row
        .clone()
        .filter(col("processed_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    if claimed == 0 {
        return Ok(None);
    }
    let (payload, attempts): (String, i64) = row
        .clone()
        .select(["payload", "attempts"])
        .first()
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("webhook `{id}` disappeared")))?;
    let outcome = match serde_json::from_str::<PaymentEvent>(&payload) {
        Ok(event) => process(&event).await,
        Err(error) => Err(error.into()),
    };
    match outcome {
        Ok(()) => {
            row.update(values! { processed_at: clock::now()?, locked_until: None::<Timestamp>, last_error: None::<String> })
                .await?;
            Ok(Some(Ok(())))
        }
        Err(error) => {
            tracing::warn!(webhook = id, gateway, %error, "A payment webhook couldn't be handled yet");
            row.update(values! { locked_until: clock::later(backoff(attempts))?, last_error: error.to_string() })
                .await?;
            Ok(Some(Err(error.to_string())))
        }
    }
}

/// The webhooks waiting to be handled again, by gateway and id, oldest first: those that failed,
/// and those whose receiver went down before it took them. A webhook just stored is its
/// receiver's.
pub(crate) async fn due_webhooks(limit: u64) -> laravel::Result<Vec<(String, String)>> {
    db::table(WEBHOOKS)
        .select(["gateway", "id"])
        .filter(col("processed_at").is_null())
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .filter(col("attempts").gt(0) | col("created_at").le(clock::later(-LEASE)?))
        .order_by("created_at")
        .limit(limit)
        .get()
        .await
}

/// Do what the event says. Boxed, as a debug build keeps room on the stack for each future a
/// future awaits: refunding a late payment of a bundle went past a thread's 2 MiB without it.
fn process(event: &PaymentEvent) -> Pin<Box<dyn Future<Output = laravel::Result<()>> + Send + '_>> {
    Box::pin(async move {
        match event {
            PaymentEvent::Paid {
                session_id,
                payment_id,
                order_id,
                amount,
            } => {
                let order = find_by_session(session_id, *order_id, amount.as_ref())
                    .await?
                    .ok_or_else(|| {
                        laravel::Error::msg(format!(
                            "no order has checkout session `{session_id}` yet"
                        ))
                    })?;
                if let Some(amount) = amount
                    && *amount != order.total
                {
                    tracing::error!(
                        order = order.id,
                        session = session_id,
                        %amount,
                        total = %order.total,
                        "A payment of another amount than its order's total was left unsettled"
                    );
                    return Ok(());
                }
                let payment = Payment {
                    gateway: order.gateway.clone(),
                    reference: payment_id.clone(),
                };
                match settle_and_issue(&order, &payment).await? {
                    Settled::Refund(order, _) => refund_pending(order.id).await?,
                    Settled::Elsewhere(order) => tracing::error!(
                        order = order.id,
                        session = session_id,
                        payment = payment_id.as_deref(),
                        paid_by = order.gateway_payment_id.as_deref(),
                        "An order paid for already was paid for again at its checkout session; refund one payment by hand"
                    ),
                    Settled::Paid(_) | Settled::Already(_) => {}
                }
                Ok(())
            }
            PaymentEvent::Expired {
                session_id,
                order_id,
            } => {
                let Some(order) = find_by_session(session_id, *order_id, None).await? else {
                    return Ok(());
                };
                db::transaction_with_attempts(5, async |_| {
                    hold::end_in_transaction(order.hold_id, HoldStatus::Released, None)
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
            PaymentEvent::RefundFailed { refund_id } => {
                let refund = Refund::first_where(Refund::gateway_refund_id.eq(refund_id))
                    .await?
                    .ok_or_else(|| {
                        laravel::Error::msg(format!(
                            "no refund has gateway refund `{refund_id}` yet"
                        ))
                    })?;
                db::transaction_with_attempts(5, async |_| refund::failed(&refund).await).await
            }
        }
    })
}

/// The order whose checkout session this is, by its stored id or else by the session's
/// reference, which then stores the id, unless the session paid `amount`, another than the
/// order's total, which leaves the order's session to its own.
async fn find_by_session(
    session_id: &str,
    order_id: Option<i64>,
    amount: Option<&Money>,
) -> laravel::Result<Option<Order>> {
    if let Some(order) = Order::first_where(Order::gateway_session_id.eq(session_id)).await? {
        return Ok(Some(order));
    }
    let Some(order) = order_id else {
        return Ok(None);
    };
    if let (Some(amount), Some(found)) = (amount, Order::find(order).await?)
        && *amount != found.total
    {
        return Ok(Some(found));
    }
    db::table(order::ORDERS)
        .filter(col("id").eq(order) & col("gateway_session_id").is_null())
        .update(values! { gateway_session_id: session_id })
        .await?;
    Order::first_where(Order::id.eq(order) & Order::gateway_session_id.eq(session_id)).await
}
