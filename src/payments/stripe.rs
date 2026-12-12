//! Stripe: Checkout Sessions, refunds, and the signed webhook, through Laravel's HTTP client, so
//! `client::fake()` answers it in tests.

use std::fmt;

use async_trait::async_trait;
use hmac::{Hmac, KeyInit, Mac};
use laravel::http::client;
use laravel::time::Timestamp;
use serde_json::Value;
use sha2::Sha256;

use super::{CheckoutRequest, GatewaySession, PaymentEvent, PaymentGateway, Webhook};
use crate::models::order;
use crate::{Error, LineKind, Money, Order, OrderLine, StripeConfig};

/// The metadata key that names the order of a session the package opened. A buyer can't set
/// metadata, as they can a Payment Link's `client_reference_id`, so only it is trusted.
const ORDER: &str = "ticketing_order_id";

/// The metadata key that names the application, by its `STRIPE_PREFIX`, on an account it shares.
const PREFIX: &str = "ticketing_prefix";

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
        match self.send(path, idempotency_key, form).await? {
            Ok(body) => Ok(body),
            Err((_, message)) => Err(Error::Gateway(message).into()),
        }
    }

    /// Post the form with the idempotency key, prefixed with `STRIPE_PREFIX`, and return Stripe's
    /// answer, or the status and message of its refusal.
    async fn send(
        &self,
        path: &str,
        idempotency_key: &str,
        form: Vec<(String, String)>,
    ) -> laravel::Result<Result<Value, (u16, String)>> {
        let key = match prefix() {
            Some(prefix) => format!("{prefix}-{idempotency_key}"),
            None => idempotency_key.to_owned(),
        };
        let response = client::post(format!("{}{path}", self.api_base))
            .token(&self.secret)
            .header("idempotency-key", key)
            .form(form)
            .await?;
        Ok(answer(&response))
    }

    /// Get the object at `path`, or the status and message of Stripe's refusal.
    async fn get(&self, path: &str) -> laravel::Result<Result<Value, (u16, String)>> {
        let response = client::get(format!("{}{path}", self.api_base))
            .token(&self.secret)
            .await?;
        Ok(answer(&response))
    }
}

/// Stripe's answer, or the status and message of its refusal.
fn answer(response: &client::Response) -> Result<Value, (u16, String)> {
    let body: Value = response.json().unwrap_or(Value::Null);
    if !response.successful() {
        let message = body["error"]["message"]
            .as_str()
            .map_or_else(|| format!("status {}", response.status()), str::to_owned);
        return Err((response.status().as_u16(), format!("Stripe: {message}")));
    }
    Ok(body)
}

/// The application's `STRIPE_PREFIX`, if it has one.
fn prefix() -> Option<String> {
    let config = laravel::config();
    config.section::<StripeConfig>().prefix().map(str::to_owned)
}

/// The metadata fields that name the order, and the application when it has a prefix, under
/// `object`, such as `metadata` or `payment_intent_data[metadata]`.
fn metadata(object: &str, order: i64) -> Vec<(String, String)> {
    let mut fields = vec![field(&format!("{object}[{ORDER}]"), order)];
    fields.extend(prefix().map(|prefix| field(&format!("{object}[{PREFIX}]"), prefix)));
    fields
}

const MINUTE: i64 = 60;

/// When the session closes, in seconds since the epoch: when the hold runs out, but Stripe wants
/// 30 minutes to a day from when the session opens. Counted from when the order was made, at
/// least 40 minutes after it, or 31 minutes from `now` for an order whose first checkout came
/// later.
fn expires_at(request: &CheckoutRequest, now: i64) -> i64 {
    let made = request.order.created_at.as_second();
    let soonest = (made + 40 * MINUTE).max(now + 31 * MINUTE);
    let latest = (made + 24 * 60 * MINUTE - MINUTE).max(soonest);
    request.expires_at.as_second().clamp(soonest, latest)
}

