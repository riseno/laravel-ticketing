use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, col, values};

use crate::database::clock;
use crate::models::hold;
use crate::models::order::{self, ORDERS, OrderStatus};
use crate::payments::{self, CheckoutRequest, OFFLINE, Settled};
use crate::{Bundle, Error, Hold, Order, PromoCode, TicketType, TicketingConfig};

const KEYS: &str = "ticketing_idempotency_keys";

/// Paying for a hold: [`Hold::checkout`] starts it, and awaiting it creates the [`Order`] and the
/// gateway's checkout session.
///
/// Checkout is idempotent: the same hold, or the same idempotency key, gives the same order and
/// the same session, and the gateway is called with a key of the order's, so a retry after a crash
/// on any server opens no second session.
///
/// ```no_run
/// # async fn example(hold: laravel_ticketing::Hold, user_email: &str) -> laravel::Result<()> {
/// let checkout = hold
///     .checkout()
///     .with_promo("EARLY")
///     .email(user_email)
///     .idempotency_key("checkout-7f3a")
///     .await?;
/// println!("pay at {}", checkout.url);
/// # Ok(()) }
/// ```
#[must_use = "a checkout does nothing until it's awaited"]
pub struct Checkout<'a> {
    hold: &'a Hold,
    promo: Option<String>,
    email: Option<String>,
    key: Option<String>,
    success_url: Option<String>,
    cancel_url: Option<String>,
}

/// An order with somewhere to pay for it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CheckoutSession {
    pub order: Order,
    /// The gateway's session id.
    pub session_id: String,
    /// Where the buyer pays: a Stripe Checkout page. A free order is paid already, and this is
    /// the success URL.
    pub url: String,
}

impl<'a> Checkout<'a> {
    pub(crate) const fn new(hold: &'a Hold) -> Self {
        Self {
            hold,
            promo: None,
            email: None,
            key: None,
            success_url: None,
            cancel_url: None,
        }
    }

    /// Apply a promo code of the hold's event. Its use is taken now, and given back if the order
    /// expires unpaid.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// let checkout = hold.checkout().with_promo("early").await?;
    /// # Ok(()) }
    /// ```
    pub fn with_promo(mut self, code: impl Into<String>) -> Self {
        self.promo = Some(code.into());
        self
    }

