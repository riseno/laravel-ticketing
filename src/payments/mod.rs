//! Payments: the [`PaymentGateway`] trait, the webhooks that confirm payments, and settling a paid
//! order. Every webhook is stored once under its gateway and event id, and handled under a lease, so
//! a duplicate does nothing and a crash leaves it for the sweeper.

pub(crate) mod fake;
mod settlement;
#[cfg(feature = "stripe")]
mod stripe;
mod webhooks;

use async_trait::async_trait;
use laravel::time::Timestamp;

use crate::{Money, Order, OrderLine};

pub use fake::{FakeGateway, FakeRefund, FakeSession};
pub(crate) use settlement::{
    Settled, due_refunds, refund, refund_pending, refunded, settle, settle_and_issue,
};
#[cfg(feature = "stripe")]
pub use stripe::{Stripe, is_for, parse, sign, verify};
pub use webhooks::{PaymentEvent, Received, Webhook, Webhooks};
pub(crate) use webhooks::{due_webhooks, handle};

/// How long a handler has a webhook or a refund before another server may take it, in seconds.
pub(crate) const LEASE: i64 = 60;

/// A payment provider: it opens checkout sessions, expires them, and refunds. [`Stripe`](crate::Stripe)
/// and [`FakeGateway`] come with the package; register another with
/// [`TicketingServiceProvider::gateway`](crate::TicketingServiceProvider::gateway), and send its
/// webhooks to [`Webhooks::receive`].
///
/// ```no_run
/// use laravel_ticketing::{CheckoutRequest, GatewaySession, Money, Order, PaymentGateway, async_trait};
///
/// struct Paddle;
///
/// #[async_trait]
/// impl PaymentGateway for Paddle {
///     fn name(&self) -> &str {
///         "paddle"
///     }
///
///     async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
///         todo!("open a checkout with request.idempotency_key")
///     }
///
///     async fn expire_checkout(&self, order: &Order) -> laravel::Result<()> {
///         Ok(())
///     }
///
///     async fn refund(&self, order: &Order, amount: &Money, idempotency_key: &str) -> laravel::Result<String> {
///         todo!("refund `amount` of the order's payment")
///     }
/// }
/// ```
#[async_trait]
pub trait PaymentGateway: Send + Sync + 'static {
    /// The name orders record, such as `stripe`.
    fn name(&self) -> &str;

    /// Open a checkout session for the order. Two calls with one `idempotency_key` must open one
    /// session, as a retry after a crash sends the same key.
    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession>;

    /// Close the order's checkout session, so it can't be paid any more. A session that expired
    /// already is fine; one that was paid, though its webhook may not have come yet, fails with
    /// [`Error::PaidElsewhere`](crate::Error::PaidElsewhere), so the box office takes no money.
    async fn expire_checkout(&self, order: &Order) -> laravel::Result<()>;

    /// Refund `amount` of the order's payment, all of it or part, and return the gateway's
    /// refund id. Two calls with one `idempotency_key` must refund once.
    async fn refund(
        &self,
        order: &Order,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String>;
}

/// What [`PaymentGateway::create_checkout`] opens a session for.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CheckoutRequest {
    pub order: Order,
    /// The line the buyer sees, such as `2 × General admission — Rust Fest`.
    pub description: String,
    pub success_url: String,
    pub cancel_url: String,
    /// The same for every attempt at this order's checkout.
    pub idempotency_key: String,
    /// When the hold runs out, by the database's clock: the session should close then, or as
    /// soon after as the gateway allows, so it can't be paid long after its tickets went back on
    /// sale.
    pub expires_at: Timestamp,
    /// The order's lines, which its total adds up: its tickets, seats or bundles, their
    /// discounts and taxes, and its fees, for a gateway that shows them.
    pub lines: Vec<OrderLine>,
}

/// A checkout session a gateway opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewaySession {
    pub id: String,
    /// Where the buyer pays.
    pub url: String,
}

/// A payment taken for a hold: by a gateway, or outside one, with [`offline`](Self::offline).
///
/// ```
/// use laravel_ticketing::Payment;
///
/// let cash = Payment::offline("box office, till 2");
/// assert_eq!(cash.gateway, "offline");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Payment {
    /// The gateway's name, or `offline`.
    pub gateway: String,
    /// The gateway's payment id, or a note for an offline payment.
    pub reference: Option<String>,
}

impl Payment {
    /// A payment taken outside a gateway, such as cash. Refunding its order sends nothing to a
    /// gateway.
    ///
    /// ```
    /// let payment = laravel_ticketing::Payment::offline("cash");
    /// ```
    #[must_use]
    pub fn offline(reference: impl Into<String>) -> Self {
        Self {
            gateway: OFFLINE.to_owned(),
            reference: Some(reference.into()),
        }
    }
}

/// The gateway name of payments taken outside one, and of free orders.
pub(crate) const OFFLINE: &str = "offline";

/// The application's gateway.
pub(crate) async fn gateway() -> laravel::Result<laravel::container::Inject<dyn PaymentGateway>> {
    laravel::resolve::<dyn PaymentGateway>().await
}

/// Seconds to wait after `attempts` failures: half a minute, doubling, up to an hour.
pub(crate) fn backoff(attempts: i64) -> i64 {
    (30_i64 << attempts.clamp(1, 7).saturating_sub(1)).min(3600)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_an_hour() {
        assert_eq!(backoff(1), 30);
        assert_eq!(backoff(2), 60);
        assert_eq!(backoff(5), 480);
        assert_eq!(backoff(40), 1920);
        assert!(backoff(i64::MAX) <= 3600);
    }
}
