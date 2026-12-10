//! Stripe: Checkout Sessions, refunds, and the signed webhook, through Laravel's HTTP client, so
//! `client::fake()` answers it in tests.

use std::fmt;

use async_trait::async_trait;
use hmac::{Hmac, KeyInit, Mac};
use laravel::http::client;
use serde_json::Value;
use sha2::Sha256;

use super::{CheckoutRequest, GatewaySession, PaymentEvent, PaymentGateway, Webhook};
use crate::{Error, Money, Order, StripeConfig};

/// The metadata key that names the order of a session the package opened. A buyer can't set
/// metadata, as they can a Payment Link's `client_reference_id`, so only it is trusted.
const ORDER: &str = "ticketing_order_id";

/// The Stripe gateway: a Checkout Session per order, refunds, and session expiry, each sent
/// with an idempotency key of the order's. Its `Debug` output never includes the secret key.
///
/// ```no_run
/// use laravel_ticketing::{Stripe, TicketingServiceProvider};
///
/// let provider = TicketingServiceProvider::new().gateway(Stripe::new("sk_test_..."));
/// ```
#[derive(Clone)]
pub struct Stripe {
    secret: String,
    api_base: String,
}

impl fmt::Debug for Stripe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stripe")
            .field("secret", &"[redacted]")
            .field("api_base", &self.api_base)
            .finish()
    }
}

impl Stripe {
    /// A gateway with this secret key.
    ///
    /// ```
    /// let stripe = laravel_ticketing::Stripe::new("sk_test_123");
    /// ```
    #[must_use]
    pub fn new(secret: impl Into<String>) -> Self {
        Self {
            secret: secret.into(),
            api_base: "https://api.stripe.com".into(),
        }
    }

    /// The gateway `STRIPE_SECRET` configures, if it's set.
    pub(crate) fn from_config(config: &StripeConfig) -> Option<Self> {
        let secret = config.secret.clone().filter(|secret| !secret.is_empty())?;
        Some(Self {
            secret,
            api_base: config.api_base.trim_end_matches('/').to_owned(),
        })
    }

    async fn post(
        &self,
        path: &str,
        idempotency_key: &str,
        form: Vec<(String, String)>,
    ) -> laravel::Result<Value> {
        let response = client::post(format!("{}{path}", self.api_base))
            .token(&self.secret)
            .header("idempotency-key", idempotency_key)
            .form(form)
            .await?;
        let body: Value = response.json().unwrap_or(Value::Null);
        if !response.successful() {
            let message = body["error"]["message"]
                .as_str()
                .map_or_else(|| format!("status {}", response.status()), str::to_owned);
            return Err(Error::Gateway(format!("Stripe: {message}")).into());
        }
        Ok(body)
    }
}

/// When the session closes, in seconds since the epoch: when the hold runs out, but Stripe wants
/// 30 minutes to a day from when the session opens. Counted from when the order was made, so
/// that a retry with the order's idempotency key sends Stripe the same value, as a key must,
/// leaving ten minutes for the retry; an order older than that, which Stripe can't have opened a
/// session for in time, counts from now.
fn expires_at(request: &CheckoutRequest) -> i64 {
    const MINUTE: i64 = 60;
    let made = request.order.created_at.as_second();
    let now = laravel::now().timestamp().as_second();
    let soonest = (made + 40 * MINUTE).max(now + 31 * MINUTE);
    let latest = (made + 24 * 60 * MINUTE - MINUTE).max(soonest);
    request.expires_at.as_second().clamp(soonest, latest)
}

fn field(name: &str, value: impl ToString) -> (String, String) {
    (name.to_owned(), value.to_string())
}

#[async_trait]
impl PaymentGateway for Stripe {
    fn name(&self) -> &str {
        "stripe"
    }

