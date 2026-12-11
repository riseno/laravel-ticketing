# API sketch

Drafted before the code, to fix the shape of the public API, and kept for the reasoning.
`docs/api.md` is the reference. The examples here show the API as 0.1.0 shipped it; what the
security review and the dogfood test changed after pass 2 is in
[the last section](#010-what-changed-before-the-release).

## The flow in one screen

```rust
use laravel_ticketing::prelude::*;

// The business defines what a ticket is: events, ticket types, pools, tiers and promo codes are
// models, created with the framework's own builders.
let concert = Event::create().name("Rust Fest").starts_at(starts).await?;
let venue = concert.pools().create().name("Venue").capacity(800).await?;
let ga = concert.ticket_types().create()
    .name("General admission").capacity(500).price(Money::of("49.00", "USD")?)
    .pool(&venue).max_per_order(4).max_per_user(6)
    .await?;
ga.price_tiers().create().name("Early bird").price(Money::of("39.00", "USD")?).ends_at(cutoff).await?;
concert.promo_codes().create().code("EARLY").percent_off(20).max_uses(100).await?;

// A hold reserves stock in one conditional UPDATE, or fails with `Error::SoldOut`.
let hold = ga.hold(2).for_user(&user).expires_in(10.minutes()).await?;

// Checkout creates the order and a Stripe Checkout Session, idempotently.
let checkout = hold.checkout().with_promo("EARLY").await?;
// Redirect to checkout.url. Stripe's webhook (a route the provider registers) confirms payment
// and issues the tickets.

let tickets = user.tickets().get().await?;
let payload = tickets[0].qr_code()?;                   // HMAC-signed, for the QR image
tickets[0].transfer_to(&friend).await?;
concert.check_in(&scanned).at_gate("A").await?;       // Err(AlreadyCheckedIn { at, gate })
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
| Domain events | `TicketsHeld`, `HoldExpired`, `HoldReleased`, `OrderPaid`, `TicketIssued`, `TicketTransferred`, `TicketCheckedIn`, `RefundIssued`, `RefundFailed`, `OrderRefunded`, `OrderCancelled`, `WaitlistOffered`, `WaitingRoomAdmitted` | `ticketing_outbox`, `ticketing_inbox` |
| The entry point | Each action starts at its model: `ticket_type.hold(n)`, `event.check_in(payload)`; `Tickets` has the rest: `sweep`, `stats` | |

Timed slots are ticket types with `slot_starts_at` and `slot_ends_at`: each slot has its own
capacity, and a pool gives a day its limit. A separate slot concept would duplicate every rule.

## Typestate

```rust
pub struct Hold<S = Unpaid> { .. }
impl Hold<Unpaid> { fn checkout(&self) -> Checkout<'_>; async fn release(self) -> Result<()>; async fn pay(self, Payment) -> Result<Hold<Paid>> }
impl Hold<Paid>   { async fn issue(self) -> Result<Vec<Ticket>> }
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
| Two gates, one ticket | `UPDATE ticketing_tickets SET checked_in_at = NOW .. WHERE id = ? AND code = ? AND event_id = ? AND checked_in_at IS NULL` |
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
| `TICKETING_QR_KEY` | `APP_KEY`; the signing key is drawn from it, never the key itself |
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

## Pass 2, step 1: error checks, per-event limits, partial refunds

Drafted before the code.

```rust
// Every refusal has a check on `laravel::Error`, from the prelude's `TicketingError`, so the
// common case needs no `match`:
match ga.hold(2).for_user(&user).await {
    Err(error) if error.is_sold_out() => { /* offer the waitlist */ }
    Err(error) if error.is_event_limit_exceeded() => { /* "you have 8 for Rust Fest already" */ }
    result => { /* ... */ }
}
// The fields are still a `match` away: `Error::from_laravel(&error)`.

// A limit per user across every ticket type of an event, beside each type's own:
let concert = Event::create().name("Rust Fest").max_per_user(8).await?;

// Refunds of some of an order. Each is a `Refund`: its tickets void and their stock back on sale
// (and offered to the waitlist), then its amount sent to the gateway as a partial refund.
let refund = ticket.refund().await?;                                    // one ticket, at its share
let refund = order.refund().tickets(&tickets[..2]).await?;              // some tickets
let refund = order.refund().amount(Money::of("10.00", "USD")?).await?;  // money back, tickets kept
let refund = ticket.refund().amount(Money::of("44.00", "USD")?).await?; // a ticket, less a fee
let refund = order.refund().await?;                                     // everything left, as before
assert_eq!(refund.status, RefundStatus::Refunded);                      // or Pending while the gateway retries
order.refunds().get().await?;                                           // every refund of the order
```

| Concept | Type | Table |
| --- | --- | --- |
| A refund of some or all of an order | `Refund` (model): `amount`, `quantity`, `reason`, `status`, `tickets()` | `ticketing_refunds` |
| A user's count for an event | (internal) | `ticketing_event_purchases` |

- **A ticket's share** is the order's total split by ticket number, `total * n / quantity -
  total * (n - 1) / quantity`, so the shares of every ticket add up to the total, discount
  included, with no cent lost to rounding.
- **Never more than was paid**: `UPDATE ticketing_orders SET refunded_amount = refunded_amount + x
  WHERE id = ? AND status = 'paid' AND total_amount - refunded_amount >= x`. A ticket's share is
  capped at what's left; an explicit amount past it is `Error::RefundTooLarge`.
- **A ticket refunds once**: the order's row is locked first, its tickets read `FOR UPDATE`, and
  voided with `WHERE status = 'valid' AND checked_in_at IS NULL`, so a refund and a scan of one
  ticket are one or the other.
- **The order follows its tickets**: an order stays `Paid` while any ticket is valid. The refund
  that voids its last one makes it `Refunding`, and `Refunded` once every refund reached the
  gateway: then `OrderRefunded`, as before.
- **The gateway** gets `refund(&order, &amount, key)`, with `key = ticketing-refund-{id}` per
  refund. Stripe gets `amount`. Each refund row is sent under a lease, and the sweeper resends a
  failed one.
- **Refunds made in the dashboard**: `charge.refunded` carries the payment's `amount_refunded`
  in all. What's beyond the package's own refunds is recorded as a refund of money; when the
  payment is refunded in full, the tickets left are voided too. Comparing totals makes repeated
  and out-of-order webhooks harmless.
- **Events**: `RefundIssued { refund_id, order_id, user_id, amount, ticket_ids, reason }` for every
  refund, when it reaches the gateway or was made there.
- **Per-event limits** count in `ticketing_event_purchases (event_id, user_id)` unique, with
  `UPDATE .. SET quantity = quantity + n WHERE quantity + n <= (the event's max_per_user)`, in the
  hold's transaction after the type's count. A refusal is `Error::EventLimitExceeded`.

## Pass 2, step 2: one statement per batch

Drafted before the code. Nothing changes for the caller: `TICKETING_BATCH_HOLDS=true` still turns
the batcher on, it's still off by default, and `ticket_type.hold(..)` reads the same either way.

```shell
TICKETING_BATCH_HOLDS=true   # each server writes its holds of a ticket type in batches
```

What changes is what a batch costs. Each server's writer for a ticket type takes the holds
waiting for it, up to 64, and writes them in one transaction:

1. **One conditional update takes the stock for the whole batch**: `UPDATE ticketing_ticket_types
   SET held = held + {total} WHERE id = ? AND capacity - sold - held >= {total}`, then the same on
   the pool. In a rush that isn't the last of the stock, that's all the stock costs.
2. **When stock runs out in the batch**, the update takes nothing, the writer reads what's left
   with the rows locked (`FOR UPDATE`), and shares it out first come, first served: each hold, in
   the order it reached the server, gets its tickets if they fit in what's left, and is
   `SoldOut { available }` with what was left at its turn if not. A hold that doesn't fit doesn't
   stop a smaller one behind it, so the batch ends as if its holds had been made one by one.
3. **Each hold's limits are still its own**: the per-type and per-event counts for its user are
   the same conditional updates as before, per hold, and a hold refused by its limit takes no
   stock, so the next in the batch can have it.
4. **The holds and their `TicketsHeld` events are one insert each**, and read back in one query.

So a batch of 64 costs about six statements instead of six per hold, and the ticket type's row
lock is held for one short transaction instead of 64. A hold made without the batcher is a batch
of one, through the same function, so servers with it on and off share a database safely: every
write is the same conditional SQL, in the same lock order (ticket type, pool, the user's counts).

| Race | Guard |
| --- | --- |
| Batches on several servers, and unbatched holds, for the last tickets | the same `capacity - sold - held >= n` update for every batch, of one or 64, backed by `CHECK (sold + held <= capacity)` |
| Stock running out in a batch | the share-out runs under the ticket type's and pool's row locks, read `FOR UPDATE` |
| A batch's holds read back | holds of a ticket type are only inserted under its row lock, so the batch's are its newest |
| One user's holds in a batch and on another server | each hold's own conditional count, as without the batcher |

## Pass 2, step 3: reserved seating

Drafted before the code.

```rust
// A venue is laid out once: sections, and rows of seats in them. Accessible seats (a wheelchair
// space) and companion seats (beside one) are marked by number.
let hall = Venue::create().name("Town Hall").await?;
let stalls = hall.sections().create().name("Stalls").await?;
stalls.add_row("A", 1..=20).accessible([1, 2]).companion([3]).await?;
stalls.add_row("B", 1..=20).await?;

// An event sells a venue's seats through ticket types: each seat is one ticket, and a ticket type
// with seats has as many as it has seats. A seat may have its own price.
let concert = Event::create().name("Rust Fest").venue(&hall).await?;
let reserved = concert.ticket_types().create().name("Reserved").capacity(0).price(Money::of("49.00", "USD")?).await?;
reserved.add_seats(&stalls).rows(["A"]).price(Money::of("79.00", "USD")?).await?; // the front row, at its own price
reserved.add_seats(&stalls).await?;                                     // the rest, at the type's

// The seat map, for the seat picker: sections, rows, seats with their place, price and status.
let map = concert.seat_map().await?; // `Json(map)` from a handler

// Hold seats the buyer picked, all of them or none, or let the database pick the best.
let hold = reserved.hold_seats([a12, a13]).for_user(&user).await?; // or Err(SeatTaken)
let hold = reserved.hold(2).for_user(&user).await?;                // the best 2 side by side
let hold = reserved.hold(2).accessible().await?;                   // with an accessible seat
for seat in hold.seats().get().await? {
    println!("{}", seat.label); // "Stalls, row A, seat 12"
}

// Tickets carry their seat, so the gate shows it.
let ticket = concert.check_in(&scanned).at_gate("A").await?;
println!("{}", ticket.seat_label.as_deref().unwrap_or("general admission"));
```

| Concept | Type | Table |
| --- | --- | --- |
| A place with seats | `Venue` (model) | `ticketing_venues` |
| A part of it | `Section` (model), with `add_row(name, numbers)` | `ticketing_sections` |
| A seat in a row | `Seat` (model): `row`, `number`, `label`, `x`, `y`, `rank`, `accessible`, `companion` | `ticketing_seats` |
| A seat on sale for an event | `EventSeat` (model): its ticket type, own `price`, `rank` and `status` | `ticketing_event_seats` |

Rows are a seat's `row` and `row_index`, not a table: a row is only ever its seats.

- **One row per event and seat**: `ticketing_event_seats (event_id, seat_id)` is unique, so a seat
  is sold once per event, by one ticket type. `add_seats` inserts with `insert_or_ignore`, so seats
  on sale already are skipped (adding a section again adds the rest), and sets the type's
  `capacity` to its number of seats. It refuses a type sold or held without seats, a section of
  another venue, and a price in another currency.
- **A seated hold is a hold**: it goes through `hold::reserve_all`, batched or not, as a batch of
  one or 64, so it keeps the stock counters, the pool, the limits per user and per event, the price
  tiers and the waitlist exactly as general admission does, and mixes with it in one pool. The
  stock update first, then the seats, then the limits, then one insert of the holds.
- **Seats are claimed by one conditional update** for the whole batch:
  `UPDATE ticketing_event_seats SET status = 'held', hold_id = CASE id .. END WHERE id IN (..) AND
  status = 'available'`, which must change every row it names, or the batch rolls back. A hold
  gets all its seats or none: a seat taken is `Error::SeatTaken`, naming it.
- **The seats are read under the ticket type's row lock**, which the stock update took, so the
  batch's holds share them out in the order they came, like its stock: every change to a type's
  seats (hold, expiry, payment, refund, adding seats) changes the type's row first. MySQL reads
  them with `LOCK IN SHARE MODE`, as its plain read would see the transaction's snapshot.
  PostgreSQL never locks the type's row with `FOR UPDATE`, as step 2 found.
- **Best available**: the block of side-by-side seats in one row whose worst seat has the lowest
  `rank`, then the lowest sum. `add_row` ranks seats from the front row and the middle of the row,
  and `add_seats` copies each seat's rank for the event, so an event may re-rank its seats. Without
  `.accessible()`, it never picks an accessible or companion seat; with it, the block includes an
  accessible seat. No block that big is `Error::NoSeatsTogether`; picking seats from the map works.
  It reads the best seats first (`ORDER BY rank LIMIT ..`), and all of them only when those hold no
  block, so a rush reads a few rows per batch.
- **Accessible and companion seats**: a hold of chosen seats takes an accessible seat only with
  `.accessible()` (`Error::AccessibleSeat`), and a companion seat only with an accessible seat
  (`Error::CompanionSeat`).
- **Seat-level prices**: a seat's own price, else the ticket type's price now (its tier). The
  hold keeps each seat's price (`held_price`) and its `subtotal`, which checkout charges.
- **Tickets carry the seat**: `seat_id`, `seat_label` and `price`, issued in seat order. A ticket's
  refund share is weighted by its price, so refunding the dearer seat refunds more, and the shares
  still add up to the total.
- **Seats come back** with their stock: a hold that expires or is released, a refund or a
  cancellation puts its seats back on sale, in the same transaction, under the same row lock.
  A payment that lands after its hold expired takes its seats back if nobody took them, or is
  refunded.

| Race | Guard |
| --- | --- |
| Buyers on several servers for the same seats | `UPDATE .. WHERE id IN (..) AND status = 'available'`, every row or the batch rolls back; `(event_id, seat_id)` unique |
| Best available on several servers at once | read and claimed under the ticket type's row lock, which every change to its seats takes first |
| Seated and general admission holds in one pool | the same `reserve_all`, stock update first, same lock order |
| A seat released while another server holds it | the release and the hold both change the type's row first; the seat's status guards each |
| A late payment and a new buyer for its seats | the seats are taken back with `WHERE hold_id = ? AND status = 'available'`, all or the payment is refunded |
| Seats added on two servers at once | `insert_or_ignore` on `(event_id, seat_id)`, and the capacity counted from the rows |

## Pass 2, step 4: a waiting room

Drafted before the code.

```rust
// Before the sale: put it behind a waiting room. From nine, 500 buyers are let in every 30
// seconds, each for 10 minutes and up to 4 tickets. Everything has a default but the time.
concert.waiting_room().create()
    .opens_at(nine).admit(500).every(30.seconds())
    .admission_lasts(10.minutes()).max_per_admission(4)
    .await?;

// A buyer joins, and asks where they are until they're let in (a page polls, or a listener of
// `WaitingRoomAdmitted` tells them).
let admission = concert.waiting_room().join(&user).await?;
match concert.waiting_room().admission(&user).await? {
    Some(Admission::Early { opens_at }) => { /* "you'll get a place at random at nine" */ }
    Some(Admission::Waiting { position, expected_at }) => { /* "you're number 1,234" */ }
    Some(Admission::Admitted { token, quantity, expires_at }) => { /* send them to the shop */ }
    Some(Admission::Expired) | None => { /* join again, at the back */ }
    Some(_) => {}                                                     // a state a later version adds
}

// A hold of a sale with a waiting room needs the buyer's token, standing or seated.
let hold = ga.hold(2).for_user(&user).admission(&token).await?; // or Err(AdmissionRequired)
let hold = reserved.hold_seats([a12, a13]).for_user(&user).admission(&token).await?;

concert.waiting_room().leave(&user).await?; // gives the place up
concert.waiting_room().close().await?;      // the rush is over: holds need no token again
```

| Concept | Type | Table |
| --- | --- | --- |
| An event's waiting room | `WaitingRoom` (from `event.waiting_room()`, as `ga.waitlist()`), with `create()`, `join`, `admission`, `leave`, `close`, and `WaitingRoom::admit()` for every room | `ticketing_waiting_rooms` (one per event) |
| A buyer's place, then their admission | (internal) | `ticketing_waiting_room_entries` (one per event and user) |
| Where a buyer is | `Admission`: `Early`, `Waiting`, `Admitted`, `Expired`; it serializes for a page that polls | |
| A buyer let in | `WaitingRoomAdmitted { event_id, user_id, quantity, expires_at }`, through the outbox | |

- **The line is in the database**: one row per event and user, unique, so a buyer joins once
  however many servers they reach. Joining is one insert, and no row is shared by every join, so
  joins don't wait on each other.
- **A fair place**: who joins before `opens_at` gets a place drawn at random (a random number from
  the operating system's generator), so arriving first or by a script gains nothing; who joins
  later goes to the back, in the order the database numbered them. A place isn't shown before the
  sale opens, so leaving and joining again to draw a better one is blind; after it opens, joining
  again goes to the back.
- **Batches at a rate**: the room's row has its next batch's time, by the database's clock, and a
  counter. Every server's tick, once a second, finds the rooms whose time has come, and takes each
  turn with `UPDATE .. SET batches = batches + 1, next_batch_at = .. WHERE id = ? AND batches = k`:
  one server wins each turn, and lets in the next `admit` waiting entries, in order, in the same
  transaction. A server killed mid-batch rolls it back, and the next tick on any server takes the
  turn. Turns are `every` apart without drifting; a room that fell behind (every server down)
  catches up at most one second's worth, then carries on from now.
- **Tokens**: `A1.{entry}.{user}.{event}.{hmac}`, signed like QR codes with `TICKETING_QR_KEY` or
  `APP_KEY`. A hold checks the signature, the event and the user (`for_user` must be the buyer it
  was given to) before it starts, then, in its transaction, counts its tickets against the
  admission: `UPDATE .. SET used = used + n WHERE id = ? AND status = 'admitted' AND expires_at >
  now AND used + n <= quantity`. So a token can't hold past its quantity, on any number of servers,
  nor after it expires by the database's clock, nor for another buyer. A hold that ends unpaid
  gives its tickets back to its admission, as it does to the limits per user.
- **Holds without a token** of a sale with a waiting room are refused (`Error::AdmissionRequired`),
  guests' too, as a token is a buyer's. A sale without one holds as before; a genuine token of a
  room that has closed is ignored. Waitlist offers are holds the package makes for those in that
  line, and need none.
- **No cost for sales without one**: a batch of holds without admissions takes its stock with
  `.. AND NOT EXISTS (SELECT 1 FROM ticketing_waiting_rooms WHERE event_id = ?)` in the stock
  update it already makes, and the room is read only when that update fails though the stock
  was there, or a batch mixes holds with and without admissions. (Added after the first load run:
  a read per hold before it was batched cost a quarter of the batched holds a second.)
- **Errors**: `NoWaitingRoom`, `AdmissionRequired`, `InvalidAdmission { message }` (forged, another
  event's or buyer's, or a place given up), `AdmissionExpired`, `AdmissionUsedUp { quantity,
  used }`, `InvalidWaitingRoom { message }`, each with its check.

| Race | Guard |
| --- | --- |
| One buyer joining on several servers | `(event_id, user_id)` unique, `insert_or_ignore` |
| Servers' ticks letting in the same batch | `UPDATE .. WHERE batches = k` on the room's row, and the batch in its transaction |
| A server killed mid-batch, or added | the batch rolls back with its turn; every server's tick is the same conditional update |
| One token on several servers | `used + n <= quantity` in one conditional update, in each hold's transaction |
| Expiry, whatever the servers' clocks say | `expires_at` written and compared with the database's clock |

## Pass 2, step 5: bundles

Drafted before the code.

```rust
// A bundle sells several ticket types together, at one price: both days of a festival, a ticket
// and a parking pass, dinner and a seat at the show. An add-on, such as parking or a T-shirt, is
// a ticket type too, with its own capacity, so the business still defines what's sold.
let weekend = concert.bundles().create().name("Weekend").price(Money::of("129.00", "USD")?).await?;
weekend.add(&saturday).await?;
weekend.add(&sunday).await?;
weekend.add(&parking).quantity(1).await?;  // one of each unless it says

// A hold of a bundle holds every ticket type in it, or none.
let hold = weekend.hold(2).for_user(&user).await?; // or Err(SoldOut) naming what ran out
for part in hold.parts().await? {
    println!("{} of ticket type {}", part.quantity, part.ticket_type_id);
}
let checkout = hold.checkout().await?;     // 2 × $129, whatever the days and parking cost alone

// Each ticket's price is its share of the bundle's price, and a ticket of a bundle is refunded
// with the rest of its bundle, at their share.
let refund = tickets[0].refund().await?;   // the weekend's three tickets of the first bundle

// While an event's waiting room is open, joining its waitlist needs the buyer's admission too.
ga.waitlist().join(&user).admission(&token).await?; // or Err(AdmissionRequired)
```

| Concept | Type | Table |
| --- | --- | --- |
| Ticket types sold together | `Bundle` (model): `name`, `price`, `add(&ticket_type)` | `ticketing_bundles` |
| What's in it | `bundle.ticket_types()`, a `#[belongs_to_many]` whose join row, `BundleItem`, has the `quantity` in each bundle | `ticketing_bundle_items` |
| A hold of a bundle | a `Hold` per ticket type, made together: the first is the one returned, `parts()` lists them all, each with `bundle_id`, `bundle_quantity` and `bundle_hold_id`, the first's id | `ticketing_holds` |
| A ticket sold in one | `Ticket.bundle_number`: which of its order's bundles it's in | `ticketing_tickets` |

- **A hold of a bundle is a hold per ticket type**, each a normal hold of `bundle_quantity ×` the
  item's quantity, so every rule a hold keeps it keeps: stock and pools, `max_per_order`, limits
  per user and per event, price tiers, seats picked best first side by side (with
  `.accessible()`), and a sale behind a waiting room needs the buyer's admission, which counts
  every ticket of the bundle. They're made in one transaction through `hold::reserve_all`, which
  now takes holds of several ticket types: a ticket type's stock update for all the bundle holds
  of a batch, then each bundle hold, in the order they came, gets every part or gives back the
  parts it got and is refused with the first part's refusal, as if made one by one. A server
  batching holds batches a bundle's holds together, one stock update per ticket type per batch.
- **Lock order**: a transaction that changes several ticket types locks them first, ticket
  types in id order, then their pools in id order. Every other transaction changes one ticket
  type before its pool, so none waits for another in a circle. The same goes for a bundle hold's
  end, payment and refund.
- **The parts end together**: the first hold's row is locked first, as for any hold, and the
  parts are moved with `WHERE status = 'active'`; the sweeper finding a part ends them all, once.
  Checkout, payment and release go through the first hold, and `user.holds()` lists only it.
  A payment after the parts ran out takes every part's stock again, or none and is refunded.
- **Bundle pricing**: the bundle's price is split across its ticket types by what they'd cost
  alone (the price now, a tier's), with no cent lost, and each part's `subtotal` is its share.
  Checkout charges the sum, with promo codes as for any hold; seats of a bundle cost its price,
  whatever their own. Each ticket's `price` is its share too, so refunds follow the bundle's
  price.
- **Refunds respect the bundle**: a ticket of a bundle is refunded with the other tickets of its
  bundle (`bundle_number`), so `ticket.refund()` on one ticket of a weekend refunds the weekend,
  at the shares of what it cost, and its stock comes back to every ticket type. A bundle with a
  ticket checked in isn't refunded by tickets (`Error::TicketsUsed`); `.amount(..)` refunds money.
- **Waitlist joins**: `JoinWaitlist::admission(token)`. While the event has a waiting room, a
  join without a live admission of the buyer's is refused, as a hold would be, so nobody skips
  the line through the waitlist; joining doesn't count against the admission. Offers stay
  ungated: they're for those in the waitlist's line.
- **Errors**: `InvalidBundle { message }`: a bundle with no ticket types, a ticket type of another
  event or priced in another currency, a quantity under one.

| Race | Guard |
| --- | --- |
| Bundle holds on several servers for the last of one of their ticket types | each ticket type's conditional stock update; a bundle hold that misses a part gives back the others in its transaction |
| Bundle holds, and holds of their ticket types, sharing a pool | ticket types locked in id order, then pools, before any is changed |
| A bundle hold's parts ending on every server's sweeper | its first hold's row locked (skip-locked), and every part moved `WHERE status = 'active'` |
| A bundle hold's payment after it ran out, and new buyers | every part's stock taken again in one transaction, or none |
| Refunds of one bundle on several servers | the order's row locked first, the bundle's tickets voided `WHERE status = 'valid'` |

## 0.1.0: what changed before the release

The security review and a test of the package in a new application changed these after pass 2.
The examples above already use them.

```rust
// Every action starts at its model, and a method that lists rows is a query, as a relation is.
let hold = ga.hold(2).for_user(&user).await?;              // was Tickets::hold(&ga, 2)
let hold = reserved.hold_seats([a12, a13]).await?;         // was Tickets::hold_seats(..)
let hold = weekend.hold(1).await?;                         // was Tickets::hold_bundle(..)
let ticket = concert.check_in(&scanned).await?;            // was Tickets::check_in(..), any event
let tickets = user.tickets().get().await?;                 // and user.orders(), hold.seats()

// A refusal has a plain message for the buyer, and a request that expects JSON gets it with a
// code and the fields: {"message": "Only 2 VIP tickets left.", "error": "sold_out", ..}.
match ga.hold(3).await {
    Err(error) => match Error::from_laravel(&error) {
        Some(refusal) => println!("{}: {}", refusal.code(), refusal.message()),
        None => return Err(error),
    },
    Ok(hold) => hold.release().await?,
}

// In a test, under refresh_database's frozen clock, let time pass for the package's timers.
laravel_ticketing::testing::travel(11.minutes()).await?;
```

- **Users keyed by a `u64`**, as `laravel new` makes them, or an `i64`: `HasTickets` takes either
  (`UserKey`), and the package's `user_id` columns hold `user.ticketing_id()`.
- **Migrations** are named `0001_01_02_*`, so they run after the framework's and before the
  application's own, which may change the `ticketing_*` tables.
- **The fake gateway's checkout page**, `/ticketing/fake-checkout/{session}`, routed outside
  production with the fake only, pays or cancels its session, so a development server takes
  payments without Stripe's keys.
- **Stripe trusts only its own metadata**, `ticketing_order_id`, never `client_reference_id`, and
  ignores connected accounts' events. `PaymentEvent::Paid` carries the `amount`, and a payment of
  another amount than the order's total is left unsettled. `refund.failed` makes a refund
  `Failed`, with a `RefundFailed` event. A payment after its hold ran out keeps the limits and the
  admission, or is refunded.
- **Checkout sessions close with their hold**: `CheckoutRequest.expires_at`, which Stripe gets
  clamped to 30 minutes to a day.
- **`Money` displays** in its currency's units: `49.00 USD`, `5000 JPY`, `5.125 KWD`.
- **`#[non_exhaustive]`** on every status enum, `Admission`, `PaymentEvent`, `Received`, `Error`,
  the models, the events and the structs the package builds, so a `match` needs a `_` arm and a
  later version can add a variant or a field.
- **Listeners name `laravel::event::Event<OrderPaid>` in full**, as the prelude's `Event` is the
  package's model.
