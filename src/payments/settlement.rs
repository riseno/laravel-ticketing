use laravel::db::{self, col, values};
use laravel::time::Timestamp;

use super::{LEASE, OFFLINE, Payment, backoff, gateway};
use crate::database::clock;
use crate::database::stock::{self, Stock};
use crate::events::{OrderPaid, OrderRefunded, outbox};
use crate::models::{
    HoldRecord, HoldStatus, Order, OrderStatus, PromoCode, TicketStatus, TicketType, WaitlistEntry,
    WaitlistStatus, hold, order, ticket,
};

/// What settling a payment did.
#[derive(Debug, Clone)]
pub(crate) enum Settled {
    /// Paid now: issue its tickets.
    Paid(Order),
    /// Paid before.
    Already(Order),
    /// The payment came after its hold expired and its stock was sold: refund it.
    Refund(Order),
}

/// Settle a payment for `order`, in the caller's transaction. The hold, then the order, are
/// locked first, as everything else that changes both locks them.
///
/// An active hold's stock moves from held to sold. A hold that already expired or was released
/// takes its stock again while there's enough, or its order is marked for an automatic refund.
pub(crate) async fn settle(order: Order, payment: &Payment) -> laravel::Result<Settled> {
    hold::lock(order.hold_id).await?;
    order::lock(order.id).await?;
    let order = Order::find_or_fail(order.id).await?;
    let from = order.status;
    if matches!(
        from,
        OrderStatus::Paid | OrderStatus::Refunding | OrderStatus::Refunded
    ) {
        return Ok(Settled::Already(order));
    }
    let hold = HoldRecord::find_or_fail(order.hold_id).await?;
    let ticket_type = TicketType::find_or_fail(hold.ticket_type_id).await?;
    let stock = Stock::of(&ticket_type);
    let late = match hold.status {
        HoldStatus::Active => {
            stock.convert(hold.quantity).await?;
            false
        }
        HoldStatus::Paid => return Ok(Settled::Already(order)),
        HoldStatus::Expired | HoldStatus::Released => {
            if stock.sell(hold.quantity).await?.is_err() {
                db::table(order::ORDERS)
                    .filter(col("id").eq(order.id) & col("status").eq(from))
                    .update(values! {
                        status: OrderStatus::Refunding,
                        refund_reason: "payment_after_expiry",
                        gateway_payment_id: payment.reference.as_deref(),
                        updated_at: clock::now()?,
                    })
                    .await?;
                return Ok(Settled::Refund(Order::find_or_fail(order.id).await?));
            }
            if let Some(user) = hold.user_id {
                // They paid, so they keep them, past their limit if need be...
                let _ = stock::count_purchase(ticket_type.id, user, hold.quantity, None).await?;
            }
            if from != OrderStatus::Pending
                && let Some(code) = order.promo_code_id
                && PromoCode::reclaim(code).await? == 0
            {
                tracing::warn!(
                    order = order.id,
                    "A late payment kept a promo code past its limit"
                );
            }
            true
        }
    };
    hold::transition(hold.id, hold.status, HoldStatus::Paid).await?;
    db::table(order::ORDERS)
        .filter(col("id").eq(order.id) & col("status").eq(from))
        .update(values! {
            status: OrderStatus::Paid,
            gateway: &payment.gateway,
            gateway_payment_id: payment.reference.as_deref(),
            paid_at: clock::now()?,
            updated_at: clock::now()?,
        })
        .await?;
    if let Some(entry) = hold.waitlist_entry_id {
        WaitlistEntry::transition(entry, WaitlistStatus::Offered, WaitlistStatus::Converted)
            .await?;
        WaitlistEntry::transition(entry, WaitlistStatus::Expired, WaitlistStatus::Converted)
            .await?;
    }
    outbox::record(&OrderPaid {
        id: outbox::id(),
        order_id: order.id,
        user_id: order.user_id,
        total: order.total.clone(),
        late,
    })
    .await?;
    Ok(Settled::Paid(Order::find_or_fail(order.id).await?))
}