/// Keep `at`, in seconds since the epoch, as when the order's session closes, as
/// [`order::keep_checkout_expires_at`] does, and return what's kept, in seconds.
async fn keep(order: i64, at: i64, before: Option<i64>) -> laravel::Result<i64> {
    let before = before.map(Timestamp::from_second).transpose()?;
    let kept = order::keep_checkout_expires_at(order, Timestamp::from_second(at)?, before).await?;
    Ok(kept.as_second())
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
        let items = items(request)?;
        let form = |expires_at: i64| {
            let mut form = vec![
                field("mode", "payment"),
                field("success_url", &request.success_url),
                field("cancel_url", &request.cancel_url),
                field("client_reference_id", order.id),
                field("expires_at", expires_at),
            ];
            for (n, (name, quantity, unit_amount)) in items.iter().enumerate() {
                let item = |key: &str| format!("line_items[{n}]{key}");
                form.extend([
                    field(&item("[quantity]"), quantity),
                    field(
                        &item("[price_data][currency]"),
                        order.total.stripe_currency(),
                    ),
                    field(&item("[price_data][unit_amount]"), unit_amount),
                    field(&item("[price_data][product_data][name]"), name),
                ]);
            }
            form.extend(metadata("metadata", order.id));
            form.extend(metadata("payment_intent_data[metadata]", order.id));
            if let Some(email) = &order.email {
                form.push(field("customer_email", email));
            }
            form
        };
        // The first checkout's time, kept on the order, so a retry after a crash sends what the
        // first sent, as Stripe's idempotency key needs...
        let now = laravel::now().timestamp().as_second();
        let at = expires_at(request, now);
        let first = match order.checkout_expires_at {
            Some(first) => first.as_second(),
            None => keep(order.id, at, None).await?,
        };
        let (path, key) = ("/v1/checkout/sessions", &request.idempotency_key);
        let session = match self.send(path, key, form(first)).await? {
            Ok(session) => session,
            // ...unless Stripe refused it as too soon for a new session, so the first never
            // reached Stripe, and a new time opens the session...
            Err((400, message)) if first < now + 30 * MINUTE => {
                tracing::info!(order = order.id, %message, "Stripe refused the first checkout's time; asking with a new one");
                let again = keep(order.id, at, Some(now + 30 * MINUTE)).await?;
                self.post(path, key, form(again)).await?
            }
            Err((_, message)) => return Err(Error::Gateway(message).into()),
        };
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
        let path = format!("/v1/checkout/sessions/{session}");
        let message = match self
            .send(&format!("{path}/expire"), &key, Vec::new())
            .await?
        {
            Ok(_) => return Ok(()),
            Err((400..=499, message)) => message,
            Err((_, message)) => return Err(Error::Gateway(message).into()),
        };
        // Stripe expires only an open session: one that's complete was paid, though its webhook
        // may not have come yet, and one that's expired, or that Stripe doesn't have, can't be...
        match self.get(&path).await? {
            Ok(found) if found["status"] == "complete" => {
                Err(Error::PaidElsewhere { order: order.id }.into())
            }
            Ok(found) if found["status"] == "expired" => Ok(()),
            Err((404, _)) => {
                tracing::info!(order = order.id, %message, "Stripe has no such checkout session");
                Ok(())
            }
            Ok(_) => Err(Error::Gateway(message).into()),
            Err((_, message)) => Err(Error::Gateway(message).into()),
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
        let mut form = vec![
            field("payment_intent", payment),
            field("amount", amount.to_stripe_amount()?),
        ];
        form.extend(metadata("metadata", order.id));
        let refund = self.post("/v1/refunds", idempotency_key, form).await?;
        refund["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| Error::Gateway("Stripe answered a refund without an id".into()).into())
    }
}

/// The most line items Stripe takes in a session.
const ITEMS: usize = 100;

/// The session's line items, as (name, quantity, unit amount in Stripe's units): each ticket,
/// seat or bundle line, less its discount, each fee the buyer pays, and the taxes added to them,
/// a line a rate. The prices' own taxes are in them. A line shows its quantity at its unit price
/// when that's what it comes to and Stripe takes it, else one of its amount. When an item is an
/// amount Stripe doesn't take, or they don't come to the total, or are more than Stripe takes, one
/// line of the total: what Stripe charges is always the order's total, as the payment's amount
/// check needs.
fn items(request: &CheckoutRequest) -> laravel::Result<Vec<(String, i64, i64)>> {
    let total = request.order.total.to_stripe_amount()?;
    let whole = vec![(request.description.clone(), 1, total)];
    let Some(items) = lines(&request.lines) else {
        return Ok(whole);
    };
    let charged: i64 = (items.iter())
        .map(|(_, quantity, unit)| quantity * unit)
        .sum();
    Ok(
        if items.is_empty() || items.len() > ITEMS || charged != total {
            whole
        } else {
            items
        },
    )
}

/// The items of `lines`, or `None` when one is an amount Stripe doesn't take, such as a seat at
/// 5.125 KWD.
fn lines(lines: &[OrderLine]) -> Option<Vec<(String, i64, i64)>> {
    let parent = |line: &OrderLine| {
        line.parent
            .and_then(|parent| lines.iter().find(|up| up.number == parent))
    };
    let mut items = Vec::new();
    let sold = |line: &&OrderLine| {
        line.counts() && !matches!(line.kind, LineKind::Discount | LineKind::Tax)
    };
    for line in lines.iter().filter(sold) {
        // Its discount, or its bundle's ticket lines'...
        let off: i64 = (lines.iter())
            .filter(|off| off.kind == LineKind::Discount)
            .filter(|off| {
                parent(off)
                    .is_some_and(|on| on.number == line.number || on.parent == Some(line.number))
            })
            .map(|off| off.amount.amount)
            .sum();
        let amount = Money {
            amount: line.amount.amount + off,
            ..line.amount
        };
        if amount.is_zero() {
            continue;
        }
        let whole = line.unit_price.times(line.quantity).ok() == Some(amount);
        items.push(match line.unit_price.to_stripe_amount() {
            Ok(unit) if off == 0 && whole => (line.description.clone(), line.quantity, unit),
            _ if line.quantity > 1 => (
                format!("{} × {}", line.quantity, line.description),
                1,
                amount.to_stripe_amount().ok()?,
            ),
            _ => (line.description.clone(), 1, amount.to_stripe_amount().ok()?),
        });
    }
    let mut taxes: Vec<(String, i64)> = Vec::new();
    for tax in lines
        .iter()
        .filter(|line| line.kind == LineKind::Tax && line.counts())
    {
        let name = format!("{} {}%", tax.description, tax.percent);
        let amount = tax.amount.to_stripe_amount().ok()?;
        match taxes.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, sum)) => *sum += amount,
            None => taxes.push((name, amount)),
        }
    }
    items.extend(
        (taxes.into_iter())
            .filter(|(_, amount)| *amount != 0)
            .map(|(name, amount)| (name, 1, amount)),
    );
    Some(items)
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
            .map(|(amount, currency)| Money::from_stripe(amount, currency))
            .transpose()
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
            amount: money("amount_total")?,
        }),
        "checkout.session.async_payment_succeeded" if opened => Some(PaymentEvent::Paid {
            session_id: session(),
            payment_id: text("payment_intent"),
            order_id,
            amount: money("amount_total")?,
        }),
        "checkout.session.expired" if opened => Some(PaymentEvent::Expired {
            session_id: session(),
            order_id,
        }),
        "charge.refunded" if opened => match text("payment_intent") {
            Some(payment_id) => Some(PaymentEvent::Refunded {
                payment_id,
                amount_refunded: money("amount_refunded")?,
            }),
            None => None,
        },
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

