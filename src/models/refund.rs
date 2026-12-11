use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, HasMany, model};
use laravel::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::database::clock;
use crate::events::{OrderRefunded, RefundFailed, RefundIssued, outbox};
use crate::models::order::{self, ORDERS};
use crate::models::ticket::TICKETS;
use crate::services::pricing::{self, Share};
use crate::{Error, Money, Order, OrderStatus, Ticket, TicketStatus, payments};

pub(crate) const REFUNDS: &str = "ticketing_refunds";

/// Where a refund is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RefundStatus {
    /// Its tickets are void and their stock back on sale, and its money is on its way to the
    /// gateway, which the sweeper retries.
    Pending,
    /// The gateway took it, or it needed none.
    Refunded,
    /// The gateway took it, then couldn't pay it back, as when the buyer's card was closed, so
    /// the money went back to the merchant: [`RefundFailed`] says so, and the buyer is to be paid
    /// another way. Its amount no longer counts in the order's `refunded`.
    Failed,
}

/// Some or all of an order given back: its tickets voided and their stock back on sale, then its
/// amount refunded at the gateway. [`Order::refund`] and [`Ticket::refund`] make one, and a
/// refund made in the gateway's dashboard is recorded as one.
///
/// ```no_run
/// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
/// for refund in order.refunds().get().await? {
///     println!("{} back for {} tickets: {:?}", refund.amount, refund.quantity, refund.status);
/// }
/// # Ok(()) }
/// ```
#[model(table = "ticketing_refunds")]
#[non_exhaustive]
pub struct Refund {
    pub id: i64,
    pub order_id: i64,
    /// What goes back to the buyer, in the columns `amount` and `currency`.
    #[embed(prefix = "")]
    pub amount: Money,
    /// The tax in `amount`.
    #[embed]
    pub tax: Money,
    /// The booking fees in `amount`.
    #[embed]
    pub fees: Money,
    /// How many tickets it voided, none for a refund of money only.
    pub quantity: i64,
    /// `requested`, `payment_after_expiry`, or `gateway` for one made in the gateway's dashboard.
    pub reason: String,
    pub status: RefundStatus,
    #[serde(skip)]
    pub gateway_refund_id: Option<String>,
    /// How many times it was sent to the gateway.
    #[default]
    pub attempts: i64,
    #[serde(skip)]
    pub locked_until: Option<Timestamp>,
    /// The gateway's last refusal, while it's retried.
    pub last_error: Option<String>,
    pub refunded_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub order: BelongsTo<Order>,
    /// The tickets it voided.
    #[has_many]
    pub tickets: HasMany<Ticket>,
}

/// A refund being made: [`Order::refund`] and [`Ticket::refund`] start it, and awaiting it voids
/// the tickets, puts their stock back on sale and offers it to the waitlist, all in one
/// transaction, then sends the amount to the gateway.
///
/// Without [`tickets`](Self::tickets) or [`amount`](Self::amount), it refunds everything left of
/// the order. An order is never refunded more than it paid, and a ticket is refunded once, on any
/// number of servers.
///
/// ```no_run
/// use laravel_ticketing::Money;
///
/// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
/// let tickets = order.tickets().get().await?;
/// let refund = order.refund().tickets(&tickets[..2]).await?;
/// let goodwill = order.refund().amount(Money::of("10.00", "USD")?).await?;
/// # Ok(()) }
/// ```
#[must_use = "a refund does nothing until it's awaited"]
pub struct RefundRequest {
    order: i64,
    tickets: Option<Vec<i64>>,
    amount: Option<Money>,
}

impl RefundRequest {
    pub(crate) const fn new(order: i64, tickets: Option<Vec<i64>>) -> Self {
        Self {
            order,
            tickets,
            amount: None,
        }
    }

