use laravel::db::{self, col, values};
use laravel::model::{HasMany, model};
use laravel::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::database::stock::{self, Stock};
use crate::database::{clock, seats};
use crate::events::{OrderCancelled, outbox};
use crate::models::hold;
use crate::services::pricing::{self, Sold};
use crate::{
    Bundle, Error, Fee, HoldRecord, LineKind, Money, OrderLine, PromoCode, Refund, RefundRequest,
    TaxRate, Ticket, TicketStatus, TicketType, Waitlist,
};

pub(crate) const ORDERS: &str = "ticketing_orders";

/// Where an order is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OrderStatus {
    /// Waiting for the buyer to pay.
    Pending,
    /// Paid for, with its tickets issued. Some may have been refunded since: see `refunded`.
    Paid,
    /// Its hold ran out, or its checkout session did, before it was paid.
    Expired,
    /// Its hold was released before it was paid, or it was cancelled after.
    Cancelled,
    /// Every ticket was refunded, and a refund is on its way to the gateway.
    Refunding,
    /// Every ticket refunded, with its stock back on sale, and every refund through the gateway.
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
/// order.refund().tickets(&tickets[..1]).await?;
/// order.refund().await?; // the rest
/// # Ok(()) }
/// ```
#[model(table = "ticketing_orders")]
#[non_exhaustive]
pub struct Order {
    pub id: i64,
    pub hold_id: i64,
    pub event_id: i64,
    pub ticket_type_id: i64,
    pub user_id: Option<i64>,
    pub email: Option<String>,
    /// How many tickets it's for: of every ticket type in its bundle, for a bundle's.
    pub quantity: i64,
    /// The bundle it's for, for the order of a hold of a bundle, whose `ticket_type_id` is the
    /// first of the bundle's.
    pub bundle_id: Option<i64>,
    /// What its tickets, seats or bundles cost, at their prices: with the taxes the prices
    /// include, without those added at checkout.
    #[embed]
    pub subtotal: Money,
    /// What its promo code took off.
    #[embed]
    pub discount: Money,
    /// Its taxes: those the prices include, and those added to them.
    #[embed]
    pub tax: Money,
    /// The booking fees the buyer pays.
    #[embed]
    pub fees: Money,
    /// What the buyer pays: the subtotal, less the discount, plus the fees and the taxes the
    /// prices don't include.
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
    /// When the first checkout asked the gateway to close the session, which a retry asks again,
    /// as Stripe's idempotency key needs: the hold's end, or as soon after as Stripe allows.
    #[serde(skip)]
    pub checkout_expires_at: Option<Timestamp>,
    /// Where the gateway sends the buyer after paying, as the checkout that opened its session
    /// asked.
    #[serde(skip)]
    pub success_url: Option<String>,
    /// Where the gateway sends a buyer who leaves, as the checkout that opened its session asked.
    #[serde(skip)]
    pub cancel_url: Option<String>,
    /// What its [`Refund`]s gave back, or are giving back, together.
    #[embed]
    pub refunded: Money,
    /// Why the order was refunded in full: `requested`, `payment_after_expiry` or `gateway`.
    pub refund_reason: Option<String>,
    pub paid_at: Option<Timestamp>,
    /// When the last of its refunds reached the gateway, for an order refunded in full.
    pub refunded_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[has_many]
    pub tickets: HasMany<Ticket>,
    /// Its refunds, of some tickets, some money, or all of it.
    #[has_many]
    pub refunds: HasMany<Refund>,
}

impl Order {
    /// Its lines, in order: its tickets, seats or bundles, the discount and taxes on each, and
    /// its fees with their taxes, as they were priced at checkout. A query, as a relation's is.
    ///
    /// ```no_run
    /// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
    /// for line in order.lines().get().await? {
    ///     println!("{} {}", line.description, line.amount);
    /// }
    /// # Ok(()) }
    /// ```
    pub fn lines(&self) -> db::Builder<OrderLine> {
        OrderLine::query()
            .filter(OrderLine::order_id.eq(self.id))
            .order_by(OrderLine::number)
    }