/// Whether a Stripe event is this application's, for applications that share a Stripe account,
/// each with its own `STRIPE_PREFIX`: an event the package tagged with another prefix isn't, nor
/// one tagged with a prefix when `prefix` is `None`. An event without a prefix is, as sessions
/// opened before an application set its prefix have none. The webhook route checks it; an
/// application that hands [`parse_stripe_event`](crate::parse_stripe_event)'s webhooks to
/// [`Webhooks::receive`](crate::Webhooks::receive) itself checks it first.
///
/// ```
/// use laravel_ticketing::stripe_event_is_for;
///
/// let event = br#"{"id":"evt_1","type":"checkout.session.completed","data":{"object":{"metadata":{"ticketing_order_id":"7","ticketing_prefix":"shop"}}}}"#;
/// assert!(stripe_event_is_for(event, Some("shop")));
/// assert!(!stripe_event_is_for(event, Some("box-office")));
/// assert!(!stripe_event_is_for(event, None));
///
/// let untagged = br#"{"id":"evt_2","type":"checkout.session.completed","data":{"object":{"metadata":{"ticketing_order_id":"7"}}}}"#;
/// assert!(stripe_event_is_for(untagged, Some("shop")));
/// ```
#[must_use]
pub fn is_for(body: &[u8], prefix: Option<&str>) -> bool {
    let Ok(event) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    match event["data"]["object"]["metadata"][PREFIX].as_str() {
        Some(tagged) => Some(tagged) == prefix.filter(|prefix| !prefix.is_empty()),
        None => true,
    }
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
                prefix: None,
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
                amount: Some(Money::of_minor(9800, "USD").unwrap()),
            })
        );
        // Stripe's amounts are in its own units, which for krónur are hundredths...
        let krona = br#"{"id":"evt_8","type":"checkout.session.completed","data":{"object":{"id":"cs_4","payment_intent":"pi_4","payment_status":"paid","amount_total":500000,"currency":"isk","metadata":{"ticketing_order_id":"43"}}}}"#;
        assert!(matches!(
            parse(krona).unwrap().event,
            Some(PaymentEvent::Paid { amount: Some(amount), .. }) if amount == Money::of(5000, "ISK").unwrap()
        ));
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
                amount_refunded: Some(Money::of_minor(1500, "USD").unwrap())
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
