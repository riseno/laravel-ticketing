//! The demo's user, routes and handlers.

use laravel::auth::{Auth, Authenticatable, Authenticated, RememberToken};
use laravel::foundation::ApplicationBuilder;
use laravel::hash::PasswordHash;
use laravel::model::{self, create, model};
use laravel::prelude::*;
use laravel::time::Timestamp;
use laravel::view::View;
use laravel_ticketing::prelude::*;
use laravel_ticketing::{FakeGateway, TicketingServiceProvider};
use qrcode::QrCode;
use qrcode::render::svg;

laravel::db::migrations!(pub fn migrations = "examples/ticketing-demo/migrations");

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_envs([
            ("APP_ENV", "local"),
            ("DB_CONNECTION", "sqlite"),
            (
                "DATABASE_URL",
                "sqlite:ticketing-demo.sqlite?mode=rwc&journal_mode=wal",
            ),
        ])
        .with_providers(|providers| {
            providers.add(TicketingServiceProvider::new());
        })
        .with_migrations(migrations())
        .with_auth(|auth, _| {
            auth.session::<model::Users<User>>();
        })
        .with_views(|views, _| {
            views.namespace("demo", laravel::embed!("examples/ticketing-demo/views"));
        })
        // The sweeper is safe on every server at once, so each server may run it as a tick...
        .with_ticks(|ticks, _| {
            ticks
                .every(5.seconds(), async || Tickets::sweep().await.map(drop))
                .name("demo:sweep");
        })
        .with_routing(|routing, _| {
            routing.web(routes);
        })
}

#[model]
#[derive(Authenticatable)]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    #[serde(skip)]
    pub password: PasswordHash,
    #[serde(skip)]
    pub remember_token: Option<RememberToken>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl HasTickets for User {}

fn routes(route: &mut Router) {
    route.get("/", index);
    route.post("/login", login);
    route.get("/check-in", check_in_page);
    route.post("/check-in", check_in);
    route.get("/ticketing/fake-checkout/{session}", fake_checkout);
    route.post("/ticketing/fake-checkout/{session}", fake_pay);
    route.post("/holds", hold);
    route.get("/holds/{hold}", show_hold);
    route.post("/holds/{hold}/checkout", checkout);
    route.post("/holds/{hold}/release", release);
    route.post("/waitlist/{ticket_type}", join_waitlist);
    route.get("/tickets", tickets);
}

/// The demo's event: general admission and VIP sharing the venue, an early-bird tier, and the
/// `EARLY` promo code. Made on the first visit.
async fn rust_fest() -> laravel::Result<Event> {
    if let Some(concert) = Event::first_where(Event::name.eq("Rust Fest")).await? {
        return Ok(concert);
    }
    let concert = Event::create()
        .name("Rust Fest")
        .starts_at(laravel::now().plus(30.days()).timestamp())
        .await?;
    let venue = concert.pools().create().name("Venue").capacity(110).await?;
    let ga = concert
        .ticket_types()
        .create()
        .name("General admission")
        .capacity(100)
        .price(Money::usd(4900))
        .pool(&venue)
        .max_per_order(4)
        .await?;
    concert
        .ticket_types()
        .create()
        .name("VIP")
        .capacity(20)
        .price(Money::usd(14900))
        .pool(&venue)
        .max_per_order(2)
        .await?;
    ga.price_tiers()
        .create()
        .name("Early bird")
        .price(Money::usd(3900))
        .ends_at(laravel::now().plus(7.days()).timestamp())
        .await?;
    ga.price_tiers()
        .create()
        .name("Regular")
        .price(Money::usd(4900))
        .starts_at(laravel::now().plus(7.days()).timestamp())
        .await?;
    concert
        .promo_codes()
        .create()
        .code("EARLY")
        .percent_off(20)
        .max_uses(50)
        .await?;
    Ok(concert)
}

/// `GET /`: the event, what's left of each ticket type, and the user's holds.
pub async fn index(auth: Auth<User>) -> laravel::Result<View> {
    let concert = rust_fest().await?;
    let types = concert
        .ticket_types()
        .order_by(TicketType::id)
        .get()
        .await?;
    let mut rows = Vec::new();
    for ticket_type in &types {
        rows.push(serde_json::json!({
            "id": ticket_type.id,
            "name": ticket_type.name,
            "available": ticket_type.available(),
            "price": ticket_type.current_price().await?.map(|price| price.to_string()),
        }));
    }
    let user = auth.user().await?;
    let holds = match &user {
        Some(user) => user.holds().await?,
        None => Vec::new(),
    };
    Ok(view("demo::event", data! { concert, rows, user, holds }))
}

#[laravel::input]
#[validate(anyone)]
pub struct Login {
    #[validate(required, max_length(50))]
    pub name: String,
}

/// `POST /login`: sign in by name, as the demo has no passwords.
pub async fn login(auth: Auth<User>, Valid(input): Valid<Login>) -> laravel::Result<Redirect> {
    let email = format!(
        "{}@example.com",
        input.name.to_lowercase().replace(' ', ".")
    );
    let user = match User::first_where(User::email.eq(&email)).await? {
        Some(user) => user,
        None => {
            create!(User {
                name: input.name,
                email,
                password: laravel::str::random(32),
            })
            .await?
        }
    };
    auth.login(&user).await?;
    Ok(Redirect::to("/"))
}

#[laravel::input]
#[validate(authenticated)]
pub struct HoldTickets {
    #[validate(required)]
    pub ticket_type_id: i64,
    #[validate(required)]
    pub quantity: i64,
}

