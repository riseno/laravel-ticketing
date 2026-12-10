use laravel::db::{self, col, values};
use laravel::model::{HasMany, model};
use laravel::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::database::clock;
use crate::database::stock::{self, Stock};
use crate::events::{OrderCancelled, outbox};
use crate::{Error, HoldRecord, Money, Ticket, TicketStatus, TicketType, Waitlist, payments};

pub(crate) const ORDERS: &str = "ticketing_orders";

/// Where an order is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
pub enum OrderStatus {
    /// Waiting for the buyer to pay.
    Pending,
    /// Paid for, with its tickets issued.
    Paid,
    /// Its hold ran out, or its checkout session did, before it was paid.
    Expired,
    /// Its hold was released before it was paid, or it was cancelled after.
    Cancelled,
    /// Its tickets are void, and its refund is on its way to the gateway.
    Refunding,
    /// Refunded, with its stock back on sale.
    Refunded,
}

/// What a buyer pays for: a hold's tickets, priced, discounted, and sent to a payment gateway.
///
/// ```no_run
/// use laravel_ticketing::Order;
///
/// # async fn example(id: i64) -> laravel::Result<()> {
/// let order = Order::find_or_fail(id).await?;
/// let tickets = order.tickets().get().await?;
/// order.refund().await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_orders")]
pub struct Order {
    pub id: i64,
    pub hold_id: i64,
    pub event_id: i64,
    pub ticket_type_id: i64,
    pub user_id: Option<i64>,
    pub email: Option<String>,
    pub quantity: i64,
    #[embed]
    pub subtotal: Money,
    #[embed]
    pub discount: Money,
    /// What the buyer pays.
    #[embed]
    pub total: Money,
    pub promo_code_id: Option<i64>,
    pub status: OrderStatus,
    /// The gateway's name, such as `stripe`, or `offline` for a payment taken elsewhere.
    pub gateway: String,
    #[serde(skip)]
    pub gateway_session_id: Option<String>,
    #[serde(skip)]
    pub gateway_payment_id: Option<String>,
    /// Where the buyer pays.
    pub checkout_url: Option<String>,
    /// Why the order was refunded: `requested`, `payment_after_expiry` or `gateway`.
    pub refund_reason: Option<String>,
    #[serde(skip)]
    pub gateway_refund_id: Option<String>,
    /// How many times the refund was sent to the gateway.
    #[default]
    pub attempts: i64,
    #[serde(skip)]
    pub locked_until: Option<Timestamp>,
    /// The gateway's last refusal, while a refund is retried.
    pub last_error: Option<String>,
    pub paid_at: Option<Timestamp>,
    pub refunded_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[has_many]
    pub tickets: HasMany<Ticket>,
}

impl Order {
    /// Refund the order: void its tickets, put its stock back on sale and offer it to the
    /// waitlist, then send the refund to its gateway. A gateway that fails is tried again by the
    /// sweeper, with the same idempotency key. Returns the order as it is afterwards.
    ///
    /// ```no_run
    /// use laravel_ticketing::OrderStatus;
    ///
    /// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
    /// let order = order.refund().await?;
    /// assert!(matches!(order.status, OrderStatus::Refunding | OrderStatus::Refunded));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::OrderNotPaid`] for an order that isn't paid, with
    /// [`Error::TicketsUsed`] when one of its tickets was checked in, or when the database can't
    /// be written.
    pub async fn refund(&self) -> laravel::Result<Self> {
        let id = self.id;
        db::transaction_with_attempts(5, async |_| {
            self.void("refunded", TicketStatus::Refunded).await?;
            db::table(ORDERS)
                .filter(col("id").eq(id) & col("status").eq(OrderStatus::Paid))
                .update(values! {
                    status: OrderStatus::Refunding,
                    refund_reason: "requested",
                    updated_at: clock::now()?,
                })
                .await
        })
        .await?;
        payments::refund(id).await?;
        Self::find_or_fail(id).await
    }

    /// Cancel a paid order without refunding it, as for a comp or a refund made by hand: void
    /// its tickets, put its stock back on sale and offer it to the waitlist.
    ///
    /// ```no_run
    /// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
    /// let order = order.cancel().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::OrderNotPaid`] for an order that isn't paid, with
    /// [`Error::TicketsUsed`] when one of its tickets was checked in, or when the database can't
    /// be written.
    pub async fn cancel(&self) -> laravel::Result<Self> {
        let id = self.id;
        db::transaction_with_attempts(5, async |_| {
            self.void("cancelled", TicketStatus::Cancelled).await?;
            db::table(ORDERS)
                .filter(col("id").eq(id) & col("status").eq(OrderStatus::Paid))
                .update(values! { status: OrderStatus::Cancelled, updated_at: clock::now()? })
                .await?;
            outbox::record(&OrderCancelled {
                id: outbox::id(),
                order_id: id,
                user_id: self.user_id,
            })
            .await
        })
        .await?;
        Self::find_or_fail(id).await
    }

