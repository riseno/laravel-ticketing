use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::{
    CheckoutRequest, GatewaySession, PaymentEvent, PaymentGateway, Received, Webhook, Webhooks,
};
use crate::{Error, Money, Order};

/// A gateway that keeps everything in memory, for tests and for development without Stripe keys.
/// Its sessions are paid with [`pay`](Self::pay), which sends the webhook a real payment would.
///
/// ```no_run
/// use laravel_ticketing::{FakeGateway, TicketingServiceProvider};
///
/// let gateway = FakeGateway::new();
/// laravel::Application::configure().with_providers(|providers| {
///     providers.add(TicketingServiceProvider::new().gateway(gateway.clone()));
/// });
/// ```
#[derive(Clone, Default)]
pub struct FakeGateway {
    state: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    sessions: Vec<FakeSession>,
    refunds: Vec<FakeRefund>,
    expired: Vec<String>,
    failing: bool,
    events: u64,
}

/// A checkout session the fake opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeSession {
    pub id: String,
    pub url: String,
    pub order_id: i64,
    pub amount: Money,
    pub idempotency_key: String,
}

/// A refund the fake made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FakeRefund {
    pub id: String,
    pub order_id: i64,
    pub amount: Money,
    pub idempotency_key: String,
}

impl FakeGateway {
    /// A fake with nothing in it.
    ///
    /// ```
    /// let gateway = laravel_ticketing::FakeGateway::new();
    /// assert!(gateway.sessions().is_empty());
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The sessions opened, one for each idempotency key.
    ///
    /// ```
    /// assert!(laravel_ticketing::FakeGateway::new().sessions().is_empty());
    /// ```
    #[must_use]
    pub fn sessions(&self) -> Vec<FakeSession> {
        self.state().sessions.clone()
    }

    /// The refunds made, one for each idempotency key.
    ///
    /// ```
    /// assert!(laravel_ticketing::FakeGateway::new().refunds().is_empty());
    /// ```
    #[must_use]
    pub fn refunds(&self) -> Vec<FakeRefund> {
        self.state().refunds.clone()
    }

    /// The ids of the sessions expired.
    ///
    /// ```
    /// assert!(laravel_ticketing::FakeGateway::new().expired().is_empty());
    /// ```
    #[must_use]
    pub fn expired(&self) -> Vec<String> {
        self.state().expired.clone()
    }

    /// Make every call fail, as an outage would, until it's called with `false`.
    ///
    /// ```
    /// let gateway = laravel_ticketing::FakeGateway::new();
    /// gateway.fail(true);
    /// ```
    pub fn fail(&self, failing: bool) {
        self.state().failing = failing;
    }

    fn check(&self) -> laravel::Result<()> {
        if self.state().failing {
            return Err(Error::Gateway("the fake gateway is failing".into()).into());
        }
        Ok(())
    }

    /// The `checkout.session.completed` webhook a payment of the session would send, with a new
    /// event id, to send to [`Webhooks::receive`] once, twice, or after another.
    ///
    /// ```no_run
    /// # async fn example(gateway: laravel_ticketing::FakeGateway, session: &str) -> laravel::Result<()> {
    /// let paid = gateway.paid(session);
    /// laravel_ticketing::Webhooks::receive(paid.clone()).await?;
    /// laravel_ticketing::Webhooks::receive(paid).await?; // a duplicate does nothing
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn paid(&self, session_id: &str) -> Webhook {
        let session = self.session(session_id);
        self.webhook(
            "checkout.session.completed",
            PaymentEvent::Paid {
                session_id: session_id.to_owned(),
                payment_id: Some(format!("pi_fake_{session_id}")),
                order_id: session.as_ref().map(|session| session.order_id),
                amount: session.map(|session| session.amount),
            },
        )
    }