/// `POST /holds`: hold tickets for ten minutes, or say why not.
pub async fn hold(
    user: Authenticated<User>,
    Valid(input): Valid<HoldTickets>,
) -> laravel::Result<Redirect> {
    let ticket_type = TicketType::find_or_fail(input.ticket_type_id).await?;
    match Tickets::hold(&ticket_type, input.quantity)
        .for_user(&*user)
        .await
    {
        Ok(hold) => Ok(Redirect::to(format!("/holds/{}", hold.id))),
        Err(error) => refused(error),
    }
}

/// Back to the page with the refusal's message, or the error itself when it isn't one.
fn refused(error: laravel::Error) -> laravel::Result<Redirect> {
    match Error::from_laravel(&error) {
        Some(refusal) => Ok(Redirect::back().with("status", refusal.to_string())),
        None => Err(error),
    }
}

/// The user's active hold with this id.
async fn their_hold(user: &User, id: i64) -> laravel::Result<Hold> {
    let hold = Hold::find_active(id).await?.or_abort(404)?;
    laravel::abort_if(hold.user_id != Some(user.id), 404)?;
    Ok(hold)
}

/// `GET /holds/{hold}`: the hold, until when, and checkout.
pub async fn show_hold(
    user: Authenticated<User>,
    Params(id): Params<i64>,
) -> laravel::Result<View> {
    let hold = their_hold(&user, id).await?;
    let ticket_type = TicketType::find_or_fail(hold.ticket_type_id).await?;
    let subtotal = hold.subtotal.to_string();
    Ok(view("demo::hold", data! { hold, ticket_type, subtotal }))
}

#[laravel::input]
#[validate(authenticated)]
pub struct CheckoutForm {
    pub promo: Option<String>,
}

/// `POST /holds/{hold}/checkout`: on to Stripe Checkout, or to the fake's page.
pub async fn checkout(
    user: Authenticated<User>,
    Params(id): Params<i64>,
    Valid(input): Valid<CheckoutForm>,
) -> laravel::Result<Redirect> {
    let hold = their_hold(&user, id).await?;
    let mut checkout = hold.checkout().email(&user.email);
    if let Some(code) = input.promo.filter(|code| !code.trim().is_empty()) {
        checkout = checkout.with_promo(code);
    }
    match checkout.await {
        Ok(session) => Ok(Redirect::to(session.url)),
        Err(error) => refused(error),
    }
}

/// `POST /holds/{hold}/release`: give the tickets back.
pub async fn release(
    user: Authenticated<User>,
    Params(id): Params<i64>,
) -> laravel::Result<Redirect> {
    their_hold(&user, id).await?.release().await?;
    Ok(Redirect::to("/").with("status", "Released."))
}

/// `POST /waitlist/{ticket_type}`: wait for tickets that come back.
pub async fn join_waitlist(
    user: Authenticated<User>,
    Params(id): Params<i64>,
) -> laravel::Result<Redirect> {
    let ticket_type = TicketType::find_or_fail(id).await?;
    ticket_type.waitlist().join(&*user).await?;
    let place = ticket_type.waitlist().position(&*user).await?;
    let status = match place {
        Some(place) => format!(
            "You're number {place} on the {} waitlist.",
            ticket_type.name
        ),
        None => "Tickets came back: they're held for you below.".to_owned(),
    };
    Ok(Redirect::to("/").with("status", status))
}

/// `GET /ticketing/fake-checkout/{session}`: the fake gateway's payment page, without Stripe keys.
pub async fn fake_checkout(Params(session_id): Params<String>) -> laravel::Result<View> {
    let order = Order::first_where(Order::gateway_session_id.eq(&session_id))
        .await?
        .or_abort(404)?;
    let total = order.total.to_string();
    Ok(view(
        "demo::fake_checkout",
        data! { session_id, order, total },
    ))
}

/// `POST /ticketing/fake-checkout/{session}`: pay, which sends the webhook Stripe would.
pub async fn fake_pay(
    gateway: Inject<FakeGateway>,
    Params(session): Params<String>,
) -> laravel::Result<Redirect> {
    gateway.pay(&session).await?;
    Ok(Redirect::to("/tickets").with("status", "Paid."))
}

/// `GET /tickets`: the user's tickets, each with its QR code.
pub async fn tickets(user: Authenticated<User>) -> laravel::Result<View> {
    let mut cards = Vec::new();
    for ticket in user.tickets().await? {
        let payload = ticket.qr_code()?;
        let svg = QrCode::new(payload.as_bytes())
            .map_err(|error| laravel::Error::msg(error.to_string()))?
            .render::<svg::Color<'_>>()
            .min_dimensions(180, 180)
            .build();
        cards.push(serde_json::json!({
            "id": ticket.id,
            "payload": payload,
            // An image of the SVG: `#` would end the data URL...
            "qr": format!("data:image/svg+xml;utf8,{}", svg.replace('#', "%23")),
            "checked_in_at": ticket.checked_in_at,
            "gate": ticket.checked_in_gate,
        }));
    }
    Ok(view("demo::tickets", data! { tickets => cards }))
}

/// `GET /check-in`: the gate's scanner, as a form.
pub async fn check_in_page() -> View {
    view("demo::check_in", ())
}

#[laravel::input]
#[validate(anyone)]
pub struct Scan {
    #[validate(required)]
    pub payload: String,
    #[validate(required)]
    pub gate: String,
}

/// `POST /check-in`: admit the ticket once, and say why not the second time.
pub async fn check_in(Valid(scan): Valid<Scan>) -> laravel::Result<Redirect> {
    let concert = rust_fest().await?;
    match concert.check_in(&scan.payload).at_gate(&scan.gate).await {
        Ok(ticket) => Ok(Redirect::back().with(
            "status",
            format!(
                "Welcome! Ticket {} admitted at gate {}.",
                ticket.id, scan.gate
            ),
        )),
        Err(error) => refused(error),
    }
}