    /// Start refunding the order. Awaiting it refunds everything left: it voids the tickets,
    /// puts their stock back on sale and offers it to the waitlist, then sends what's left of the
    /// total to the gateway, but its fees that aren't refundable. [`tickets`](RefundRequest::tickets)
    /// refunds some tickets, at their share of its lines, tax and fees included, and
    /// [`amount`](RefundRequest::amount) some money. A gateway that fails is tried again by the
    /// sweeper, with the same idempotency key.
    ///
    /// ```no_run
    /// use laravel_ticketing::{Money, RefundStatus};
    ///
    /// # async fn example(order: laravel_ticketing::Order) -> laravel::Result<()> {
    /// let goodwill = order.refund().amount(Money::of("5.00", "USD")?).await?;
    /// let refund = order.refund().await?;
    /// assert!(matches!(refund.status, RefundStatus::Pending | RefundStatus::Refunded));
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::OrderNotPaid`] for an order that isn't paid or is refunded already, but
    /// for a refund of money only, which may give back what a refund of its tickets kept,
    /// [`Error::TicketsUsed`] for a ticket that was checked in, [`Error::TicketVoid`] for one
    /// refunded already, [`Error::RefundTooLarge`] past what's left to refund,
    /// [`Error::InvalidRefund`] for a ticket of another order or an amount of nothing, or when
    /// the database can't be written.
    pub fn refund(&self) -> RefundRequest {
        RefundRequest::new(self.id, None)
    }

    /// Cancel a paid order without refunding it, as for a comp or a refund made by hand: void
    /// its tickets left, put their stock back on sale and offer it to the waitlist.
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
            let order = paid(id, "cancelled").await?;
            let tickets = order.returnable(None, "cancelled").await?;
            order
                .give_back(&tickets, true, TicketStatus::Cancelled, None)
                .await?;
            order
                .transition(OrderStatus::Paid, OrderStatus::Cancelled)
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

    /// The order's valid tickets, or those of them named, read with their rows locked, in the
    /// caller's transaction with the order locked. Refuses a ticket checked in, void, or not the
    /// order's.
    pub(crate) async fn returnable(
        &self,
        named: Option<&[i64]>,
        action: &'static str,
    ) -> laravel::Result<Vec<Ticket>> {
        // A locking read, as MySQL's plain one would see the transaction's snapshot...
        let tickets = Ticket::query()
            .filter(Ticket::order_id.eq(self.id) & Ticket::status.eq(TicketStatus::Valid))
            .filter(named.map(|ids| Ticket::id.is_in(ids.to_vec())))
            .order_by(Ticket::id)
            .lock_for_update()
            .get()
            .await?;
        for id in named.unwrap_or_default() {
            if tickets.iter().any(|ticket| ticket.id == *id) {
                continue;
            }
            return Err(match Ticket::find(*id).await? {
                Some(ticket) if ticket.order_id == self.id => Error::TicketVoid {
                    ticket: ticket.id,
                    status: format!("{:?}", ticket.status).to_lowercase(),
                },
                _ => Error::InvalidRefund {
                    order: self.id,
                    message: format!("ticket {id} isn't one of its tickets"),
                },
            }
            .into());
        }
        if tickets.iter().any(|ticket| ticket.checked_in_at.is_some()) {
            return Err(Error::TicketsUsed {
                order: self.id,
                action,
            }
            .into());
        }
        Ok(tickets)
    }

    /// Void `tickets` as `to`, from `returnable`, and put their stock back on sale, uncount them
    /// from the buyer's limits and offer them to the waitlist, in the caller's transaction. With
    /// `all`, the stock of tickets never issued comes back too. Says whether the order has no
    /// ticket left.
    pub(crate) async fn give_back(
        &self,
        tickets: &[Ticket],
        all: bool,
        to: TicketStatus,
        refund: Option<i64>,
    ) -> laravel::Result<bool> {
        let ticket_rows = db::table(crate::models::ticket::TICKETS);
        // Each part of its hold, one per ticket type for a bundle's, gets its own back...
        let parts = HoldRecord::find_or_fail(self.hold_id)
            .await?
            .parts()
            .await?;
        let mut returned_before = Vec::with_capacity(parts.len());
        for part in &parts {
            let returned = ticket_rows
                .clone()
                .filter(col("order_id").eq(self.id) & col("status").ne(TicketStatus::Valid))
                .filter(col("ticket_type_id").eq(part.ticket_type_id))
                .count()
                .await?;
            returned_before.push(i64::try_from(returned).unwrap_or(i64::MAX));
        }
        let ids: Vec<i64> = tickets.iter().map(|ticket| ticket.id).collect();
        if !ids.is_empty() {
            ticket_rows
                .filter(col("id").is_in(ids.clone()) & col("status").eq(TicketStatus::Valid))
                .update(values! { status: to, refund_id: refund, updated_at: clock::now()? })
                .await?;
        }
        let ticket_types = hold::ticket_types(&parts).await?;
        for ((part, ticket_type), returned) in parts.iter().zip(&ticket_types).zip(&returned_before)
        {
            let voided: Vec<&Ticket> = tickets
                .iter()
                .filter(|ticket| ticket.ticket_type_id == ticket_type.id)
                .collect();
            let back = if all {
                part.quantity - returned
            } else {
                i64::try_from(voided.len()).unwrap_or(i64::MAX)
            };
            if back <= 0 {
                continue;
            }
            Stock::of(ticket_type).restock(back).await?;
            if ticket_type.seated {
                let seats: Vec<i64> = voided.iter().filter_map(|ticket| ticket.seat_id).collect();
                seats::give_back(part.id, &seats, all.then_some(self.id)).await?;
            }
            if let Some(user) = self.user_id {
                stock::uncount_purchase(ticket_type, user, back).await?;
            }
            Waitlist::offer(ticket_type).await?;
        }
        let returned: i64 = returned_before.iter().sum();
        let count = i64::try_from(ids.len()).unwrap_or(i64::MAX);
        Ok(all || returned + count >= self.quantity)
    }

    /// Mark the paid order refunding, as its last ticket was refunded, in the caller's
    /// transaction. Its last refund to reach the gateway makes it refunded.
    pub(crate) async fn returned(&self, reason: &str) -> laravel::Result<()> {
        db::table(ORDERS)
            .filter(col("id").eq(self.id) & col("status").eq(OrderStatus::Paid))
            .update(values! {
                status: OrderStatus::Refunding,
                refund_reason: reason,
                updated_at: clock::now()?,
            })
            .await?;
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

    /// The hold's order, created pending when it has none, for a payment taken outside checkout.
    pub(crate) async fn for_hold(hold: &HoldRecord, gateway: &str) -> laravel::Result<Self> {
        if let Some(order) = Self::first_where(Self::hold_id.eq(hold.id)).await? {
            return Ok(order);
        }
        create(hold, None, None, gateway).await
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

/// Insert a pending order for `hold`, with `promo`'s discount, and its lines, priced now, in the
/// caller's transaction.
pub(crate) async fn create(
    hold: &HoldRecord,
    email: Option<&str>,
    promo: Option<&PromoCode>,
    gateway: &str,
) -> laravel::Result<Order> {
    let (quantity, subtotal) = hold.whole().await?;
    let discount = promo.map(|promo| (promo.code.as_str(), promo.discount(&subtotal)));
    let fees = Fee::query()
        .filter(Fee::event_id.eq(hold.event_id))
        .order_by(Fee::id)
        .get()
        .await?;
    let priced = pricing::price(sold(hold).await?, discount, &fees, subtotal.currency)?;
    let now = clock::now()?;
    let id = db::table(ORDERS)
        .insert_get_id(
            values! {
                hold_id: hold.id,
                event_id: hold.event_id,
                ticket_type_id: hold.ticket_type_id,
                user_id: hold.user_id,
                email: email,
                quantity: quantity,
                bundle_id: hold.bundle_id,
                subtotal_amount: priced.subtotal.amount,
                subtotal_currency: &priced.subtotal.currency,
                discount_amount: priced.discount.amount,
                discount_currency: &priced.discount.currency,
                tax_amount: priced.tax.amount,
                tax_currency: &priced.tax.currency,
                fees_amount: priced.fees.amount,
                fees_currency: &priced.fees.currency,
                total_amount: priced.total.amount,
                total_currency: &priced.total.currency,
                refunded_amount: 0,
                refunded_currency: &priced.total.currency,
                promo_code_id: promo.map(|promo| promo.id),
                status: OrderStatus::Pending,
                gateway: gateway,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            "id",
        )
        .await?;
    let rows: Vec<_> = (priced.lines.iter())
        .map(|line| {
            values! {
                order_id: id,
                number: line.number,
                kind: line.kind,
                parent: line.parent,
                description: &line.description,
                ticket_type_id: line.ticket_type_id,
                seat_id: line.seat_id,
                bundle_id: line.bundle_id,
                tax_rate_id: line.tax_rate_id,
                fee_id: line.fee_id,
                quantity: line.quantity,
                unit_price_amount: line.unit_price.amount,
                unit_price_currency: &line.unit_price.currency,
                amount_amount: line.amount.amount,
                amount_currency: &line.amount.currency,
                base_amount: line.base.amount,
                base_currency: &line.base.currency,
                percent: line.percent.as_deref(),
                inclusive: line.inclusive,
                absorbed: line.absorbed,
                refundable: line.refundable,
                created_at: now.clone(),
                updated_at: now.clone(),
            }
        })
        .collect();
    db::table(LINES).insert(rows).await?;
    Order::find_or_fail(id).await
}

pub(crate) const LINES: &str = "ticketing_order_lines";

/// What `hold` sells, line by line, each with the taxes on it: a ticket type's tickets, each of
/// its seats, or a bundle with a line for each ticket type in it. A ticket type with tax rates of
/// its own is taxed by those, and the others by their event's.
async fn sold(hold: &HoldRecord) -> laravel::Result<Vec<Sold>> {
    let held = hold.parts().await?;
    // The event's rates and its ticket types' in one read, so a rate staff move from one to the
    // other as the order is priced is in it once, where a read of each could, on PostgreSQL, see
    // it in neither. ponytail: rates by ticket type only; a buyer's country, as for EU VAT, would
    // choose among them here, with the address checkout gives.
    let types: Vec<i64> = held.iter().map(|part| part.ticket_type_id).collect();
    let rates = TaxRate::query()
        .filter(TaxRate::event_id.eq(hold.event_id) | TaxRate::ticket_type_id.is_in(types))
        .order_by(TaxRate::id)
        .get()
        .await?;
    let event_rates: Vec<TaxRate> = (rates.iter())
        .filter(|rate| rate.event_id == Some(hold.event_id))
        .cloned()
        .collect();
    let mut sold = Vec::new();
    let mut parts = Vec::new();
    for part in held {
        let ticket_type = TicketType::find_or_fail(part.ticket_type_id).await?;
        let own: Vec<TaxRate> = (rates.iter())
            .filter(|rate| rate.ticket_type_id == Some(ticket_type.id))
            .cloned()
            .collect();
        let rates = if own.is_empty() {
            event_rates.clone()
        } else {
            own
        };
        let tickets = tickets(&ticket_type, part.quantity, part.subtotal)?;
        if part.bundle_id.is_some() {
            parts.push(Sold {
                line: tickets,
                rates,
                parts: Vec::new(),
            });
            continue;
        }
        // A seat a line, each at its price, when the hold has every one of them still...
        let seats = if ticket_type.seated {
            seats::priced(part.id).await?
        } else {
            Vec::new()
        };
        let prices: i64 = seats.iter().filter_map(|seat| seat.held_price).sum();
        if seats.is_empty()
            || i64::try_from(seats.len()).ok() != Some(part.quantity)
            || prices != part.subtotal.amount
        {
            sold.push(Sold {
                line: tickets,
                rates,
                parts: Vec::new(),
            });
            continue;
        }
        for seat in seats {
            let price = Money {
                amount: seat.held_price.unwrap_or(0),
                ..part.subtotal
            };
            let description = format!("{} — {}", ticket_type.name, seat.label);
            let mut line = pricing::line(LineKind::Seat, description, 1, price, price);
            line.ticket_type_id = Some(ticket_type.id);
            line.seat_id = Some(seat.seat_id);
            sold.push(Sold {
                line,
                rates: rates.clone(),
                parts: Vec::new(),
            });
        }
    }
    if let (Some(bundle), Some(bundles)) = (hold.bundle_id, hold.bundle_quantity) {
        let name = Bundle::find_or_fail(bundle).await?.name;
        let amount = Money::sum(parts.iter().map(|part| part.line.amount))?;
        let mut line = pricing::line(
            LineKind::Bundle,
            name,
            bundles,
            unit(amount, bundles)?,
            amount,
        );
        line.bundle_id = Some(bundle);
        sold.push(Sold {
            line,
            rates: Vec::new(),
            parts,
        });
    }
    Ok(sold)
}

/// The line of `quantity` tickets of `ticket_type` at `amount` together.
fn tickets(ticket_type: &TicketType, quantity: i64, amount: Money) -> laravel::Result<OrderLine> {
    let unit = unit(amount, quantity)?;
    let mut line = pricing::line(LineKind::Ticket, &ticket_type.name, quantity, unit, amount);
    line.ticket_type_id = Some(ticket_type.id);
    Ok(line)
}

/// What one of `quantity` costs, of `amount` together: rounded half up, when it doesn't divide
/// evenly, as a bundle's share may not.
fn unit(amount: Money, quantity: i64) -> laravel::Result<Money> {
    Ok(amount.divide(quantity.max(1), laravel_currency::Rounding::HalfUp)?)
}

/// Lock the paid order's row and read it, in the caller's transaction, or refuse one that isn't
/// paid.
pub(crate) async fn paid(id: i64, action: &'static str) -> laravel::Result<Order> {
    paid_or(id, action, &[]).await
}

/// [`paid`], or also in one of `statuses`.
pub(crate) async fn paid_or(
    id: i64,
    action: &'static str,
    statuses: &[OrderStatus],
) -> laravel::Result<Order> {
    lock(id).await?;
    let order = Order::find_or_fail(id).await?;
    if order.status != OrderStatus::Paid && !statuses.contains(&order.status) {
        return Err(Error::OrderNotPaid {
            order: id,
            status: order.status.as_str().to_owned(),
            action,
        }
        .into());
    }
    Ok(order)
}

/// Keep `at` as when the order's checkout session closes, unless a checkout kept a time before,
/// or with `before`, kept one earlier than that, and return what's kept: what a retry of its
/// checkout asks the gateway again, as another server may have kept one first.
#[cfg(feature = "stripe")]
pub(crate) async fn keep_checkout_expires_at(
    id: i64,
    at: Timestamp,
    before: Option<Timestamp>,
) -> laravel::Result<Timestamp> {
    let row = db::table(ORDERS).filter(col("id").eq(id));
    let kept = col("checkout_expires_at");
    let replaced = match before {
        Some(before) => kept.clone().is_null() | kept.lt(before),
        None => kept.is_null(),
    };
    row.clone()
        .filter(replaced)
        .update(values! { checkout_expires_at: at })
        .await?;
    let kept: Option<Timestamp> = row.value("checkout_expires_at").await?;
    Ok(kept.unwrap_or(at))
}

/// Lock the order's row until the transaction ends. Holds are locked before their orders.
pub(crate) async fn lock(id: i64) -> laravel::Result<()> {
    db::table(ORDERS)
        .filter(col("id").eq(id))
        .update(values! { quantity: col("quantity") })
        .await?;
    Ok(())
}