    /// Refund only these tickets of the order, each at its share of the order's lines: each line
    /// split across the tickets it's for, as each was priced, so the shares of every ticket add
    /// up to the total, discount, tax and fees included, but the fees that aren't refundable. A
    /// ticket of a bundle is refunded with the other tickets of its bundle.
    ///
    /// ```no_run
    /// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
    /// let tickets = order.tickets().get().await?;
    /// let refund = order.refund().tickets(&tickets[..1]).await?;
    /// # Ok(()) }
    /// ```
    pub fn tickets<'t>(mut self, tickets: impl IntoIterator<Item = &'t Ticket>) -> Self {
        let mut ids: Vec<i64> = tickets.into_iter().map(|ticket| ticket.id).collect();
        ids.sort_unstable();
        ids.dedup();
        self.tickets = Some(ids);
        self
    }

    /// Refund this amount: money only, with the tickets kept, or, with
    /// [`tickets`](Self::tickets), in place of their share, such as less a fee. Money only may also
    /// be given back of an order whose tickets were all refunded, such as the fees they kept.
    ///
    /// ```no_run
    /// use laravel_ticketing::Money;
    ///
    /// # async fn example(order: laravel_ticketing::Order, ticket: laravel_ticketing::Ticket) -> laravel::Result<()> {
    /// let goodwill = order.refund().amount(Money::of("10.00", "USD")?).await?;
    /// let less_a_fee = ticket.refund().amount(Money::of("44.00", "USD")?).await?;
    /// # Ok(()) }
    /// ```
    pub fn amount(mut self, amount: Money) -> Self {
        self.amount = Some(amount);
        self
    }

    async fn run(self) -> laravel::Result<Refund> {
        let refund = db::transaction_with_attempts(5, async |_| self.make().await).await?;
        payments::refund(refund.id).await?;
        Refund::find_or_fail(refund.id).await
    }

    /// Make the refund in the caller's transaction, the order's row locked first.
    async fn make(&self) -> laravel::Result<Refund> {
        // Money alone may also be given back of an order whose tickets were all refunded, such
        // as the fees a refund of them kept...
        let refunded = [OrderStatus::Refunding, OrderStatus::Refunded];
        let money = self.tickets.is_none() && self.amount.is_some();
        let order =
            order::paid_or(self.order, "refunded", if money { &refunded } else { &[] }).await?;
        let invalid = |message: &str| Error::InvalidRefund {
            order: order.id,
            message: message.to_owned(),
        };
        if self.tickets.as_ref().is_some_and(Vec::is_empty) {
            return Err(invalid("name at least one ticket, or refund an amount").into());
        }
        // Neither tickets nor an amount is everything left; an amount alone is money only...
        let everything = self.tickets.is_none() && self.amount.is_none();
        let named = match &self.tickets {
            Some(ids) if order.bundle_id.is_some() => Some(with_their_bundles(&order, ids).await?),
            named => named.clone(),
        };
        let tickets = if named.is_some() || everything {
            order.returnable(named.as_deref(), "refunded").await?
        } else {
            Vec::new()
        };
        let left = left(&order).await?;
        let refundable = order.total.subtract(order.refunded)?;
        let back = match &self.amount {
            Some(amount) if amount.currency != order.total.currency => {
                return Err(invalid(&format!(
                    "the amount must be in its currency, {}",
                    order.total.currency
                ))
                .into());
            }
            Some(amount) if amount.amount < 0 || (amount.amount == 0 && tickets.is_empty()) => {
                return Err(invalid("the amount must be more than nothing").into());
            }
            Some(amount) if amount.amount > refundable.amount => {
                return Err(Error::RefundTooLarge {
                    order: order.id,
                    requested: *amount,
                    refundable,
                }
                .into());
            }
            Some(amount) => pricing::proportion(left, order.total.currency, amount.amount),
            None => given_back(&order, &tickets, everything, left).await?,
        };
        let refund = create(
            &order,
            back,
            tickets.len(),
            "requested",
            RefundStatus::Pending,
        )
        .await?;
        if (everything || !tickets.is_empty())
            && order
                .give_back(
                    &tickets,
                    everything,
                    TicketStatus::Refunded,
                    Some(refund.id),
                )
                .await?
        {
            order.returned("requested").await?;
        }
        Ok(refund)
    }
}

