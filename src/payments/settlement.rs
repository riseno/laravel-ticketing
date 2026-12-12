use laravel::db::{self, col, values};

use super::{LEASE, OFFLINE, Payment, backoff, gateway};
use crate::database::stock::{self, Stock};
use crate::database::{clock, seats};
use crate::events::{OrderPaid, outbox};
use crate::models::{
    HoldRecord, HoldStatus, Order, OrderStatus, PromoCode, Refund, RefundStatus, TicketStatus,
    TicketType, WaitlistEntry, WaitlistStatus, hold, order, refund, ticket,
};
use crate::services::{pricing, waiting_room};
use crate::{Error, Money};

/// What settling a payment did.
#[derive(Debug, Clone)]
pub(crate) enum Settled {
    /// Paid now: issue its tickets.
    Paid(Order),
    /// Paid before, by this payment.
    Already(Order),
    /// Paid before, by another payment: the order's own, as the gateway may have taken a second
    /// for it.
    Elsewhere(Order),
    /// The payment came after its hold expired, and its stock was sold or it would pass a limit,
    /// as the refusal says: refund it.
    Refund(Order, Error),
}

/// Settle a payment for `order`, in the caller's transaction. The hold, then the order, are
/// locked first, as everything else that changes both locks them.
///
/// An active hold's stock moves from held to sold. A hold that already expired or was released
/// takes its stock again while there's enough and its buyer's limits and admission allow it, or
/// its order is marked for an automatic refund.
pub(crate) async fn settle(order: Order, payment: &Payment) -> laravel::Result<Settled> {
    hold::lock(order.hold_id).await?;
    order::lock(order.id).await?;
    let order = Order::find_or_fail(order.id).await?;
    let from = order.status;
    if matches!(
        from,
        OrderStatus::Paid | OrderStatus::Refunding | OrderStatus::Refunded
    ) {
        let same =
            order.gateway == payment.gateway && order.gateway_payment_id == payment.reference;
        return Ok(if same {
            Settled::Already(order)
        } else {
            Settled::Elsewhere(order)
        });
    }
    let hold = HoldRecord::find_or_fail(order.hold_id).await?;
    // Every part of the hold, one per ticket type for a bundle's, is paid for together...
    let parts = hold.parts().await?;
    let ticket_types = hold::ticket_types(&parts).await?;
    let late = match hold.status {
        HoldStatus::Active => {
            for (part, ticket_type) in parts.iter().zip(&ticket_types) {
                Stock::of(ticket_type).convert(part.quantity).await?;
                if ticket_type.seated {
                    seats::sell(part.id).await?;
                }
            }
            false
        }
        HoldStatus::Paid => return Ok(Settled::Already(order)),
        HoldStatus::Expired | HoldStatus::Released => {
            // In a transaction of its own, so a refusal takes nothing back, and boxed...
            let retaken =
                db::transaction(async |_| Box::pin(retake(&parts, &ticket_types)).await).await;
            if let Err(error) = retaken {
                let Some(refusal) = Error::from_laravel(&error) else {
                    return Err(error);
                };
                db::table(order::ORDERS)
                    .filter(col("id").eq(order.id) & col("status").eq(from))
                    .update(values! {
                        status: OrderStatus::Refunding,
                        refund_reason: "payment_after_expiry",
                        gateway: &payment.gateway,
                        gateway_payment_id: payment.reference.as_deref(),
                        updated_at: clock::now()?,
                    })
                    .await?;
                refund::create(
                    &order,
                    refund::left(&order).await?,
                    0,
                    "payment_after_expiry",
                    RefundStatus::Pending,
                )
                .await?;
                return Ok(Settled::Refund(
                    Order::find_or_fail(order.id).await?,
                    refusal,
                ));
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
    for part in &parts {
        hold::transition(part.id, hold.status, HoldStatus::Paid).await?;
    }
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
        subtotal: order.subtotal,
        discount: order.discount,
        tax: order.tax,
        fees: order.fees,
        total: order.total,
        late,
    })
    .await?;
    Ok(Settled::Paid(Order::find_or_fail(order.id).await?))
}

/// Take again what a hold's parts had, for a payment that came after the hold ended, as a hold
/// would now: their stock, and their seats unless someone has held them since, then their counts
/// against the buyer's limits and admission. Fails with the first refusal, for the caller to roll
/// back.
async fn retake(parts: &[HoldRecord], ticket_types: &[TicketType]) -> laravel::Result<()> {
    for (part, ticket_type) in parts.iter().zip(ticket_types) {
        let sold = Stock::of(ticket_type).sell(part.quantity).await?
            && (!ticket_type.seated || seats::resell(part.id, part.quantity).await?);
        if !sold {
            return Err(Error::SoldOut {
                ticket_type: ticket_type.name.clone(),
                requested: part.quantity,
                available: 0,
            }
            .into());
        }
        // The admission before the counts, as every transaction takes them, though a limit the
        // payment would pass is its refusal first...
        let admitted = match part.admission_id {
            Some(admission) => waiting_room::recount(admission, part.quantity).await?,
            None => Ok(()),
        };
        if let Some(user) = part.user_id
            && let Err(over) = stock::count_purchase(ticket_type, user, part.quantity).await?
        {
            return Err(hold::over_limit(ticket_type, over).await?.into());
        }
        admitted?;
    }
    Ok(())
}

/// Settle the payment and issue the tickets in one transaction of their own.
pub(crate) async fn settle_and_issue(order: &Order, payment: &Payment) -> laravel::Result<Settled> {
    db::transaction_with_attempts(5, async |_| {
        // Boxed, as a debug build keeps room on the stack for each future a future awaits...
        let settled = Box::pin(settle(order.clone(), payment)).await?;
        if let Settled::Paid(order) = &settled {
            ticket::issue(order).await?;
        }
        Ok(settled)
    })
    .await
}

/// Record what the gateway says it has refunded of `order`'s payment in all, `None` for all of
/// it, in the caller's transaction: a refund made in its dashboard. What's beyond the order's own
/// refunds is recorded as a refund of money, and a payment refunded in full voids the tickets
/// left. Comparing totals makes a repeated or out-of-order webhook do nothing.
pub(crate) async fn refunded(
    order: &Order,
    amount_refunded: Option<&Money>,
) -> laravel::Result<()> {
    order::lock(order.id).await?;
    let order = Order::find_or_fail(order.id).await?;
    if matches!(order.status, OrderStatus::Pending | OrderStatus::Expired) {
        return Err(laravel::Error::msg(format!(
            "order {} is {} and not paid yet, so its refund waits",
            order.id,
            order.status.as_str()
        )));
    }
    let total = order.total.amount;
    let in_all = amount_refunded.map_or(total, |amount| amount.amount.min(total));
    let extra = in_all - order.refunded.amount;
    if extra <= 0 {
        return Ok(());
    }
    let full = in_all >= total;
    let paid = order.status == OrderStatus::Paid;
    let voided = if full && paid {
        db::table(ticket::TICKETS)
            .filter(col("order_id").eq(order.id) & col("status").eq(TicketStatus::Valid))
            .count()
            .await?
    } else {
        0
    };
    let left = refund::left(&order).await?;
    let refund = refund::create(
        &order,
        pricing::proportion(left, order.total.currency, extra),
        voided as usize,
        "gateway",
        RefundStatus::Refunded,
    )
    .await?;
    if full {
        // Nothing more can be refunded, so the order's own refunds still waiting are done too...
        for pending in Refund::query()
            .filter(Refund::order_id.eq(order.id) & Refund::status.eq(RefundStatus::Pending))
            .get()
            .await?
        {
            refund::complete(&pending, None).await?;
        }
    }
    if full && paid {
        // The money's back, so a ticket used at the door is void too, though its seat stays sold...
        db::table(ticket::TICKETS)
            .filter(col("order_id").eq(order.id) & col("status").eq(TicketStatus::Valid))
            .filter(col("checked_in_at").is_not_null())
            .update(values! { status: TicketStatus::Refunded, refund_id: refund.id, updated_at: clock::now()? })
            .await?;
        let tickets = order.returnable(None, "refunded").await?;
        order
            .give_back(&tickets, true, TicketStatus::Refunded, Some(refund.id))
            .await?;
        order.returned("gateway").await?;
    }
    refund::issued(&refund).await?;
    refund::finish(order.id).await
}

/// Send a pending refund to its gateway under a lease, and record it. A gateway that fails is
/// tried again by the sweeper, after a back-off, with the same idempotency key. Says whether
/// this call sent it.
pub(crate) async fn refund(id: i64) -> laravel::Result<bool> {
    let claimed = db::table(refund::REFUNDS)
        .filter(col("id").eq(id) & col("status").eq(RefundStatus::Pending))
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .update(values! { locked_until: clock::later(LEASE)?, attempts: col("attempts") + 1 })
        .await?;
    if claimed == 0 {
        return Ok(false);
    }
    let refund = Refund::find_or_fail(id).await?;
    let order = Order::find_or_fail(refund.order_id).await?;
    let sent = if order.gateway == OFFLINE || refund.amount.amount == 0 {
        Ok(None)
    } else {
        let key = format!("ticketing-refund-{id}");
        gateway()
            .await?
            .refund(&order, &refund.amount, &key)
            .await
            .map(Some)
    };
    match sent {
        Ok(refund_id) => {
            db::transaction_with_attempts(5, async |_| {
                refund::complete(&refund, refund_id.as_deref()).await
            })
            .await
        }
        Err(error) => {
            tracing::warn!(refund = id, %error, "A refund couldn't be sent to the gateway yet");
            db::table(refund::REFUNDS)
                .filter(col("id").eq(id) & col("status").eq(RefundStatus::Pending))
                .update(values! { locked_until: clock::later(backoff(refund.attempts))?, last_error: error.to_string() })
                .await?;
            Ok(false)
        }
    }
}

/// Send the order's pending refunds, such as a late payment's.
pub(crate) async fn refund_pending(order: i64) -> laravel::Result<()> {
    let pending = db::table(refund::REFUNDS)
        .filter(col("order_id").eq(order) & col("status").eq(RefundStatus::Pending))
        .pluck("id")
        .await?;
    for id in pending {
        refund(id).await?;
    }
    Ok(())
}

/// The pending refunds waiting to be sent to their gateway again.
pub(crate) async fn due_refunds(limit: u64) -> laravel::Result<Vec<i64>> {
    db::table(refund::REFUNDS)
        .filter(col("status").eq(RefundStatus::Pending))
        .filter(col("locked_until").is_null() | col("locked_until").le(clock::now()?))
        .order_by("id")
        .limit(limit)
        .pluck("id")
        .await
}
