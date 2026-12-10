# API sketch

Drafted before the code, to fix the shape of the public API. `docs/api.md` is the reference for
what shipped; this file keeps the reasoning.

## The flow in one screen

```rust
use laravel_ticketing::prelude::*;

// The business defines what a ticket is: events, ticket types, pools, tiers and promo codes are
// models, created with the framework's own builders.
let concert = Event::create().name("Rust Fest").starts_at(starts).await?;
let venue = concert.pools().create().name("Venue").capacity(800).await?;
let ga = concert.ticket_types().create()
    .name("General admission").capacity(500).price(Money::usd(4900))
    .pool(&venue).max_per_order(4).max_per_user(6)
    .await?;
ga.price_tiers().create().name("Early bird").price(Money::usd(3900)).ends_at(cutoff).await?;
concert.promo_codes().create().code("EARLY").percent_off(20).max_uses(100).await?;

// A hold reserves stock in one conditional UPDATE, or fails with `Error::SoldOut`.
let hold = Tickets::hold(&ga, 2).for_user(&user).expires_in(10.minutes()).await?;

// Checkout creates the order and a Stripe Checkout Session, idempotently.
let checkout = hold.checkout().with_promo("EARLY").await?;
redirect_to(&checkout.url);

// Stripe's webhook (a route the provider registers) confirms payment and issues the tickets.

let tickets = user.tickets().await?;
let payload = tickets[0].qr_code();                    // HMAC-signed, for the QR image
tickets[0].transfer_to(&friend).await?;
Tickets::check_in(&scanned).at_gate("A").await?;      // Err(AlreadyCheckedIn { at, gate })
order.refund().await?;
ga.waitlist().join(&user).await?;
```

## Concepts, and only these

| Concept | Type | Table |
| --- | --- | --- |
| An event | `Event` (model) | `ticketing_events` |
| What a ticket is | `TicketType` (model): capacity, price, limits, optional slot time, optional pool | `ticketing_ticket_types` |
| A shared limit | `Pool` (model): one capacity across several types | `ticketing_pools` |
| A price for a window | `PriceTier` (model) | `ticketing_price_tiers` |
| A discount | `PromoCode` (model) with `max_uses` | `ticketing_promo_codes` |
| Stock set aside | `Hold<Unpaid>` / `Hold<Paid>` (typestate over the `ticketing_holds` row) | `ticketing_holds` |
| What was bought | `Order` (model) | `ticketing_orders` |
| A seat in the room | `Ticket` (model) | `ticketing_tickets` |
| A queue for sold-out stock | `Waitlist`, `WaitlistEntry` (model) | `ticketing_waitlist_entries` |
| Money | `Money { amount, currency }` embedded in two columns | |
| Payment | `PaymentGateway` trait: `Stripe`, `FakeGateway` | `ticketing_webhook_events` |
| Domain events | `TicketsHeld`, `HoldExpired`, `OrderPaid`, `TicketIssued`, `TicketTransferred`, `TicketCheckedIn`, `OrderRefunded`, `WaitlistOffered` | `ticketing_outbox`, `ticketing_inbox` |
| The entry point | `Tickets`: `hold`, `check_in`, `sweep`, `stats` | |

Timed slots are ticket types with `slot_starts_at` and `slot_ends_at`: each slot has its own
capacity, and a pool gives a day its limit. A separate slot concept would duplicate every rule.

## Typestate

```rust
pub struct Hold<S = Unpaid> { .. }
impl Hold<Unpaid> { fn checkout(&self) -> Checkout; async fn release(self); async fn pay(self, Payment) -> Hold<Paid> }
impl Hold<Paid>   { async fn issue(self) -> Vec<Ticket> }
```

`issue` exists only on `Hold<Paid>`, and only `pay` makes one, so issuing an unpaid hold doesn't
compile. `Hold` is `#[must_use]`: a dropped hold keeps stock from other buyers until it expires.
The webhook runs `pay` and `issue` in one transaction; `pay` on its own (a box office, a comp) is
followed by `issue`, and the sweeper issues any paid order whose tickets a crash left unissued.

## Every guarantee is a database guarantee

| Race | Guard |
| --- | --- |
| Overselling | `UPDATE ticketing_ticket_types SET held = held + n WHERE id = ? AND capacity - sold - held >= n`, then the same on the pool, in one transaction. Zero rows is `SoldOut`. `CHECK (sold + held <= capacity)` backs it. |
| A user's limit | `ticketing_purchases (ticket_type_id, user_id)` unique, `UPDATE .. SET quantity = quantity + n WHERE quantity + n <= max` |
| A promo code's last use | `UPDATE ticketing_promo_codes SET uses = uses + 1 WHERE id = ? AND (max_uses IS NULL OR uses < max_uses)` |
| Hold expiry vs payment | Both move the hold with `WHERE status = 'active'`. The loser takes the other path: an expired hold's payment re-reserves the stock, or is refunded and recorded. |
| Duplicate webhooks | `ticketing_webhook_events.id` is Stripe's event id, the primary key |
| Duplicate checkout requests | `ticketing_idempotency_keys.key` unique, `ticketing_orders.hold_id` unique, and Stripe's `Idempotency-Key` |
| Two gates, one ticket | `UPDATE ticketing_tickets SET checked_in_at = NOW .. WHERE id = ? AND code = ? AND checked_in_at IS NULL` |
| Transfer vs check-in | the same `checked_in_at IS NULL` guard, and transfer rotates the code |
| Waitlist fairness | entries claimed oldest first with `WHERE status = 'waiting'`, stock reserved in the same transaction that released it |
| Background work | every row a sweeper or publisher works on is claimed with a conditional update, and on PostgreSQL and MySQL found with `FOR UPDATE SKIP LOCKED` |
| Time | `expires_at` is written and compared with the database's clock: `CURRENT_TIMESTAMP` on PostgreSQL, `UTC_TIMESTAMP(6)` on MySQL, `strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')` on SQLite |

## Events survive a crash

The domain events are rows in `ticketing_outbox`, written in the transaction that made the change.
A tick on every server and queue worker, and `ticketing:outbox:publish`, claim unpublished rows
with a lease, dispatch them as Laravel events (so `#[listener(queued)]` hands them to the queue),
then mark them published. A crash before the mark republishes the event: delivery is at least
once, every event has an `id`, and `Inbox::once(consumer, &event.id, ..)` makes a consumer see each
event once.

## Configuration, one line each

| Variable | Default |
| --- | --- |
| `TICKETING_HOLD_MINUTES` | `10` |
| `TICKETING_WAITLIST_HOLD_MINUTES` | `15` |
| `TICKETING_BATCH_HOLDS` | `false`, the in-process single-writer batcher |
| `TICKETING_QR_KEY` | derived from `APP_KEY` |
| `TICKETING_SUCCESS_URL`, `TICKETING_CANCEL_URL` | `APP_URL` + `/tickets`, `APP_URL` |
| `STRIPE_SECRET`, `STRIPE_WEBHOOK_SECRET` | unset: the fake gateway |

## Names that moved from the brief

- `Event::create("Rust Fest").starts_at(..).save()` is `Event::create().name("Rust Fest").starts_at(..)`:
  `#[model]` owns `create`, and its builder awaits, so there's no `save`.
- `.stripe()` is gone: `hold.checkout().await` uses the application's gateway, which is Stripe
  when `STRIPE_SECRET` is set and the fake when it isn't. The call site doesn't pick the gateway.

## Console

`ticketing:sweep` (scheduled every minute, safe on every server at once), `ticketing:stats
<event>`, `ticketing:outbox:publish`, `ticketing:bench`.