    /// The `checkout.session.expired` webhook for the session.
    ///
    /// ```no_run
    /// # async fn example(gateway: laravel_ticketing::FakeGateway, session: &str) -> laravel::Result<()> {
    /// laravel_ticketing::Webhooks::receive(gateway.expired_webhook(session)).await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn expired_webhook(&self, session_id: &str) -> Webhook {
        let order_id = self.session(session_id).map(|session| session.order_id);
        self.webhook(
            "checkout.session.expired",
            PaymentEvent::Expired {
                session_id: session_id.to_owned(),
                order_id,
            },
        )
    }

    /// The `charge.refunded` webhook for the session's payment refunded in full, as a refund
    /// made in the gateway's dashboard sends.
    ///
    /// ```no_run
    /// # async fn example(gateway: laravel_ticketing::FakeGateway, session: &str) -> laravel::Result<()> {
    /// laravel_ticketing::Webhooks::receive(gateway.refunded_webhook(session)).await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn refunded_webhook(&self, session_id: &str) -> Webhook {
        let paid = self
            .state()
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .map(|session| session.amount.clone());
        self.refund_webhook(session_id, paid)
    }

    /// The `charge.refunded` webhook for the session's payment once `amount_refunded` of it has
    /// been refunded in all, as a partial refund in the gateway's dashboard sends.
    ///
    /// ```no_run
    /// use laravel_ticketing::Money;
    ///
    /// # async fn example(gateway: laravel_ticketing::FakeGateway, session: &str) -> laravel::Result<()> {
    /// let webhook = gateway.partly_refunded_webhook(session, Money::usd(1000));
    /// laravel_ticketing::Webhooks::receive(webhook).await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn partly_refunded_webhook(&self, session_id: &str, amount_refunded: Money) -> Webhook {
        self.refund_webhook(session_id, Some(amount_refunded))
    }

    fn refund_webhook(&self, session_id: &str, amount_refunded: Option<Money>) -> Webhook {
        self.webhook(
            "charge.refunded",
            PaymentEvent::Refunded {
                payment_id: format!("pi_fake_{session_id}"),
                amount_refunded,
            },
        )
    }

    /// Pay the session: send its `checkout.session.completed` webhook.
    ///
    /// ```no_run
    /// # async fn example(gateway: laravel_ticketing::FakeGateway, checkout: laravel_ticketing::CheckoutSession) -> laravel::Result<()> {
    /// gateway.pay(&checkout.session_id).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written.
    pub async fn pay(&self, session_id: &str) -> laravel::Result<Received> {
        Webhooks::receive(self.paid(session_id)).await
    }

    fn session(&self, session_id: &str) -> Option<FakeSession> {
        self.state()
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .cloned()
    }

    /// A webhook of `kind` with a new event id.
    fn webhook(&self, kind: &str, event: PaymentEvent) -> Webhook {
        let mut state = self.state();
        state.events += 1;
        Webhook {
            id: format!("evt_fake_{}", state.events),
            gateway: "fake".into(),
            kind: kind.to_owned(),
            event: Some(event),
        }
    }
}

#[async_trait]
impl PaymentGateway for FakeGateway {
    fn name(&self) -> &str {
        "fake"
    }

    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
        self.check()?;
        let mut state = self.state();
        if let Some(session) = state
            .sessions
            .iter()
            .find(|session| session.idempotency_key == request.idempotency_key)
        {
            return Ok(GatewaySession {
                id: session.id.clone(),
                url: session.url.clone(),
            });
        }
        let id = format!("cs_fake_{}", laravel::str::random(16));
        let url = format!(
            "{}/ticketing/fake-checkout/{id}",
            laravel::config().app.url.trim_end_matches('/')
        );
        state.sessions.push(FakeSession {
            id: id.clone(),
            url: url.clone(),
            order_id: request.order.id,
            amount: request.order.total.clone(),
            idempotency_key: request.idempotency_key.clone(),
        });
        Ok(GatewaySession { id, url })
    }

    async fn expire_checkout(&self, order: &Order) -> laravel::Result<()> {
        self.check()?;
        if let Some(session) = &order.gateway_session_id {
            self.state().expired.push(session.clone());
        }
        Ok(())
    }

    async fn refund(
        &self,
        order: &Order,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String> {
        self.check()?;
        let mut state = self.state();
        if let Some(refund) = state
            .refunds
            .iter()
            .find(|refund| refund.idempotency_key == idempotency_key)
        {
            return Ok(refund.id.clone());
        }
        let id = format!("re_fake_{}", state.refunds.len() + 1);
        state.refunds.push(FakeRefund {
            id: id.clone(),
            order_id: order.id,
            amount: amount.clone(),
            idempotency_key: idempotency_key.to_owned(),
        });
        Ok(id)
    }
}
