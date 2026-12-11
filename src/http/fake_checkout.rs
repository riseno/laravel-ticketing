use laravel::prelude::*;
use laravel::view::Html;

use crate::payments::fake;
use crate::services::checkout::Urls;
use crate::{Event, LineKind, Order, OrderStatus, Webhooks};

/// `GET /ticketing/fake-checkout/{session}`, where the fake gateway sends a buyer outside
/// production: the order, and buttons that pay or cancel its session as Stripe's checkout would.
pub(crate) async fn show(Params(session): Params<String>) -> laravel::Result<Html> {
    let order = order(&session).await?;
    let event = Event::find_or_fail(order.event_id).await?;
    // Its lines, as Stripe's checkout would show them: what's sold, the discount, fees and taxes...
    let lines: String = (order.lines().get().await?.iter())
        .map(|line| {
            let name = match line.kind {
                LineKind::Tax if line.inclusive => {
                    format!("{} {}%, included", line.description, line.percent)
                }
                LineKind::Tax => format!("{} {}%", line.description, line.percent),
                _ if line.quantity > 1 => format!("{} × {}", line.quantity, line.description),
                _ => line.description.clone(),
            };
            let indent = if line.parent.is_some() {
                " style=\"padding-left: 1.5rem\""
            } else {
                ""
            };
            format!(
                "<tr><td{indent}>{}</td><td>{}</td></tr>\n",
                escape(&name),
                line.amount
            )
        })
        .collect();
    let action = format!("{}/{}", fake::CHECKOUT, escape(&session));
    let buttons = if order.status == OrderStatus::Pending {
        format!(
            r#"<form method="post" action="{action}/pay"><button>Pay {total}</button></form>
<form method="post" action="{action}/cancel"><button>Cancel</button></form>"#,
            total = order.total,
        )
    } else {
        format!("<p>This order is {}.</p>", order.status.as_str())
    };
    Ok(Html::raw(format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>Fake checkout</title>
<body style="font: 16px/1.5 system-ui, sans-serif; max-width: 32rem; margin: 2rem auto">
<h1>Fake checkout</h1>
<p>Order {id}: {quantity} tickets for {event}.</p>
<table>
{lines}<tr><th>Total</th><th>{total}</th></tr>
</table>
<p>This is the fake gateway's page, which takes no money: paying sends the webhook a Stripe payment would.</p>
{buttons}
</body>
</html>"#,
        id = order.id,
        quantity = order.quantity,
        event = escape(&event.name),
        total = order.total,
    )))
}

/// `POST /ticketing/fake-checkout/{session}/pay`: pay the session, then on to its checkout's
/// success URL.
pub(crate) async fn pay(Params(session): Params<String>) -> laravel::Result<Redirect> {
    let order = order(&session).await?;
    let back = urls(&order).success;
    Webhooks::receive(fake::paid(&session, Some(order.id), Some(order.total))).await?;
    Ok(Redirect::to(back))
}

/// `POST /ticketing/fake-checkout/{session}/cancel`: expire the session, which gives the hold
/// back, then on to its checkout's cancel URL.
pub(crate) async fn cancel(Params(session): Params<String>) -> laravel::Result<Redirect> {
    let order = order(&session).await?;
    Webhooks::receive(fake::expired(&session, Some(order.id))).await?;
    Ok(Redirect::to(urls(&order).cancel))
}

/// Where the checkout that opened the order's session sends the buyer back to, or the configured
/// URLs for a session opened before orders kept them.
fn urls(order: &Order) -> Urls {
    Urls::or_configured(order.success_url.clone(), order.cancel_url.clone())
}

/// The order the fake gateway opened this session for, or a `404`.
async fn order(session: &str) -> laravel::Result<Order> {
    Order::first_where(Order::gateway_session_id.eq(session) & Order::gateway.eq("fake"))
        .await?
        .or_abort(404)
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