    /// The buyer's address, which the gateway fills in. Without it, the gateway asks for one.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// let checkout = hold.checkout().email("taylor@example.com").await?;
    /// # Ok(()) }
    /// ```
    pub fn email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }

    /// The client's key for this checkout, such as an `Idempotency-Key` header. A repeat with
    /// the key gives the same order; the key with another of the buyer's holds fails with
    /// [`Error::IdempotencyKeyReused`]. A signed-in buyer's keys are their own, so another buyer
    /// can't take one from them. Without one, the hold is the key.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold, key: &str) -> laravel::Result<()> {
    /// let checkout = hold.checkout().idempotency_key(key).await?;
    /// # Ok(()) }
    /// ```
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// Where the gateway sends the buyer after paying, in place of `TICKETING_SUCCESS_URL`.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// let checkout = hold.checkout().success_url("https://example.com/thanks").await?;
    /// # Ok(()) }
    /// ```
    pub fn success_url(mut self, url: impl Into<String>) -> Self {
        self.success_url = Some(url.into());
        self
    }

    /// Where the gateway sends a buyer who leaves, in place of `TICKETING_CANCEL_URL`.
    ///
    /// ```no_run
    /// # async fn example(hold: laravel_ticketing::Hold) -> laravel::Result<()> {
    /// let checkout = hold.checkout().cancel_url("https://example.com/cart").await?;
    /// # Ok(()) }
    /// ```
    pub fn cancel_url(mut self, url: impl Into<String>) -> Self {
        self.cancel_url = Some(url.into());
        self
    }

    async fn run(self) -> laravel::Result<CheckoutSession> {
        let hold = self.hold;
        let gateway = payments::gateway().await?;
        // Two holds checked out with one key at once both find no order for it, and the second's
        // insert of the key fails: once more, it finds the first's...
        let attempt = async || {
            db::transaction_with_attempts(5, async |_| self.order(gateway.name()).await).await
        };
        let order = match attempt().await {
            Err(error) if db::is_unique_violation(&error) => attempt().await?,
            order => order?,
        };
        let urls = Urls::from(&self);
        if order.status != OrderStatus::Pending {
            // An order closed unpaid has only its dead session, so it's refused as its ended hold
            // is; a paid one, cancelled since or not, is the buyer's to see.
            let unpaid = matches!(order.status, OrderStatus::Expired | OrderStatus::Cancelled);
            if unpaid && order.paid_at.is_none() {
                hold::live(hold.id).await??;
            }
            return Ok(CheckoutSession {
                session_id: order.gateway_session_id.clone().unwrap_or_default(),
                url: order.checkout_url.clone().unwrap_or(urls.success),
                order,
            });
        }
        if let (Some(session_id), Some(url)) = (&order.gateway_session_id, &order.checkout_url) {
            return Ok(CheckoutSession {
                session_id: session_id.clone(),
                url: url.clone(),
                order,
            });
        }
        if order.total.amount == 0 {
            return free(order, urls.success).await;
        }
        let event = crate::Event::find_or_fail(order.event_id).await?;
        let (quantity, name) = match (hold.bundle_id, hold.bundle_quantity) {
            (Some(bundle), Some(quantity)) => (quantity, Bundle::find_or_fail(bundle).await?.name),
            _ => {
                let ticket_type = TicketType::find_or_fail(order.ticket_type_id).await?;
                (order.quantity, ticket_type.name)
            }
        };
        let session = gateway
            .create_checkout(&CheckoutRequest {
                description: format!("{quantity} × {name} — {}", event.name),
                success_url: urls.success.clone(),
                cancel_url: urls.cancel.clone(),
                idempotency_key: format!("ticketing-order-{}-checkout", order.id),
                expires_at: hold.expires_at,
                lines: order.lines().get().await?,
                order: order.clone(),
            })
            .await?;
        db::table(ORDERS)
            .filter(col("id").eq(order.id) & col("gateway_session_id").is_null())
            .update(values! {
                gateway_session_id: &session.id,
                checkout_url: &session.url,
                success_url: &urls.success,
                cancel_url: &urls.cancel,
                updated_at: clock::now()?,
            })
            .await?;
        let order = Order::find_or_fail(order.id).await?;
        Ok(CheckoutSession {
            session_id: order.gateway_session_id.clone().unwrap_or(session.id),
            url: order.checkout_url.clone().unwrap_or(session.url),
            order,
        })
    }

    /// The order for this checkout: the key's, the hold's, or a new one, in a transaction. The
    /// hold is locked first, after its event, so its checkouts take turns, and SQLite's write lock
    /// is taken before anything is read.
    async fn order(&self, gateway: &str) -> laravel::Result<Order> {
        let hold = self.hold;
        crate::models::event::share(hold.event_id).await?;
        hold::lock(hold.id).await?;
        // The hold has one order, so only a client's key needs a row: stored as its buyer's, so
        // nobody else's key, nor a hold's id, can be taken from them...
        let key = self.key.as_ref().map(|key| match hold.user_id {
            Some(user) => format!("user-{user}:{key}"),
            None => format!("guest:{key}"),
        });
        let existing: Option<i64> = match &key {
            Some(key) => {
                db::table(KEYS)
                    .filter(col("key").eq(key))
                    .value("order_id")
                    .await?
            }
            None => None,
        };
        if let Some(order) = existing {
            let order = Order::find_or_fail(order).await?;
            if order.hold_id != hold.id {
                return Err(Error::IdempotencyKeyReused {
                    key: self.key.clone().unwrap_or_default(),
                }
                .into());
            }
            return Ok(order);
        }
        let order = match Order::first_where(Order::hold_id.eq(hold.id)).await? {
            Some(order) => order,
            None => {
                hold::live(hold.id).await??;
                let promo = match &self.promo {
                    Some(code) => Some(PromoCode::claim(hold.event_id, code).await?),
                    None => None,
                };
                order::create(hold, self.email.as_deref(), promo.as_ref(), gateway).await?
            }
        };
        if let Some(key) = key {
            db::table(KEYS)
                .insert(values! { key: key, order_id: order.id, created_at: clock::now()? })
                .await?;
        }
        Ok(order)
    }
}

/// The URLs the gateway sends the buyer back to.
pub(crate) struct Urls {
    pub(crate) success: String,
    pub(crate) cancel: String,
}

impl Urls {
    /// These, or else the configured ones.
    pub(crate) fn or_configured(success: Option<String>, cancel: Option<String>) -> Self {
        let config = laravel::config();
        let ticketing = config.section::<TicketingConfig>();
        let app = config.app.url.trim_end_matches('/');
        Self {
            success: success
                .or_else(|| ticketing.success_url.clone())
                .unwrap_or_else(|| format!("{app}/tickets")),
            cancel: cancel
                .or_else(|| ticketing.cancel_url.clone())
                .unwrap_or_else(|| app.to_owned()),
        }
    }
}

impl From<&Checkout<'_>> for Urls {
    fn from(checkout: &Checkout<'_>) -> Self {
        Self::or_configured(checkout.success_url.clone(), checkout.cancel_url.clone())
    }
}

/// Settle an order that costs nothing, such as with a promo code for all of it, without a
/// gateway.
async fn free(order: Order, success_url: String) -> laravel::Result<CheckoutSession> {
    let payment = crate::Payment {
        gateway: OFFLINE.to_owned(),
        reference: Some("free".into()),
    };
    let order = match payments::settle_and_issue(&order, &payment).await? {
        Settled::Paid(order)
        | Settled::Already(order)
        | Settled::Elsewhere(order)
        | Settled::Refund(order, _) => order,
    };
    Ok(CheckoutSession {
        session_id: String::new(),
        url: success_url,
        order,
    })
}

impl<'a> IntoFuture for Checkout<'a> {
    type Output = laravel::Result<CheckoutSession>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}