    /// In the caller's transaction: check the order is paid and its tickets unused, void them,
    /// and put the stock back.
    async fn void(&self, action: &'static str, to: TicketStatus) -> laravel::Result<()> {
        lock(self.id).await?;
        let order = Self::find_or_fail(self.id).await?;
        if order.status != OrderStatus::Paid {
            return Err(Error::OrderNotPaid {
                order: order.id,
                status: order.status.as_str().to_owned(),
                action,
            }
            .into());
        }
        let tickets = db::table(crate::models::ticket::TICKETS)
            .filter(col("order_id").eq(order.id) & col("status").eq(TicketStatus::Valid));
        let valid = tickets.count().await?;
        let voided = tickets
            .filter(col("checked_in_at").is_null())
            .update(values! { status: to, updated_at: clock::now()? })
            .await?;
        if voided < valid {
            return Err(Error::TicketsUsed {
                order: order.id,
                action,
            }
            .into());
        }
        order.give_back().await
    }

    /// Put the order's stock back on sale, uncount it from the buyer's limit, and offer it to
    /// the waitlist, in the caller's transaction.
    pub(crate) async fn give_back(&self) -> laravel::Result<()> {
        let ticket_type = TicketType::find_or_fail(self.ticket_type_id).await?;
        Stock::of(&ticket_type).restock(self.quantity).await?;
        if let Some(user) = self.user_id {
            stock::uncount_purchase(ticket_type.id, user, self.quantity).await?;
        }
        Waitlist::offer(&ticket_type).await?;
        Ok(())
    }

    /// Move the order from `from` to `to`, unless it's moved on already.
    pub(crate) async fn transition(
        &self,
        from: OrderStatus,
        to: OrderStatus,
    ) -> laravel::Result<bool> {
        Ok(db::table(ORDERS)
            .filter(col("id").eq(self.id) & col("status").eq(from))
            .update(values! { status: to, updated_at: clock::now()? })
            .await?
            > 0)
    }

    /// The hold's order, created pending at its subtotal when it has none, for a payment taken
    /// outside checkout.
    pub(crate) async fn for_hold(hold: &HoldRecord, gateway: &str) -> laravel::Result<Self> {
        if let Some(order) = Self::first_where(Self::hold_id.eq(hold.id)).await? {
            return Ok(order);
        }
        let subtotal = hold.subtotal();
        create(
            hold,
            None,
            &subtotal,
            &subtotal.with_amount(0),
            None,
            gateway,
        )
        .await
    }
}

impl OrderStatus {
    /// The status as the database stores it.
    ///
    /// ```
    /// assert_eq!(laravel_ticketing::OrderStatus::Refunding.as_str(), "refunding");
    /// ```
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Paid => "paid",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Refunding => "refunding",
            Self::Refunded => "refunded",
        }
    }
}

/// Insert a pending order for `hold`, in the caller's transaction.
pub(crate) async fn create(
    hold: &HoldRecord,
    email: Option<&str>,
    subtotal: &Money,
    discount: &Money,
    promo_code: Option<i64>,
    gateway: &str,
) -> laravel::Result<Order> {
    let total = subtotal.with_amount(subtotal.amount - discount.amount);
    let now = clock::now()?;
    let id = db::table(ORDERS)
        .insert_get_id(
            values! {
                hold_id: hold.id,
                event_id: hold.event_id,
                ticket_type_id: hold.ticket_type_id,
                user_id: hold.user_id,
                email: email,
                quantity: hold.quantity,
                subtotal_amount: subtotal.amount,
                subtotal_currency: &subtotal.currency,
                discount_amount: discount.amount,
                discount_currency: &discount.currency,
                total_amount: total.amount,
                total_currency: &total.currency,
                promo_code_id: promo_code,
                status: OrderStatus::Pending,
                gateway: gateway,
                created_at: now.clone(),
                updated_at: now,
            },
            "id",
        )
        .await?;
    Order::find_or_fail(id).await
}

/// Lock the order's row until the transaction ends. Holds are locked before their orders.
pub(crate) async fn lock(id: i64) -> laravel::Result<()> {
    db::table(ORDERS)
        .filter(col("id").eq(id))
        .update(values! { attempts: col("attempts") })
        .await?;
    Ok(())
}
