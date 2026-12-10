# laravel-ticketing

Ticketing for [Laravel Rust](https://laravel.com/rust): the business defines what a ticket is, and the package sells it, from the hold to the gate, without overselling on any number of servers.

Every guarantee is the database's: a hold is one conditional `UPDATE`, a payment, a scan and a refund are each a transition guarded by the status it expects, and expiry runs on the database's clock. Any server can serve any request, and servers can be added or killed mid-checkout.

- [Install](#install)
- [At a glance](#at-a-glance)
- [Define what's for sale](#define-whats-for-sale)
- [Hold tickets](#hold-tickets)
- [Take payment](#take-payment)
- [Deliver tickets](#deliver-tickets)
- [Check tickets in](#check-tickets-in)
- [Refund and cancel](#refund-and-cancel)
- [Run a waitlist](#run-a-waitlist)
- [React to what happened](#react-to-what-happened)
- [Run on many servers](#run-on-many-servers)
- [Test your application](#test-your-application)
- [Trying it out](#trying-it-out)
- [What isn't supported yet](#what-isnt-supported-yet)

`docs/api.md` lists every public item, setting, event and error.

## Install

Requirements: Rust 1.99, `laravel-rust` 0.3.0, and PostgreSQL 13 or later or MySQL 8.0 or later in production. SQLite works for development and tests, on one server.

```toml
[dependencies]
laravel-ticketing = { git = "https://github.com/riseno/laravel-ticketing" }
```

Register the provider, implement `HasTickets` for your user, then run `migrate`:

```rust
.with_providers(|providers| {
    providers.add(laravel_ticketing::TicketingServiceProvider::new());
})
```

```rust
impl laravel_ticketing::HasTickets for User {}
```

The provider adds the `ticketing_*` tables, the Stripe webhook route, the `ticketing:*` commands, the sweeper every minute, and the outbox's publisher. The default `stripe` feature brings Stripe; without `STRIPE_SECRET` the application uses the fake gateway, which refuses to start in production.

## At a glance

```rust
use laravel::prelude::*;
use laravel_ticketing::prelude::*;

let concert = Event::create().name("Rust Fest").starts_at(starts).await?;
let ga = concert.ticket_types().create()
    .name("General admission").capacity(500).price(Money::usd(4900)).await?;
concert.promo_codes().create().code("EARLY").percent_off(20).max_uses(100).await?;

let hold = Tickets::hold(&ga, 2).for_user(&user).expires_in(10.minutes()).await?; // or Err(SoldOut)
let checkout = hold.checkout().with_promo("EARLY").await?;    // a Stripe Checkout Session
// Redirect to checkout.url. Stripe's webhook, at /stripe/webhook, issues the tickets.

let tickets = user.tickets().await?;
let payload = tickets[0].qr_code()?;                            // HMAC-signed
tickets[0].transfer_to(&friend).await?;
Tickets::check_in(&scanned).at_gate("A").await?;               // Err(AlreadyCheckedIn) the second time
order.refund().await?;
ga.waitlist().join(&user).await?;

match Tickets::hold(&ga, 2).await {
    Err(error) if matches!(Error::from_laravel(&error), Some(Error::SoldOut { .. })) => { /* offer the waitlist */ }
    result => { /* ... */ }
}
```

## Define what's for sale

Events, ticket types, pools, price tiers and promo codes are models, so the framework's builders create them and its queries find them.

```rust
let concert = Event::create().name("Rust Fest").starts_at(starts).await?;
let venue = concert.pools().create().name("Venue").capacity(800).await?;
let ga = concert.ticket_types().create()
    .name("General admission").capacity(700).price(Money::usd(4900))
    .pool(&venue).max_per_order(4).max_per_user(6)
    .await?;
let vip = concert.ticket_types().create()
    .name("VIP").capacity(150).price(Money::usd(14900)).pool(&venue)
    .await?;
```

- **Capacity**: a ticket type sells `capacity`, and a **pool** caps several types together, so the venue's 800 holds whatever the mix.
- **Timed slots** are ticket types with a start and an end, each with its own capacity: `.slot_starts_at(ten).slot_ends_at(half_past)`. A pool gives the day its limit.
- **Price tiers** price a window: `ga.price_tiers().create().name("Early bird").price(Money::usd(3900)).ends_at(cutoff)`. A type with tiers sells only while one is on, at the one that started last, by the database's clock.
- **Promo codes** take a percentage or an amount off, with optional `max_uses` and `expires_at`. Codes match without regard to case.
- **Limits**: `max_per_order` caps one hold, and `max_per_user` caps what one user holds and buys of the type, counted in the database.

## Hold tickets

A hold sets stock aside for one buyer until it's paid for, released, or runs out.

```rust
let hold = Tickets::hold(&ga, 2).for_user(&user).expires_in(10.minutes()).await?;
println!("{} held until {}", hold.quantity, hold.expires_at);
hold.release().await?; // or let it run out
```

The hold is one `UPDATE ... SET held = held + 2 WHERE capacity - sold - held >= 2`, then the same on the pool, in one transaction: zero rows is `Error::SoldOut`, which says how many are left. `expires_at` is the database's time plus the hold's length, and the sweeper releases it when the database says it's past. `Hold` is `#[must_use]`, and its type says whether it's paid: only a `Hold<Paid>` can `issue` tickets, so an unpaid hold can't become tickets.

Without `expires_in`, a hold lasts `TICKETING_HOLD_MINUTES` (10). `user.holds()` lists a user's active holds.

## Take payment

Checkout creates the order and opens a session at the gateway, and the gateway's webhook settles it.

```rust
let checkout = hold.checkout().with_promo("EARLY").email(&user.email).await?;
return Ok(Redirect::to(checkout.url));
```

- **Stripe** is the gateway when `STRIPE_SECRET` is set. Set `STRIPE_WEBHOOK_SECRET` and point an endpoint at `/stripe/webhook` (or `STRIPE_WEBHOOK_PATH`) for `checkout.session.completed`, `checkout.session.async_payment_succeeded`, `checkout.session.expired` and `charge.refunded`. In test mode, `stripe listen --forward-to localhost:8000/stripe/webhook` prints the secret.
- **Idempotent both ways**: a repeat checkout of a hold, or of an `.idempotency_key(..)`, returns the same order and session, and every call to Stripe carries a key of the order's. Each webhook is stored once under Stripe's event id, so a repeat does nothing.
- **Late payments**: a payment that lands after its hold ran out keeps its tickets while the stock is there, and is refunded automatically, with `refund_reason = "payment_after_expiry"`, when it isn't.
- **A free order**, such as with a 100% code, is paid at checkout without the gateway.
- **At a box office**: `hold.pay(Payment::offline("cash")).await?.issue().await?`.
- **Another gateway**: implement `PaymentGateway`, register it with `TicketingServiceProvider::new().gateway(..)`, and send its webhooks to `Webhooks::receive`.

## Deliver tickets

Tickets are issued when the order is paid, each with a code that a signed QR payload carries.

```rust
for ticket in user.tickets().await? {
    let payload = ticket.qr_code()?; // "T1.{id}.{code}.{hmac}": draw it as a QR code
}
let ticket = ticket.transfer_to(&friend).await?; // the old payload stops working
```

The payload is signed with HMAC-SHA256, keyed with `TICKETING_QR_KEY`, or else `APP_KEY`, which every server must share. A transfer replaces the code, and refuses a ticket that was checked in or voided, or moved on since it was loaded.

## Check tickets in

A scan admits a ticket once, however many gates and servers scan it.

```rust
match Tickets::check_in(&scanned).at_gate("North").for_event(&concert).await {
    Ok(ticket) => { /* welcome */ }
    Err(error) => match Error::from_laravel(&error) {
        Some(Error::AlreadyCheckedIn { at, gate }) => { /* used at `at`, at `gate` */ }
        _ => return Err(error),
    },
}
```

The check-in is one `UPDATE ... WHERE id = ? AND code = ? AND checked_in_at IS NULL`, stamped with the database's time. A forged, misread or replaced payload is `Error::InvalidTicket`, and a refunded one `Error::TicketVoid`.

## Refund and cancel

A refund voids the tickets, puts the stock back on sale and sends the money back; a cancellation does the first two.

```rust
let order = order.refund().await?; // OrderStatus::Refunded, or Refunding while the gateway retries
let order = order.cancel().await?; // a comp, or a refund made by hand
```

Both refuse an order with a checked-in ticket (`Error::TicketsUsed`). A refund the gateway refuses stays `Refunding` with its error, and the sweeper sends it again with the same idempotency key. A refund made in Stripe's dashboard arrives as `charge.refunded` and voids the tickets too.

## Run a waitlist

The waitlist offers stock that comes back to the people in line, oldest first, as a short hold.

```rust
let entry = ga.waitlist().join(&user).quantity(2).await?;
let place = ga.waitlist().position(&user).await?;
ga.waitlist().leave(&user).await?;
```

Stock comes back when a hold expires or is released, or an order is refunded or cancelled, and the same transaction offers it to the head of the line, so nobody outside the line takes it first. The offer is a hold for `TICKETING_WAITLIST_HOLD_MINUTES` (15) and a `WaitlistOffered` event; `user.holds()` finds it. The line is strict: the head waits for as many as it asked for.

## React to what happened

The domain events are written to an outbox in the transaction that made the change, and published as Laravel events.

```rust
#[listener(queued)]
async fn email_ticket(issued: Event<TicketIssued>) -> laravel::Result<()> {
    Inbox::once("email-ticket", &issued.id, async || {
        // Email ticket issued.ticket_id...
        Ok(())
    })
    .await?;
    Ok(())
}
```

`TicketsHeld`, `HoldExpired`, `HoldReleased`, `OrderPaid`, `TicketIssued`, `TicketTransferred`, `TicketCheckedIn`, `OrderRefunded`, `OrderCancelled` and `WaitlistOffered` each carry an `id`. A tick publishes them every second on every server and queue worker, and `ticketing:outbox:publish` does it once. A crash between the commit and the publish leaves the row to publish later, so nothing is lost; a crash between the publish and its mark publishes it again, so delivery is at least once, and `Inbox::once` makes a consumer act on each id once.

## Run on many servers

The database is the only thing servers share, so any of them can serve any request and any can stop.

| Race | What decides it |
| --- | --- |
| Buyers for the last tickets | `UPDATE ... WHERE capacity - sold - held >= n`, on the type and its pool, backed by `CHECK (sold + held <= capacity)` |
| A promo code's last use | `UPDATE ... SET uses = uses + 1 WHERE uses < max_uses` |
| A user's limit | a unique `(ticket_type_id, user_id)` row, `UPDATE ... WHERE quantity + n <= max` |
| A payment as its hold expires | both move the hold with `WHERE status = 'active'`, the hold's row locked first |
| Duplicate and out-of-order webhooks | the gateway's event id as primary key, and status-guarded transitions; one that arrives too early is retried |
| Duplicate checkouts | `orders.hold_id` unique, `ticketing_idempotency_keys`, Stripe's `Idempotency-Key` |
| Two gates, one ticket | `UPDATE ... WHERE checked_in_at IS NULL` |
| Sweepers and publishers on every server | each row claimed by a conditional update with a lease, and found with `FOR UPDATE SKIP LOCKED` on PostgreSQL and MySQL |
| Clock skew | expiry written and compared with the database's clock |

`ticketing:sweep` runs every minute in the scheduler. It's safe on every server at once, so it doesn't need `on_one_server`. A server that stops mid-checkout leaves its hold and order in the database: the buyer's retry on another server finds the order and the same Stripe session, and Stripe's webhook names the order even if the session's id was never saved.

`TICKETING_BATCH_HOLDS=true` funnels each server's holds of a ticket type through one task that writes them in batches, a transaction with a savepoint per hold. The database still enforces every limit, so servers with it on and off can share a database.

SQLite is for development and tests: it allows one writer at a time, which keeps it correct but serializes every server.

The load test runs three instances in one process on PostgreSQL 16, in CI's `load` job: `cargo test --release --features laravel/database-postgres --test distributed load -- --ignored --nocapture`, with `TEST_DATABASE_URL` set. On a GitHub runner, 9,999 buyers raced for 2,000 tickets:

| Batching | Time | Holds per second | Held | Oversold |
| --- | --- | --- | --- | --- |
| off | 4.22 s | 2,369 | 2,000 | 0 |
| on | 4.14 s | 2,417 | 2,000 | 0 |

The database is the limit here, so the batcher gains little: each hold still costs its own savepoint.

## Test your application

`FakeGateway` stands in for Stripe, and its webhooks go through the same code a real payment does.

```rust
let gateway = FakeGateway::new();
let app = Application::configure()
    .with_providers(|providers| providers.add(TicketingServiceProvider::new().gateway(gateway.clone())))
    .create();

let checkout = hold.checkout().await?;
gateway.pay(&checkout.session_id).await?;              // checkout.session.completed
Webhooks::receive(gateway.refunded_webhook(&id)).await?; // charge.refunded
assert_eq!(gateway.refunds().len(), 1);
```

`gateway.fail(true)` makes every call fail, as an outage would. `sign_stripe_webhook` signs a recorded Stripe payload for the webhook route. `Outbox::publish()` publishes the events a test waits for, with `event::fake()` to record them.

The package's own suite runs several `Application`s on one database, as separate servers: `cargo test` on SQLite, and on PostgreSQL or MySQL with `TEST_DATABASE_URL` and the driver's feature, as CI does.

## Trying it out

`examples/ticketing-demo` is a small box office: an event page, holds, Stripe Checkout in test mode (or the fake without keys), the webhook, my tickets with QR codes, and a check-in page. `tests/demo.rs` walks through it, and CI builds it.

```shell
cargo run --example ticketing-demo -- key:generate
cargo run --example ticketing-demo -- migrate
cargo run --example ticketing-demo -- serve
```

Open `http://localhost:8000`, sign in with a name, hold tickets, pay with the code `EARLY`, then paste a ticket's payload into the check-in page twice. For Stripe test mode, put `STRIPE_SECRET=sk_test_...` and `STRIPE_WEBHOOK_SECRET=whsec_...` in `.env`, and run `stripe listen --forward-to localhost:8000/stripe/webhook`.

## What isn't supported yet

Reserved seating with seat maps, a waiting room for ticket rushes, bundles, partial refunds, and refunds of single tickets.

## License

MIT