/// Settle the payment and issue the tickets in one transaction of their own.
pub(crate) async fn settle_and_issue(order: &Order, payment: &Payment) -> laravel::Result<Settled> {
    db::transaction_with_attempts(5, async |_| {
        let settled = settle(order.clone(), payment).await?;
        if let Settled::Paid(order) = &settled {
            ticket::issue(order).await?;
        }
        Ok(settled)
    })
    .await
}

/// Record that `order` was refunded at its gateway, in the caller's transaction. An order still
/// paid, refunded in the gateway's dashboard, has its tickets voided and stock put back too.
pub(crate) async fn refunded(
    order: &Order,
    refund_id: Option<&str>,
    reason: &str,
) -> laravel::Result<()> {
    order::lock(order.id).await?;
    let order = Order::find_or_fail(order.id).await?;
    match order.status {
        OrderStatus::Refunded => return Ok(()),
        OrderStatus::Refunding => {}
        OrderStatus::Paid => {
            db::table(crate::models::ticket::TICKETS)
                .filter(col("order_id").eq(order.id) & col("status").eq(TicketStatus::Valid))
                .update(values! { status: TicketStatus::Refunded, updated_at: clock::now()? })
                .await?;
            order.give_back().await?;
        }
        status => {
            return Err(laravel::Error::msg(format!(
                "order {} is {} and not paid yet, so its refund waits",
                order.id,
                status.as_str()
            )));
        }
    }
    let reason = order
        .refund_reason
        .clone()
        .unwrap_or_else(|| reason.to_owned());
    db::table(order::ORDERS)
        .filter(col("id").eq(order.id) & col("status").eq(order.status))
        .update(values! {
            status: OrderStatus::Refunded,
            refund_reason: &reason,
            gateway_refund_id: refund_id,
            refunded_at: clock::now()?,
            locked_until: None::<Timestamp>,
            last_error: None::<String>,
            updated_at: clock::now()?,
        })
        .await?;
    outbox::record(&OrderRefunded {
        id: outbox::id(),
        order_id: order.id,
        user_id: order.user_id,
        amount: order.total.clone(),
        reason,
    })
    .await
}

/// Send a refunding order's refund to its gateway under a lease, and record it. A gateway that
/// fails is tried again by the sweeper, after a back-off, with the same idempotency key.
pub(crate) async fn refund(id: i64) -> laravel::Result<bool> {
    let claimed = db::table(order::ORDERS)
        .filter(col("id").eq(id) & col("status").eq(OrderStatus::Refunding))
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    if claimed == 0 {
        return Ok(false);
    }
    let order = Order::find_or_fail(id).await?;
    let sent = if order.gateway == OFFLINE || order.total.amount == 0 {
        Ok(None)
    } else {
        let key = format!("ticketing-order-{id}-refund");
        gateway().await?.refund(&order, &key).await.map(Some)
    };
    match sent {
        Ok(refund_id) => {
            db::transaction_with_attempts(5, async |_| {
                refunded(&order, refund_id.as_deref(), "requested").await
            })
            .await?;
            Ok(true)
        }
        Err(error) => {
            tracing::warn!(order = id, %error, "A refund couldn't be sent to the gateway yet");
            db::table(order::ORDERS)
                .filter(col("id").eq(id))
                .update(values! { locked_until: clock::later(backoff(order.attempts))?, last_error: error.to_string() })
                .await?;
            Ok(false)
        }
    }
}

/// The refunding orders waiting to be sent to their gateway again.
pub(crate) async fn due_refunds(limit: u64) -> laravel::Result<Vec<i64>> {
    db::table(order::ORDERS)
        .filter(col("status").eq(OrderStatus::Refunding))
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .order_by("id")
        .limit(limit)
        .pluck("id")
        .await
}