    async fn create_checkout(&self, request: &CheckoutRequest) -> laravel::Result<GatewaySession> {
        let order = &request.order;
        // Without a discount, the line shows the quantity at the unit price, when the tickets
        // cost the same to the cent; otherwise, and for a bundle, one line of the total...
        let unit = (order.subtotal.amount)
            .checked_div(order.quantity)
            .filter(|unit| unit * order.quantity == order.subtotal.amount);
        let (quantity, unit_amount) = match unit {
            Some(unit) if order.discount.amount == 0 && order.bundle_id.is_none() => {
                (order.quantity, unit)
            }
            _ => (1, order.total.amount),
        };
        let mut form = vec![
            field("mode", "payment"),
            field("success_url", &request.success_url),
            field("cancel_url", &request.cancel_url),
            field("client_reference_id", order.id),
            field(&format!("metadata[{ORDER}]"), order.id),
            field(&format!("payment_intent_data[metadata][{ORDER}]"), order.id),
            field("expires_at", expires_at(request)),
            field("line_items[0][quantity]", quantity),
            field("line_items[0][price_data][currency]", &order.total.currency),
            field("line_items[0][price_data][unit_amount]", unit_amount),
            field(
                "line_items[0][price_data][product_data][name]",
                &request.description,
            ),
        ];
        if let Some(email) = &order.email {
            form.push(field("customer_email", email));
        }
        let session = self
            .post("/v1/checkout/sessions", &request.idempotency_key, form)
            .await?;
        match (session["id"].as_str(), session["url"].as_str()) {
            (Some(id), Some(url)) => Ok(GatewaySession {
                id: id.to_owned(),
                url: url.to_owned(),
            }),
            _ => Err(Error::Gateway(
                "Stripe answered a checkout session without an id and a url".into(),
            )
            .into()),
        }
    }

    async fn expire_checkout(&self, order: &Order) -> laravel::Result<()> {
        let Some(session) = &order.gateway_session_id else {
            return Ok(());
        };
        let key = format!("ticketing-order-{}-expire", order.id);
        match self
            .post(
                &format!("/v1/checkout/sessions/{session}/expire"),
                &key,
                Vec::new(),
            )
            .await
        {
            // A session that's complete or expired already can't be paid either...
            Err(error) if matches!(Error::from_laravel(&error), Some(Error::Gateway(_))) => {
                tracing::info!(order = order.id, %error, "Stripe didn't expire the checkout session");
                Ok(())
            }
            result => result.map(drop),
        }
    }

    async fn refund(
        &self,
        order: &Order,
        amount: &Money,
        idempotency_key: &str,
    ) -> laravel::Result<String> {
        let payment = order.gateway_payment_id.as_deref().ok_or_else(|| {
            Error::Gateway(format!(
                "order {} has no Stripe payment to refund",
                order.id
            ))
        })?;
        let form = vec![
            field("payment_intent", payment),
            field("amount", amount.amount),
            field(&format!("metadata[{ORDER}]"), order.id),
        ];
        let refund = self.post("/v1/refunds", idempotency_key, form).await?;
        refund["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::Gateway("Stripe answered a refund without an id".into()).into())
    }
}

/// Check a `Stripe-Signature` header against the body it signed: `t=` is when, and any `v1=` is
/// the HMAC-SHA256 of `"{t}.{body}"` with the endpoint's secret. Other schemes are ignored, as
/// Stripe asks. `now` and `tolerance` are seconds.
///
/// ```
/// use laravel_ticketing::{sign_stripe_webhook, verify_stripe_signature};
///
/// let header = sign_stripe_webhook(b"{}", "whsec_test", 1_800_000_000);
/// assert!(verify_stripe_signature(b"{}", &header, "whsec_test", 1_800_000_010, 300).is_ok());
/// assert!(verify_stripe_signature(b"{}", &header, "whsec_test", 1_800_000_400, 300).is_err());
/// ```
///
/// # Errors
///
/// Fails with [`Error::InvalidSignature`] when no `v1` signature matches, or the timestamp is
/// outside the tolerance.
pub fn verify(
    body: &[u8],
    header: &str,
    secret: &str,
    now: i64,
    tolerance: i64,
) -> Result<(), Error> {
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for entry in header.split(',') {
        match entry.trim().split_once('=') {
            Some(("t", value)) => timestamp = value.parse::<i64>().ok(),
            Some(("v1", value)) => signatures.extend(hex::decode(value).ok()),
            _ => {}
        }
    }
    let timestamp =
        timestamp.ok_or_else(|| Error::InvalidSignature("the header has no timestamp".into()))?;
    if now.abs_diff(timestamp) > tolerance.unsigned_abs() {
        return Err(Error::InvalidSignature(format!(
            "it was signed {}s from now, more than the {tolerance}s allowed",
            now.saturating_sub(timestamp)
        )));
    }
    let signed = mac(secret, timestamp, body);
    if signatures
        .iter()
        .any(|signature| signed.clone().verify_slice(signature).is_ok())
    {
        Ok(())
    } else {
        Err(Error::InvalidSignature("no v1 signature matches".into()))
    }
}

/// The `Stripe-Signature` header Stripe would send for `body` at `timestamp`, for tests and for
/// replaying recorded webhooks.
///
/// ```
/// let header = laravel_ticketing::sign_stripe_webhook(b"{}", "whsec_test", 1_800_000_000);
/// assert!(header.starts_with("t=1800000000,v1="));
/// ```
#[must_use]
pub fn sign(body: &[u8], secret: &str, timestamp: i64) -> String {
    let signature = hex::encode(mac(secret, timestamp, body).finalize().into_bytes());
    format!("t={timestamp},v1={signature}")
}

fn mac(secret: &str, timestamp: i64, body: &[u8]) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac
}

