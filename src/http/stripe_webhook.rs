use laravel::config::Section;
use laravel::prelude::*;
use serde_json::{Value, json};

use crate::payments::{is_for, parse, verify};
use crate::{Error, Received, StripeConfig, Webhooks};

/// `POST /stripe/webhook`, or `STRIPE_WEBHOOK_PATH`: verify Stripe's signature, then store and
/// handle the event once. A webhook stored before answers `200` again, and one the database can't
/// store answers `500`, so Stripe sends it again. An event of another application on the account,
/// by its `STRIPE_PREFIX`, is ignored.
///
/// ```no_run
/// // The provider registers the route, outside the `web` group's session and CSRF check:
/// laravel::Application::configure().with_providers(|providers| {
///     providers.add(laravel_ticketing::TicketingServiceProvider::new());
/// });
/// ```
///
/// # Errors
///
/// Answers `400` for a signature that doesn't match or a body that isn't an event.
pub async fn stripe_webhook(
    config: Section<StripeConfig>,
    request: Request,
) -> laravel::Result<Json<Value>> {
    let secret = config
        .webhook_secret
        .as_deref()
        .ok_or(Error::NotConfigured(
            "set STRIPE_WEBHOOK_SECRET to the webhook endpoint's signing secret, whsec_...",
        ))?;
    let body = request.content().or_abort(400)?;
    let header = request.header("stripe-signature").or_abort(400)?;
    let tolerance = i64::try_from(config.webhook_tolerance.as_secs()).unwrap_or(i64::MAX);
    verify(
        body,
        header,
        secret,
        laravel::now().timestamp().as_second(),
        tolerance,
    )?;
    let webhook = parse(body)?;
    let received = if is_for(body, config.prefix()) {
        Webhooks::receive(webhook).await?
    } else {
        Received::Ignored
    };
    Ok(Json(
        json!({ "received": true, "result": format!("{received:?}") }),
    ))
}