impl IntoFuture for RefundRequest {
    type Output = laravel::Result<Refund>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

/// What's left to give back of `order`, read in the caller's transaction with the order locked:
/// its total less what its refunds gave back, and of that, the tax and the fees they didn't.
pub(crate) async fn left(order: &Order) -> laravel::Result<Share> {
    let given = Refund::query()
        .filter(Refund::order_id.eq(order.id) & Refund::status.ne(RefundStatus::Failed))
        .get()
        .await?;
    let sum = |part: fn(&Refund) -> i64| given.iter().map(part).sum::<i64>();
    Ok(Share {
        amount: order.total.amount - order.refunded.amount,
        tax: (order.tax.amount - sum(|refund| refund.tax.amount)).max(0),
        fees: (order.fees.amount - sum(|refund| refund.fees.amount)).max(0),
    })
}

/// Insert a refund of `back` from `order`, in the caller's transaction, and count it in the
/// order's `refunded`, by an update that refuses to pass what the order paid.
pub(crate) async fn create(
    order: &Order,
    back: Share,
    quantity: usize,
    reason: &str,
    status: RefundStatus,
) -> laravel::Result<Refund> {
    let amount = back.amount;
    // Nothing to count for nothing, and MySQL reports an update that changes no value as none...
    let counted = amount == 0
        || db::table(ORDERS)
            .filter(col("id").eq(order.id))
            .filter(db::raw!("total_amount - refunded_amount >= {amount}"))
            .increment("refunded_amount", amount)
            .await?
            > 0;
    if !counted {
        let order = Order::find_or_fail(order.id).await?;
        return Err(Error::RefundTooLarge {
            order: order.id,
            requested: Money {
                amount,
                ..order.total
            },
            refundable: order.total.subtract(order.refunded)?,
        }
        .into());
    }
    let now = clock::now()?;
    let refunded_at = if status == RefundStatus::Refunded {
        now.clone()
    } else {
        db::raw!("NULL")
    };
    let id = db::table(REFUNDS)
        .insert_get_id(
            values! {
                order_id: order.id,
                amount: amount,
                currency: &order.total.currency,
                tax_amount: back.tax,
                tax_currency: &order.total.currency,
                fees_amount: back.fees,
                fees_currency: &order.total.currency,
                quantity: i64::try_from(quantity).unwrap_or(i64::MAX),
                reason: reason,
                status: status,
                refunded_at: refunded_at,
                created_at: now.clone(),
                updated_at: now,
            },
            "id",
        )
        .await?;
    Refund::find_or_fail(id).await
}

/// Mark the refund done, in the caller's transaction: record [`RefundIssued`], and finish its
/// order when it was the last. Says whether this call did it, as a webhook or another server may
/// have.
pub(crate) async fn complete(
    refund: &Refund,
    gateway_refund_id: Option<&str>,
) -> laravel::Result<bool> {
    order::lock(refund.order_id).await?;
    let done = db::table(REFUNDS)
        .filter(col("id").eq(refund.id) & col("status").eq(RefundStatus::Pending))
        .update(values! {
            status: RefundStatus::Refunded,
            gateway_refund_id: gateway_refund_id,
            refunded_at: clock::now()?,
            locked_until: None::<Timestamp>,
            last_error: None::<String>,
            updated_at: clock::now()?,
        })
        .await?;
    if done == 0 {
        return Ok(false);
    }
    issued(refund).await?;
    finish(refund.order_id).await?;
    Ok(true)
}

/// Record that the gateway couldn't pay back a refund it took, in the caller's transaction: it's
/// [`RefundStatus::Failed`], its amount comes off the order's `refunded`, and [`RefundFailed`]
/// tells the application. A repeat does nothing.
pub(crate) async fn failed(refund: &Refund) -> laravel::Result<()> {
    order::lock(refund.order_id).await?;
    let marked = db::table(REFUNDS)
        .filter(col("id").eq(refund.id) & col("status").eq(RefundStatus::Refunded))
        .update(values! {
            status: RefundStatus::Failed,
            last_error: "the gateway couldn't pay it back; pay the buyer another way",
            updated_at: clock::now()?,
        })
        .await?;
    if marked == 0 {
        return Ok(());
    }
    let amount = refund.amount.amount;
    db::table(ORDERS)
        .filter(col("id").eq(refund.order_id) & col("refunded_amount").ge(amount))
        .decrement("refunded_amount", amount)
        .await?;
    let order = Order::find_or_fail(refund.order_id).await?;
    outbox::record(&RefundFailed {
        id: outbox::id(),
        refund_id: refund.id,
        order_id: order.id,
        user_id: order.user_id,
        amount: refund.amount,
    })
    .await
}

/// Move a refunding order to refunded once none of its refunds is pending, and record
/// [`OrderRefunded`], in the caller's transaction with the order locked.
pub(crate) async fn finish(order: i64) -> laravel::Result<()> {
    let pending = Refund::query()
        .filter(Refund::order_id.eq(order) & Refund::status.eq(RefundStatus::Pending))
        .exists()
        .await?;
    if pending {
        return Ok(());
    }
    let finished = db::table(ORDERS)
        .filter(col("id").eq(order) & col("status").eq(OrderStatus::Refunding))
        .update(values! {
            status: OrderStatus::Refunded,
            refunded_at: clock::now()?,
            updated_at: clock::now()?,
        })
        .await?;
    if finished == 0 {
        return Ok(());
    }
    let order = Order::find_or_fail(order).await?;
    outbox::record(&OrderRefunded {
        id: outbox::id(),
        order_id: order.id,
        user_id: order.user_id,
        amount: order.refunded,
        reason: order.refund_reason.unwrap_or_else(|| "requested".into()),
    })
    .await
}

/// Record [`RefundIssued`] for the refund, with the tickets it voided.
pub(crate) async fn issued(refund: &Refund) -> laravel::Result<()> {
    let order = Order::find_or_fail(refund.order_id).await?;
    let ticket_ids = db::table(TICKETS)
        .filter(col("refund_id").eq(refund.id))
        .order_by("id")
        .pluck("id")
        .await?;
    outbox::record(&RefundIssued {
        id: outbox::id(),
        refund_id: refund.id,
        order_id: order.id,
        user_id: order.user_id,
        amount: refund.amount,
        tax: refund.tax,
        fees: refund.fees,
        ticket_ids,
        reason: refund.reason.clone(),
    })
    .await
}

impl Ticket {
    /// Refund this ticket: void it, put its stock back on sale, and send its share of the
    /// order's total back to the buyer. `.amount(..)` refunds another amount instead. A ticket of
    /// a bundle is refunded with the other tickets of its bundle, as the bundle was sold whole.
    ///
    /// ```no_run
    /// # async fn example(ticket: laravel_ticketing::Ticket) -> laravel::Result<()> {
    /// let refund = ticket.refund().await?;
    /// println!("{} back", refund.amount);
    /// # Ok(()) }
    /// ```
    pub fn refund(&self) -> RefundRequest {
        RefundRequest::new(self.order_id, Some(vec![self.id]))
    }
}

/// The tickets `ids` names, with the other tickets of the bundles they're in, as a bundle is
/// refunded whole.
async fn with_their_bundles(order: &Order, ids: &[i64]) -> laravel::Result<Vec<i64>> {
    let bundles = db::table(TICKETS)
        .select(["bundle_number"])
        .filter(col("order_id").eq(order.id) & col("id").is_in(ids.to_vec()));
    let mut all: Vec<i64> = order
        .tickets()
        .filter(Ticket::bundle_number.is_in(bundles))
        .pluck(Ticket::id)
        .await?;
    all.extend(ids);
    all.sort_unstable();
    all.dedup();
    Ok(all)
}

/// What a refund of `tickets` of `order` gives back, of what's `left`: their shares of the
/// order's lines, without its fees that aren't refundable and their taxes. The order's last
/// tickets, or with `everything` all of them, get what's left but those fees, so the refunds of
/// an order 0.1 refunded in part, which split the odd cents otherwise, still add up to its total.
/// The tax and the fees in it are never more than what's left of them.
async fn given_back(
    order: &Order,
    tickets: &[Ticket],
    everything: bool,
    left: Share,
) -> laravel::Result<Share> {
    let lines = order.lines().get().await?;
    let all = order.tickets().order_by(Ticket::number).get().await?;
    let split = pricing::split(&lines, &all);
    let mut back = Share::default();
    for (ticket, share) in all.iter().zip(&split) {
        if tickets.iter().any(|refunded| refunded.id == ticket.id) {
            back.amount += share.amount;
            back.tax += share.tax;
            back.fees += share.fees;
        }
    }
    let valid = (all.iter())
        .filter(|ticket| ticket.status == TicketStatus::Valid)
        .count();
    let last = everything || tickets.len() == valid;
    let rest = (left.amount - pricing::kept(&lines)).max(0);
    if all.is_empty() {
        back = pricing::proportion(left, order.total.currency, rest);
    } else if last {
        back.amount = rest;
    }
    back.amount = back.amount.min(left.amount);
    back.tax = back.tax.min(left.tax).min(back.amount);
    back.fees = back.fees.min(left.fees).min(back.amount - back.tax);
    Ok(back)
}