/// Read a Stripe event into a [`Webhook`]: the checkout and refund events the package handles,
/// and `None` for the rest. An event is the package's only for a session it opened, or that
/// session's payment, which name their order in metadata: a session of a Payment Link or another
/// integration on the account pays or releases nothing, whatever its `client_reference_id`, and an
/// event of an account connected to the platform is that account's.
///
/// ```
/// let webhook = laravel_ticketing::parse_stripe_event(br#"{"id":"evt_1","type":"customer.created","data":{"object":{}}}"#).unwrap();
/// assert_eq!(webhook.event, None);
/// ```
///
/// # Errors
///
/// Fails when the body isn't a Stripe event.
pub fn parse(body: &[u8]) -> laravel::Result<Webhook> {
    let event: Value = serde_json::from_slice(body)?;
    let (Some(id), Some(kind)) = (event["id"].as_str(), event["type"].as_str()) else {
        return Err(laravel::abort_with(400, "the body isn't a Stripe event"));
    };
    let object = &event["data"]["object"];
    let text = |key: &str| object[key].as_str().map(str::to_owned);
    let order_id = (object["metadata"][ORDER].as_str()).and_then(|id| id.parse::<i64>().ok());
    let opened = order_id.is_some() && event["account"].is_null();
    let session = || text("id").unwrap_or_default();
    let money = |amount: &str| {
        (object[amount].as_i64())
            .zip(text("currency"))
            .map(|(amount, currency)| Money::new(amount, currency))
    };
    let paid = |object: &Value| {
        matches!(
            object["payment_status"].as_str(),
            Some("paid" | "no_payment_required")
        )
    };
    let payment = match kind {
        "checkout.session.completed" if opened && paid(object) => Some(PaymentEvent::Paid {
            session_id: session(),
            payment_id: text("payment_intent"),
            order_id,
            amount: money("amount_total"),
        }),
        "checkout.session.async_payment_succeeded" if opened => Some(PaymentEvent::Paid {
            session_id: session(),
            payment_id: text("payment_intent"),
            order_id,
            amount: money("amount_total"),
        }),
        "checkout.session.expired" if opened => Some(PaymentEvent::Expired {
            session_id: session(),
            order_id,
        }),
        "charge.refunded" if opened => {
            text("payment_intent").map(|payment_id| PaymentEvent::Refunded {
                payment_id,
                amount_refunded: money("amount_refunded"),
            })
        }
        "refund.failed" if opened => {
            text("id").map(|refund_id| PaymentEvent::RefundFailed { refund_id })
        }
        _ => None,
    };
    Ok(Webhook {
        id: id.to_owned(),
        gateway: "stripe".into(),
        kind: kind.to_owned(),
        event: payment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_any_matching_v1_and_ignores_other_schemes() {
        let good = sign(b"body", "secret", 100);
        let v1 = good.split_once(",v1=").unwrap().1;
        let header = format!("t=100,v0=deadbeef,v1=00ff,v1={v1},secret=whsec_*");
        assert!(verify(b"body", &header, "secret", 100, 300).is_ok());
        assert!(verify(b"body!", &header, "secret", 100, 300).is_err());
        assert!(verify(b"body", &header, "other", 100, 300).is_err());
        assert!(verify(b"body", "v1=00", "secret", 100, 300).is_err());
    }

    #[test]
    fn refuses_timestamps_at_the_ends_of_time() {
        for t in [i64::MIN, i64::MIN + 100, i64::MAX] {
            let header = format!("t={t},v1=00");
            assert!(verify(b"body", &header, "secret", 100, 300).is_err());
        }
    }

    #[test]
    fn keeps_its_secret_out_of_debug_output() {
        let stripe = format!("{:?}", Stripe::new("sk_live_secret"));
        assert!(!stripe.contains("sk_live_secret"), "{stripe}");
        let config = format!(
            "{:?}",
            StripeConfig {
                secret: Some("sk_live_secret".into()),
                webhook_secret: Some("whsec_secret".into()),
                webhook_path: "/stripe/webhook".into(),
                webhook_tolerance: std::time::Duration::from_secs(300).into(),
                api_base: "https://api.stripe.com".into(),
            }
        );
        assert!(!config.contains("secret\""), "{config}");
    }

    #[test]
    fn reads_the_events_it_handles() {
        let completed = br#"{"id":"evt_1","type":"checkout.session.completed","data":{"object":{"id":"cs_1","payment_intent":"pi_1","payment_status":"paid","amount_total":9800,"currency":"usd","client_reference_id":"42","metadata":{"ticketing_order_id":"42"}}}}"#;
        let webhook = parse(completed).unwrap();
        assert_eq!(
            webhook.event,
            Some(PaymentEvent::Paid {
                session_id: "cs_1".into(),
                payment_id: Some("pi_1".into()),
                order_id: Some(42),
                amount: Some(Money::usd(9800)),
            })
        );
        let unpaid = br#"{"id":"evt_2","type":"checkout.session.completed","data":{"object":{"id":"cs_1","payment_status":"unpaid","metadata":{"ticketing_order_id":"42"}}}}"#;
        assert_eq!(parse(unpaid).unwrap().event, None);
        // A session it didn't open, or another account's, is none of its business...
        let link = br#"{"id":"evt_4","type":"checkout.session.completed","data":{"object":{"id":"cs_2","payment_status":"paid","client_reference_id":"42"}}}"#;
        assert_eq!(parse(link).unwrap().event, None);
        let connected = br#"{"id":"evt_5","type":"checkout.session.completed","account":"acct_1","data":{"object":{"id":"cs_3","payment_status":"paid","metadata":{"ticketing_order_id":"42"}}}}"#;
        assert_eq!(parse(connected).unwrap().event, None);
        let refunded = br#"{"id":"evt_3","type":"charge.refunded","data":{"object":{"id":"ch_1","payment_intent":"pi_1","amount_refunded":1500,"currency":"usd","metadata":{"ticketing_order_id":"42"}}}}"#;
        assert_eq!(
            parse(refunded).unwrap().event,
            Some(PaymentEvent::Refunded {
                payment_id: "pi_1".into(),
                amount_refunded: Some(Money::usd(1500))
            })
        );
        let theirs = br#"{"id":"evt_6","type":"charge.refunded","data":{"object":{"id":"ch_2","payment_intent":"pi_2","amount_refunded":1500,"currency":"usd"}}}"#;
        assert_eq!(parse(theirs).unwrap().event, None);
        let failed = br#"{"id":"evt_7","type":"refund.failed","data":{"object":{"id":"re_1","object":"refund","status":"failed","metadata":{"ticketing_order_id":"42"}}}}"#;
        assert_eq!(
            parse(failed).unwrap().event,
            Some(PaymentEvent::RefundFailed {
                refund_id: "re_1".into()
            })
        );
    }
}
