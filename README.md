# laravel-ticketing

Ticketing for [Laravel Rust](https://laravel.com/rust): the business defines what a ticket is, and the package sells it, from the hold to the gate, without overselling on any number of servers.

Every guarantee is the database's: a hold is one conditional `UPDATE`, a payment, a scan and a refund are each a transition guarded by the status it expects, and expiry runs on the database's clock. Any server can serve any request, and servers can be added or killed mid-checkout.

- [Install](#install)
- [At a glance](#at-a-glance)
- [Define what's for sale](#define-whats-for-sale)
- [Charge taxes and fees](#charge-taxes-and-fees)
- [Sell reserved seats](#sell-reserved-seats)
- [Sell bundles](#sell-bundles)
- [Hold tickets](#hold-tickets)
- [Queue a rush](#queue-a-rush)
- [Take payment](#take-payment)
- [Deliver tickets](#deliver-tickets)
- [Check tickets in](#check-tickets-in)
- [Refund and cancel](#refund-and-cancel)
- [Run a waitlist](#run-a-waitlist)
- [React to what happened](#react-to-what-happened)
- [Run on many servers](#run-on-many-servers)
- [Authorize who acts](#authorize-who-acts)
- [Test your application](#test-your-application)
- [Trying it out](#trying-it-out)
- [What isn't supported yet](#what-isnt-supported-yet)

`docs/api.md` lists every public item, setting, event and error.

## Install

Requirements: Rust 1.99, `laravel-rust` 0.7.0, and PostgreSQL 13 or later or MySQL 8.0 or later in production. SQLite works for development and tests, on one server.

```toml
[dependencies]
laravel-ticketing = "0.5"
```

laravel-ticketing 0.4 is for laravel-rust 0.5 (with laravel-currency 0.3), 0.3 for laravel-rust 0.4 (with 0.2), and 0.2 for laravel-rust 0.3. 0.5 needs laravel-rust 0.7.0 and laravel-currency 0.4.

**Upgrading from 0.1?** Money is laravel-currency's `Money` now, in ISO 4217's minor units, and a migration moves what 0.1 stored to them, so stop every server and let the queue empty before you deploy and `migrate`. [Upgrading from 0.1](CHANGELOG.md#upgrading-from-01), in the CHANGELOG, has the steps and what changes in code, JSON, stored data and events.

Register the provider, implement `HasTickets` for your user, then run `migrate`:

```rust
.with_providers(|providers| {
    providers.add(laravel_ticketing::TicketingServiceProvider::new());
})
```

```rust
impl laravel_ticketing::HasTickets for User {}
```

The `User` that `laravel new` generates, keyed by a `u64`, works as it is, and so does one keyed by an `i64`. The package's rows keep the user's id as an `i64`, `user.ticketing_id()`, so compare a hold's or a ticket's `user_id` with that.

The provider adds the `ticketing_*` tables, the Stripe webhook route, the `ticketing:*` commands, the sweeper every minute, the outbox's publisher, and the waiting rooms' batches. Its migrations are named `0001_01_02_*`, so they run after the framework's own `0001_01_01_*` and before yours, whatever your migrations' dates, and yours may change the `ticketing_*` tables.

The sweeper runs in the scheduler, so run `schedule:run` every minute from cron, or `schedule:work` in development: without it, a hold that ran out keeps its tickets from other buyers. The outbox's publisher and the waiting rooms' batches are ticks, which `serve` and `queue:work` run on their own.

The default `stripe` feature brings Stripe. Without `STRIPE_SECRET` the application uses the fake gateway, which takes no money and refuses to start in production. Outside production, its checkout URL is a page the provider serves, `/ticketing/fake-checkout/{session}`, which shows the order and pays or cancels it, so a development server takes payments without Stripe's keys.

## At a glance

```rust
use laravel::prelude::*;
use laravel_ticketing::prelude::*;

let concert = Event::create().name("Rust Fest").starts_at(starts).max_per_user(8).await?;
let ga = concert.ticket_types().create()
    .name("General admission").capacity(500).price(Money::of("49.00", "USD")?).await?;
concert.promo_codes().create().code("EARLY").percent_off(20).max_uses(100).await?;
concert.tax_rates().create().name("VAT").percent("20").await?;      // in the prices, or .inclusive(false)
concert.fees().create().name("Booking fee").amount(Money::of("1.50", "USD")?).await?; // a line of its own

let hold = ga.hold(2).for_user(&user).expires_in(10.minutes()).await?; // or Err(SoldOut)
let hold = reserved.hold_seats(seat_ids).for_user(&user).await?;     // or Err(SeatTaken)
let map = concert.seat_map().await?;                                 // JSON for a seat picker
let weekend = concert.bundles().create().name("Weekend").price(Money::of("129.00", "USD")?).await?;
let hold = weekend.hold(2).for_user(&user).await?;                   // every ticket type in it, or none
let admission = concert.waiting_room().join(&user).await?;           // a fair place in line, then a token
let hold = ga.hold(2).for_user(&user).admission(&token).await?;      // or Err(AdmissionRequired)
let checkout = hold.checkout().with_promo("EARLY").await?;           // a Stripe Checkout Session
// Redirect to checkout.url. Stripe's webhook, at /stripe/webhook, issues the tickets.

let tickets = user.tickets().get().await?;
let payload = tickets[0].qr_code()?;                            // HMAC-signed
tickets[0].transfer_to(&friend).await?;
concert.check_in(&scanned).at_gate("A").await?;               // Err(AlreadyCheckedIn) the second time
tickets[1].refund().await?;                                     // one ticket, at its share
order.refund().await?;                                          // everything left
ga.waitlist().join(&user).await?;

match ga.hold(2).await {
    Err(error) if error.is_sold_out() => { /* offer the waitlist */ }
    result => { /* ... */ }
}
```

## Define what's for sale

Events, ticket types, pools, price tiers and promo codes are models, so the framework's builders create them and its queries find them.

```rust
let concert = Event::create().name("Rust Fest").starts_at(starts).await?;
let venue = concert.pools().create().name("Venue").capacity(800).await?;
let ga = concert.ticket_types().create()
    .name("General admission").capacity(700).price(Money::of("49.00", "USD")?)
    .pool(&venue).max_per_order(4).max_per_user(6)
    .await?;
let vip = concert.ticket_types().create()
    .name("VIP").capacity(150).price(Money::of("149.00", "USD")?).pool(&venue)
    .await?;
```

- **Money** is [laravel-currency](https://crates.io/crates/laravel-currency)'s `Money`, which the prelude brings in: `Money::of("49.00", "USD")?`, or `Money::of_minor(4900, "USD")?` in cents. An integer given to `of` is whole units, so `Money::of(49, "USD")?` is $49.00. `amount` counts the currency's minor units as ISO 4217 does, cents, yen or fils, and a model field `price: Money` is the columns `price_amount` and `price_currency`, and `{"amount": 4900, "currency": "USD"}` in JSON. Adding, multiplying, sharing and formatting it are laravel-currency's.
- **Capacity**: a ticket type sells `capacity`, and a **pool** caps several types together, so the venue's 800 holds whatever the mix.
- **Timed slots** are ticket types with a start and an end, each with its own capacity: `.slot_starts_at(ten).slot_ends_at(half_past)`. A pool gives the day its limit.
- **Price tiers** price a window: `ga.price_tiers().create().name("Early bird").price(Money::of("39.00", "USD")?).ends_at(cutoff)`. A type with tiers sells only while one is on, at the one that started last, by the database's clock.
- **Promo codes** take a percentage or an amount off, `.percent_off(20)` or `.amount_off(Money::of("10.00", "USD")?)`, with optional `max_uses` and `expires_at`. Codes match without regard to case.
- **Percentages**, a promo code's, a tax rate's or a fee's, are `Percent`s, which take what laravel-currency's money takes: an integer, `.percent_off(20)`, or decimal text, `.percent_off("12.5")`, and never a float.
- **Limits**: `max_per_order` caps one hold, `max_per_user` caps what one user holds and buys of the type, and the event's `max_per_user` caps it across all its types together, each counted in the database: `Event::create().name("Rust Fest").max_per_user(8)`.

## Charge taxes and fees

Tax rates and booking fees are models of an event, and checkout prices each order with those in force then: a line for its tickets, seats or bundle, and the discount, taxes and fees on them.

```rust
concert.tax_rates().create().name("VAT").percent("20").await?;                        // in the prices
children.tax_rates().create().name("VAT zero-rated").percent("0").await?;              // the event's don't apply
day_pass.tax_rates().create().name("State tax").percent("6.25").inclusive(false).await?;
day_pass.tax_rates().create().name("City tax").percent("2.5").inclusive(false).await?; // both added at checkout

concert.fees().create().name("Booking fee").amount(Money::of("1.50", "USD")?).await?;  // a ticket
concert.fees().create().name("Service fee").amount(Money::of("2.00", "USD")?).per_order(true).taxed(true).await?;
concert.fees().create().name("Card fee").percent("2.5").refundable(false).await?;     // of what the tickets cost

let quote = ga.quote(2).with_promo("EARLY").await?;                                  // before anything's held
let order = hold.checkout().with_promo("EARLY").await?.order;
println!("{} less {}, plus {} in fees and {} in tax: {}", order.subtotal, order.discount, order.fees, order.tax, order.total);
for line in order.lines().get().await? {
    println!("{:?} {} × {}: {}", line.kind, line.quantity, line.description, line.amount);
}
```

- **A rate is in the prices unless it says otherwise**, as VAT is in Europe: a $49.00 ticket with 20% VAT in it costs $49.00, $8.17 of it VAT. Where tax is added at checkout, as US sales tax is, set `.inclusive(false)`: then $49.00 costs $49.00 plus the tax.
- **Whose rates**: a ticket type's own, when it has any, or else its event's, which `ticket_type.applicable_tax_rates()` lists, as `ticket_type.fees()` lists the fees its tickets pay. Several rates on one ticket type, such as a state's and a city's, are each a percentage of the same price, not of each other. A zero-rated or exempt ticket type has a rate of `"0"` of its own, named as its invoices should say.
- **Promo codes come off before tax**, as in Pretix: off the price with the tax in it for a rate in the prices, and off the price before tax for one added at checkout. Several ticket types share the discount by what they cost, each then taxed at its own rates.
- **Fees** are a fixed amount a ticket, `.amount(money)`, one an order, with `.per_order(true)`, or a percentage of what the tickets cost after their discount, `.percent("2.5")`. Each is a line of its own, and `order.fees` adds up those the buyer pays. An `.absorbed(true)` fee is the organiser's: the order records it and doesn't charge it. A `.taxed(true)` fee is taxed as the tickets it's charged on are, split by what they cost. Fees aren't discounted, and tickets that cost nothing, as with a code for all of it, have none.
- **One currency with a fixed fee or an amount off**: a fee's `.amount(..)` and a promo code's `.amount_off(..)` are in the currency of the event's ticket types, so creating or changing a fee, a code or a ticket type that would mix them is refused with `InvalidFee` or `InvalidPromoCode`. An event without either may sell in several currencies. These checks are the models' hooks, which writes through the query builder, `insert` or `upsert` skip, as the framework documents; checkout still refuses a fee below nothing or in another currency than the order's.
- **The totals follow from the lines**: each tax is worked out on its own line and rounded half up, once, to an amount Stripe takes, a taxed fee's too, whatever tickets it's on, and `total` is `subtotal` less `discount`, plus `fees` and the taxes the prices don't include. `tax` is every tax, those in the prices too.
- **A quote** is what a checkout would charge now, line by line, through checkout's own pricing, before anything's held: `ga.quote(2)`, `reserved.quote_seats(seat_ids)` or `weekend.quote(2)`, with `.with_promo(code)`, which takes no use of the code. A quote holds nothing and checks no stock or limits, so the hold can still refuse; `reserved.quote(2)` prices the best seats a hold would take now. Its `lines` and totals are an order's, and it's JSON for a price page.
- **An order keeps its lines** as they were priced, with the rates and fees in force at checkout, so a rate changed or deleted later never changes an order made before. Each line has its kind (`Ticket`, `Seat`, `Bundle`, `Discount`, `Tax` or `Fee`), quantity, unit price and amount, a tax's percent and whether the price includes it, and the number of the line it's under, enough to render an invoice from. Refunds are shared out from the lines, so updating or deleting one fails.
- **Stripe gets a line item for each line**: the tickets, seats or bundles after their discount, each fee the buyer pays, and each rate added at checkout, with the computed tax. The taxes in the prices are in the items' prices. A line without a discount is its quantity at its unit price; one with a discount is one item of what it comes to, as `2 × Lawn` at 80.00 for two at 45.00 less 10.00, since Stripe's line items have no discount. These are plain line items rather than Stripe's tax rates, so Stripe charges exactly the order's total, rounded as the order is, and a payment of another amount is still left unsettled.
- **Refunds give back each ticket's share** of the tax and fees with its price, and `refund.tax` and `refund.fees` say how much. A fee that's `.refundable(false)` stays out of refunds of tickets and of `order.refund()`; `order.refund().amount(..)` can still give it back, even once the tickets are refunded. Money given back without its tickets, by `.amount(..)`, the gateway's dashboard or a late payment's refund, carries the tax and fees in proportion to what's left of each, so an order's refunds never give back more of either than it charged.
- **Events** carry the totals: `OrderPaid` the order's `subtotal`, `discount`, `tax`, `fees` and `total`, and `RefundIssued` the `tax` and `fees` in its `amount`.
- **The tax on a buyer's country**, such as EU VAT for buyers abroad, isn't supported yet: the rates are the ticket type's or the event's, whoever buys.

## Sell reserved seats

A venue is laid out once, in sections and rows of seats, and each event sells its seats through ticket types: one ticket per seat, each seat sold once per event.

```rust
let hall = Venue::create().name("Town Hall").await?;
let stalls = hall.sections().create().name("Stalls").await?;
stalls.add_row("A", 1..=20).accessible([1, 2]).companion([3]).await?;
stalls.add_row("B", 1..=20).await?;

let concert = Event::create().name("Rust Fest").venue(&hall).await?;
let reserved = concert.ticket_types().create()
    .name("Reserved").capacity(0).price(Money::of("49.00", "USD")?).await?;
let front = Money::of("79.00", "USD")?;
reserved.add_seats(&stalls).rows(["A"]).price(front).await?;       // the front row, at its own price
reserved.add_seats(&stalls).await?;                                // the rest, at the type's

let map = concert.seat_map().await?;                               // return Json(map) to the seat picker
let hold = reserved.hold_seats([a12, a13]).for_user(&user).await?; // these seats, or Err(SeatTaken)
let hold = reserved.hold(2).for_user(&user).await?;                // the best 2 side by side
let hold = reserved.hold(2).accessible().await?;                   // with an accessible seat
println!("{}", hold.seats().get().await?[0].label);                // "Stalls, row A, seat 12"
```

- **The seat map** has the venue's sections, rows from the front and seats from the left, each with its id, label, `x` and `y`, whether it's accessible or a companion seat, and for this event its ticket type, price and status.
- **A hold of seats is a hold**: it takes the ticket type's and pool's stock, counts against the limits per user and per event, is checked out and paid like any other, and goes to the waitlist when it comes back. Seated and general admission types can share a pool.
- **Chosen seats** are held all or none: a seat someone else has is `Error::SeatTaken`, naming it. A seat of another ticket type is `Error::SeatNotForSale`.
- **The best seats** are the block side by side in one row whose worst seat ranks best: `add_row` ranks the front rows first and the middle of each row before its ends, and `rank` on a `Seat` or an event's `EventSeat` re-ranks them. No block that big is `Error::NoSeatsTogether`.
- **Accessible and companion seats** go only to holds that say `.accessible()`; best-available picking leaves them alone otherwise, and a companion seat is held only with an accessible seat (`Error::AccessibleSeat`, `Error::CompanionSeat`).
- **Seat prices**: a seat added with `.price(..)` costs that, and the others the ticket type's price, or its tier's. The hold keeps each seat's price, and `hold.subtotal` is their sum.
- **Tickets carry their seat**: `ticket.seat_label` is what the gate shows after `event.check_in(..)`, and a ticket's refund is its own seat's share of what was paid. A refund, a cancellation or a hold that ends puts its seats back on sale, and a payment after its hold ran out takes its seats back unless someone else has them.
- **Adding seats** again adds those not on sale yet, sets the ticket type's `capacity` to its number of seats, and refuses a ticket type that sold or held tickets without seats (`Error::InvalidSeats`).

## Sell bundles

A bundle sells several ticket types together, at a price of its own: both days of a festival, a ticket and parking, dinner and a seat at the show. An add-on, such as parking or a T-shirt, is a ticket type with a capacity of its own, sold in bundles, alone, or both.

```rust
let weekend = concert.bundles().create().name("Weekend").price(Money::of("129.00", "USD")?).await?;
weekend.add(&saturday).await?;
weekend.add(&sunday).await?;
weekend.add(&parking).await?;                                         // one of each, unless .quantity(n)

let hold = weekend.hold(2).for_user(&user).await?;                    // all of it, or Err(SoldOut) naming what ran out
let checkout = hold.checkout().with_promo("EARLY").await?;           // 2 × $129, less the code
let refund = tickets[0].refund().await?;                             // the first weekend's three tickets
```

- **All or none**: a hold of a bundle is a hold of each ticket type in it, made in one transaction like any hold, so each keeps its stock and pool, `max_per_order`, the limits per user and per event, and, behind a waiting room, the buyer's admission, which counts every ticket of it. If one can't be held, none is, and the refusal is that one's. `hold.parts()` lists them, and checkout, payment, release and expiry take them all.
- **Seats**: a ticket type with seats gets the best seats side by side for the whole hold, with `.accessible()` as for any hold.
- **Bundle pricing**: the bundle's price is split across its ticket types by what they'd cost alone, so each part's `subtotal` and each ticket's `price` is its share, with no cent lost, and a seat costs the bundle's price whatever its own. A promo code takes off the total, as for any hold.
- **Refunds respect the bundle**: a ticket of a bundle is refunded with the other tickets of that bundle (`ticket.bundle_number`), at what they cost, and their stock comes back to each ticket type and its waitlist. A bundle with a ticket used at the door is refunded only as money, with `.amount(..)`.
- **On many servers**: a transaction that changes several ticket types sharing a pool locks the ticket types in id order, then the pools, so bundles and holds of their ticket types never wait on each other in a circle. With `TICKETING_BATCH_HOLDS`, a server batches a bundle's holds like any others: one read of the bundle's ticket types and one stock update per ticket type per batch, and each bundle hold gets every part or none, in the order they came.

## Hold tickets

A hold sets stock aside for one buyer until it's paid for, released, or runs out.

```rust
let hold = ga.hold(2).for_user(&user).expires_in(10.minutes()).await?;
println!("{} held until {}", hold.quantity, hold.expires_at);
hold.release().await?; // or let it run out
```

The hold is one `UPDATE ... SET held = held + 2 WHERE capacity - sold - held >= 2`, then the same on the pool, in one transaction: zero rows is `Error::SoldOut`, which says how many are left. The update also matches the ticket type's pool, seats and limits to the ones it was loaded with, so a hold with a `TicketType` loaded before staff changed them takes nothing, and its error says to load it again. `expires_at` is the database's time plus the hold's length, and the sweeper releases it when the database says it's past. `Hold` is `#[must_use]`, and its type says whether it's paid: only a `Hold<Paid>` can `issue` tickets, so an unpaid hold can't become tickets.

Without `expires_in`, a hold lasts `TICKETING_HOLD_MINUTES` (10). `user.holds()` lists a user's active holds.

Every refusal is an `Error`. `error.is_sold_out()`, `error.is_user_limit_exceeded()`, `error.is_event_limit_exceeded()` and one check for each other refusal tell them apart, and `Error::from_laravel(&error)` gets the refusal back to match on its fields.

A refusal has two messages. Its `Display` is for you, and names the call to make next. `refusal.message()` is for the buyer, or for staff at the door, in plain words: show that one. A request that expects JSON gets the plain message, the refusal's code, and its fields, with the refusal's status:

```json
{"message": "Only 2 General admission tickets left.", "error": "sold_out", "ticket_type": "General admission", "requested": 3, "available": 2}
```

The code is the check's name without `is_`, and `refusal.code()` gives it. `SeatTaken` has the seats' labels, `AlreadyCheckedIn` its `at` and `gate`, and so on, as `docs/api.md` lists. The developer's message goes to the log at `debug`. A page gets the framework's error page for the status.

## Queue a rush

A waiting room holds a rush back from the sale: buyers join a line kept in the database, are let in in batches at the room's rate, and hold with the token their admission gives them.

```rust
concert.waiting_room().create().opens_at(nine).admit(500).every(30.seconds()).await?;

match concert.waiting_room().join(&user).await? {               // and again, as their page polls
    Admission::Early { opens_at } => { /* "you'll get a place at random at nine" */ }
    Admission::Waiting { position, expected_at } => { /* "you're number 1,234" */ }
    Admission::Admitted { token, .. } => { /* send them to the shop with the token */ }
    Admission::Expired => { /* their time ran out: joining again goes to the back */ }
    _ => {}                                                     // a state a later version adds
}
let hold = ga.hold(2).for_user(&user).admission(&token).await?;
concert.waiting_room().close().await?;                          // the rush is over
```

- **A fair place**: everyone who joins before `opens_at` gets a place drawn at random, so arriving first, or by a script, gains nothing, and the place shows once the sale opens; who joins later goes to the back. A buyer has one place, however many servers or tabs they join from.
- **Batches at a rate**: from `opens_at`, `admit` buyers are let in every `every`, in line order: 100 every 10 seconds unless it says. A tick lets them in on every server, and one conditional update on the room's row takes each turn, so each batch is let in once, a server killed mid-batch leaves its turn to the others, and servers can be added at any time. `WaitingRoomAdmitted` tells a listener who's in.
- **Admission tokens** are signed like QR codes. A hold of a sale with a waiting room needs one, standing or seated (`Error::AdmissionRequired`), for the buyer it was given to (`Error::InvalidAdmission`), until it runs out by the database's clock (`.admission_lasts(..)`, 10 minutes; `Error::AdmissionExpired`). Its holds have at most `max_per_admission` tickets at once, held or bought, of any of the event's ticket types: the event's `max_per_user`, or 4 (`Error::AdmissionUsedUp`). A hold that ends unpaid gives its tickets back.
- **The waitlist**: joining it needs the admission too, `ga.waitlist().join(&user).admission(&token)`, so nobody skips the line through it; joining counts nothing against it. Its offers need none: they're holds the package makes for those in that line.
- **What it doesn't gate**: a sale without a waiting room, which sells as before. Once a room closes, its tokens are ignored; a forged one is always refused.
- **Changing it**: `create()` again changes only what it names, such as `.admit(1000)` mid-rush, and `close()` ends it, after which holds need no token.

## Take payment

Checkout creates the order and opens a session at the gateway, and the gateway's webhook settles it.

```rust
let checkout = hold.checkout().with_promo("EARLY").email(&user.email).await?;
return Ok(Redirect::to(checkout.url));
```

- **Stripe** is the gateway when `STRIPE_SECRET` is set. Set `STRIPE_WEBHOOK_SECRET` and point an endpoint at `/stripe/webhook` (or `STRIPE_WEBHOOK_PATH`) for `checkout.session.completed`, `checkout.session.async_payment_succeeded`, `checkout.session.expired`, `charge.refunded` and `refund.failed`. In test mode, `stripe listen --forward-to localhost:8000/stripe/webhook` prints the secret.
- **The session closes with its hold**: checkout gives the gateway the hold's end as `expires_at`. Stripe keeps a session open for 30 minutes at least, so a shorter hold's session closes 40 minutes after its order was made, and the sweeper expires it sooner, when the hold runs out. The order keeps the time its first checkout asked for, so a retry after a crash, however late, asks Stripe the same, as its idempotency key needs.
- **Without Stripe's keys**, the fake gateway's page at `checkout.url` pays the session, or cancels it, which gives the hold back, then sends the buyer to the checkout's `.success_url(..)` or `.cancel_url(..)`, as Stripe's checkout would. It isn't routed in production, or with any other gateway.
- **Idempotent both ways**: a repeat checkout of a hold, or of an `.idempotency_key(..)`, returns the same order and session, and every call to Stripe carries a key of the order's. A signed-in buyer's keys are their own, so another buyer can't take one from them. Each webhook is stored once under its gateway and event id, so a repeat does nothing.
- **Only its own sessions**: the webhook settles a session only when the package opened it, which names its order in the session's metadata. A Payment Link's `client_reference_id`, which a buyer can set in its URL, pays nothing, and an event of an account connected to the platform is ignored.
- **One Stripe account per application**: two applications on one account each get the other's events. If they must share one, give each its own `STRIPE_PREFIX`, such as `shop`. It starts the application's idempotency keys, as `shop-ticketing-order-7-checkout`, so they don't collide with the other's, nor, if you change it when you reset the database, with the keys Stripe keeps for a day. Its sessions, payments and refunds carry it as `metadata[ticketing_prefix]`, so its webhook route ignores the other's events. An event without a prefix, such as one of a session opened before the prefix was set, still counts. An application that hands `parse_stripe_event`'s webhooks to `Webhooks::receive` itself checks `stripe_event_is_for(body, prefix)` first.
- **Late payments**: a payment that lands after its hold ran out keeps its tickets while the stock is there and the buyer's limits and admission allow them, as a hold would now. When they don't, it's refunded automatically, with `refund_reason = "payment_after_expiry"`. Stripe's delayed methods, such as SEPA and ACH debits, pay late as a rule.
- **The amount it charged**: a payment of another amount than the order's total is left unsettled, and logged as an error, for you to look into.
- **Amounts Stripe takes**: Stripe gets each amount in its own units, which aren't ISO 4217's for a few currencies, so 5,000 ISK is sent as `500000`. A promo code's discount is rounded down, and refunds are split by ticket, to amounts Stripe charges: whole ariary for MGA, tens of fils for BHD, JOD, KWD, OMR and TND, and hundredths of the dinar for IQD and LYD.
- **A free order**, such as with a 100% code, is paid at checkout without the gateway, and has no fee.
- **At a box office**: `hold.pay(Payment::offline("cash")).await?.issue().await?`. It closes the buyer's open checkout session first, so they can't pay there too. While the gateway can't close it, the payment fails with `Error::Gateway` and records nothing, so take no money yet; when the buyer paid there already, or the order was paid otherwise, it fails with `Error::PaidElsewhere`, so take none at all.
- **Another gateway**: implement `PaymentGateway`, register it with `TicketingServiceProvider::new().gateway(..)`, and send its webhooks to `Webhooks::receive`.

## Deliver tickets

Tickets are issued when the order is paid, each with a code that a signed QR payload carries.

```rust
for ticket in user.tickets().get().await? { // a query, as order.tickets() and hold.seats() are
    let payload = ticket.qr_code()?; // "T1.{id}.{code}.{hmac}": draw it as a QR code
}
let ticket = ticket.transfer_to(&friend).await?; // the old payload stops working
```

The payload is signed with HMAC-SHA256, keyed from `TICKETING_QR_KEY`, or else `APP_KEY`, which every server must share. The key is drawn from yours, never yours itself, so nothing else your application signs with it is a ticket. Set `TICKETING_QR_KEY` to a long random value, so that rotating `APP_KEY` doesn't void the tickets you've sent. A transfer replaces the code, and refuses a ticket that was checked in or voided, or moved on since it was loaded.

## Check tickets in

A scan at an event's door admits a ticket to it once, however many gates and servers scan it.

```rust
match concert.check_in(&scanned).at_gate("North").await {
    Ok(ticket) => { /* welcome */ }
    Err(error) => match Error::from_laravel(&error) {
        Some(Error::AlreadyCheckedIn { at, gate }) => { /* used at `at`, at `gate` */ }
        _ => return Err(error),
    },
}
```

The check-in is one `UPDATE ... WHERE id = ? AND code = ? AND event_id = ? AND checked_in_at IS NULL`, stamped with the database's time. A forged, misread or replaced payload is `Error::InvalidTicket`, another event's ticket `Error::WrongEvent`, and a refunded one `Error::TicketVoid`.

## Refund and cancel

A refund voids tickets, puts their stock back on sale and sends money back, for the whole order or part of it; a cancellation does the first two.

```rust
let refund = order.refund().await?;                                     // everything left
let refund = ticket.refund().await?;                                    // one ticket, at its share
let refund = order.refund().tickets(&tickets[..2]).await?;              // some tickets
let refund = order.refund().amount(Money::of("10.00", "USD")?).await?;  // money only: the tickets stay
let refund = ticket.refund().amount(Money::of("44.00", "USD")?).await?; // a ticket, less a fee
let order = order.cancel().await?;                                      // a comp, or a refund made by hand
```

- **Each refund is a `Refund`**, in `order.refunds()`, with its `amount`, its `tickets()` and its `status`: `Refunded`, or `Pending` while the gateway retries. Its tickets are void and their stock back on sale, offered to the waitlist and uncounted from the buyer's limits, before the gateway is called.
- **A ticket's share** is its share of each of the order's lines, its price less its discount, plus its taxes and fees, split by laravel-currency's allocation, so refunding every ticket refunds the total to the cent, but the fees that aren't refundable. No order is refunded more than it paid: a share is capped at what's left, and an amount past it is `Error::RefundTooLarge`.
- **The order follows its tickets**: it stays `Paid` while a ticket is valid, and its `refunded` says how much went back. Refunding its last ticket makes it `Refunding`, then `Refunded` once every refund reached the gateway.
- **Stripe gets a partial refund** of each refund's amount, with an idempotency key of its own, `ticketing-refund-{id}`. A refund the gateway refuses keeps its error, and the sweeper sends it again with the same key.
- **A ticket checked in** isn't refunded or cancelled (`Error::TicketsUsed`); `order.refund().tickets(..)` refunds the others.
- **A refund made in Stripe's dashboard** arrives as `charge.refunded`, which says how much has been refunded in all. What's beyond the package's own refunds is recorded as a refund of money, and a payment refunded in full voids the tickets left.
- **A refund that fails** after Stripe took it, as when the buyer's card was closed, arrives as `refund.failed`: Stripe keeps the money, so the refund becomes `Failed` and comes off `order.refunded`, and `RefundFailed` tells you to pay the buyer back another way. Its tickets stay void.

## Run a waitlist

The waitlist offers stock that comes back to the people in line, oldest first, as a short hold.

```rust
let entry = ga.waitlist().join(&user).quantity(2).await?;
let place = ga.waitlist().position(&user).await?;
ga.waitlist().leave(&user).await?;
```

Stock comes back when a hold expires or is released, or an order is refunded or cancelled, and the same transaction offers it to the head of the line, so nobody outside the line takes it first. The offer is a hold for `TICKETING_WAITLIST_HOLD_MINUTES` (15) and a `WaitlistOffered` event; `user.holds()` finds it. The line is strict: the head waits for as many as it asked for, and while it waits, what comes back is on sale to anyone, so give a ticket type with a waitlist a `max_per_order`.

## React to what happened

The domain events are written to an outbox in the transaction that made the change, and published as Laravel events. This emails a buyer their tickets once their order is paid:

```rust
use laravel::event::listener;
use laravel_ticketing::prelude::*;
use laravel_ticketing::{Inbox, OrderPaid};

#[listener(queued)]
async fn email_tickets(paid: laravel::event::Event<OrderPaid>) -> laravel::Result<()> {
    Inbox::once("email-tickets", &paid.id, async || {
        let order = Order::find_or_fail(paid.order_id).await?;
        for ticket in order.tickets().get().await? {
            // Attach ticket.qr_code()? to the email...
        }
        Ok(())
    })
    .await?;
    Ok(())
}
```

- **The listener names `laravel::event::Event` in full**, because the prelude's `Event` is the package's model, the event tickets are sold for. Importing both under one name doesn't compile, so a file that uses the model writes the framework's event wrapper out.
- **An order's tickets exist when `OrderPaid` is published** for a payment through the gateway's webhook, or a free checkout: they're issued in the transaction that settles the payment. A box office's `hold.pay(..)` is settled first and issued by `.issue()` in a transaction of its own, so a listener there may find none yet; its `TicketIssued` events come with them.

`TicketsHeld`, `HoldExpired`, `HoldReleased`, `OrderPaid`, `TicketIssued`, `TicketTransferred`, `TicketCheckedIn`, `RefundIssued`, `RefundFailed`, `OrderRefunded`, `OrderCancelled`, `WaitlistOffered` and `WaitingRoomAdmitted` each carry an `id`. A tick publishes them every second on every server and queue worker, and `ticketing:outbox:publish` does it once. A crash between the commit and the publish leaves the row to publish later, so nothing is lost; a crash between the publish and its mark publishes it again, so delivery is at least once, and `Inbox::once` makes a consumer act on each id once.

## Run on many servers

The database is the only thing servers share, so any of them can serve any request and any can stop.

| Race | What decides it |
| --- | --- |
| Buyers for the last tickets | `UPDATE ... WHERE capacity - sold - held >= n`, on the type and its pool, backed by `CHECK (sold + held <= capacity)` |
| Bundles, and holds of their ticket types, for the last tickets | each ticket type's conditional update, in one transaction, and a bundle hold that misses one gives back the others; ticket types locked in id order, then their pools |
| A bundle hold ending on every server | its first part's row locked, and every part moved `WHERE status = 'active'` |
| Buyers for the same seats | one row per event and seat; the seats read under the ticket type's row lock, which every change to its seats takes first, and claimed by `UPDATE ... WHERE id IN (..) AND status = 'available'`, every row or the transaction rolls back |
| Stock running out in a batch of holds | what's left read under the type's and pool's row locks, and shared out in the order the holds came |
| A promo code's last use | `UPDATE ... SET uses = uses + 1 WHERE uses < max_uses` |
| A buyer joining a waiting room on several servers | a unique `(event_id, user_id)` row, inserted or ignored |
| Servers letting a waiting room's batch in | `UPDATE ... SET batches = batches + 1 WHERE batches = k` on the room's row, with the batch in that transaction |
| One admission token on several servers | the admission's row locked and read in the hold's transaction, its holds counted while `used + n <= quantity` and `expires_at > now` |
| A user's limit, per type and per event | a unique `(ticket_type_id, user_id)` and `(event_id, user_id)` row each, the type's read under its row lock and the event's locked, its holds counted while `quantity + n <= max` |
| A payment as its hold expires | both move the hold with `WHERE status = 'active'`, the hold's row locked first |
| Duplicate and out-of-order webhooks | the gateway and its event id as primary key, and status-guarded transitions; one that arrives too early is retried |
| A ticket type changed while servers hold with the one they loaded | the stock update also matches its pool, seats and limits, so a stale copy takes nothing |
| A checkout retried on another server after a crash | the order keeps the first try's `expires_at`, so every retry sends Stripe the same form under the same key |
| A rate or a fee changed while servers check out | each order is priced from one read of its event's and ticket types' rates, so a rate moved between them is in it once, and one read of its fees; its lines are written in the transaction that makes it. On PostgreSQL, a transaction that changes a rate and a fee together can land between those two reads |
| Duplicate checkouts | `orders.hold_id` unique, `ticketing_idempotency_keys`, Stripe's `Idempotency-Key` |
| Two gates, one ticket | `UPDATE ... WHERE checked_in_at IS NULL` |
| Refunds of one ticket, or a refund and a scan | the order's row locked first, its tickets read `FOR UPDATE` and voided `WHERE status = 'valid' AND checked_in_at IS NULL` |
| Partial refunds of one order | `UPDATE ... SET refunded_amount = refunded_amount + x WHERE total_amount - refunded_amount >= x` |
| Refunds made in the dashboard | the gateway's total refunded, compared with the order's own under its row lock |
| Sweepers and publishers on every server | each row claimed by a conditional update with a lease, and found with `FOR UPDATE SKIP LOCKED` on PostgreSQL and MySQL |
| Clock skew | expiry written and compared with the database's clock |

`ticketing:sweep` runs every minute in the scheduler, so `schedule:run` or `schedule:work` must run, as the install section says. It's safe on every server at once, so it doesn't need `on_one_server`. A server that stops mid-checkout leaves its hold and order in the database: the buyer's retry on another server finds the order and the same Stripe session, and Stripe's webhook names the order even if the session's id was never saved.

`TICKETING_BATCH_HOLDS=true` funnels each server's holds of a ticket type through one task that writes up to 64 at once: one conditional `UPDATE` takes the stock for the whole batch, and the holds, their seats and their events are one statement each. When the stock runs out in a batch, what's left goes to its holds in the order they came: a hold that doesn't fit is `SoldOut` without stopping a smaller one behind it. The buyers' counts against their limits and admissions are read once a batch and shared out the same way, so each hold is still counted on its own, and one that would pass a limit or its admission is refused without stopping the next. A hold made without it is a batch of one, through the same code, so servers with it on and off can share a database. A hold made inside your own `db::transaction(..)` is made in that transaction, as one without it is, so it commits or rolls back with the rest of your work.

SQLite is for development and tests: it allows one writer at a time, which keeps it correct but serializes every server.

The load test runs three instances in one process on PostgreSQL 16, in CI's `load` job: `cargo test --release --features laravel/database-postgres --test distributed load -- --ignored --nocapture`, with `TEST_DATABASE_URL` set. On a GitHub runner, in run 48599819892, 9,999 buyers raced for 2,000 tickets, standing, or seated in 100 rows of 20 with every buyer after the best seat left, or for 2,000 bundles of a standing ticket and a parking space: as guests, as signed-in buyers, and as signed-in buyers through a waiting room. Holds tried per second, four in five of them refused as sold out, which costs little, once the 2,000 were held:

| Each buyer holds | Batching | Guests | Signed in | Through a waiting room |
| --- | --- | --- | --- | --- |
| a standing ticket | off | 1,875 | 1,494 | 1,250 |
| a standing ticket | on | 19,812 | 15,268 | 14,942 |
| a seat | off | 1,398 | 1,177 | 1,010 |
| a seat | on | 14,255 | 13,026 | 10,500 |
| a ticket and parking, bundled | off | 989 | 851 | 756 |
| a ticket and parking, bundled | on | 10,521 | 9,105 | 8,596 |

Every run held all 2,000, and none was oversold. Through the waiting room, the buyers joined before the sale at 3,800 to 4,800 a second, were let in at 10,400 to 10,600 a second with 1,000 every 100 ms set, and read their admissions at 7,900 to 9,100 a second. Runners vary: 0.1.0's run was on a faster one, at 3,713 and 32,168 a second for guests' standing holds, and 2,759 and 10,491 for signed-in buyers', whose counts a batch didn't share then.

With batching, 64 holds cost about six statements and one short wait on the ticket type's row, where each hold alone costs as many, so a rush is written about ten times as fast. Seats add two statements, reading the best seats left and claiming them, per batch. Signed-in buyers' holds count against their limits and admissions in three to eight statements a batch, whatever its size. A bundle's hold is a hold of each of its ticket types, so a bundle of two costs about two holds, and the bundle's ticket types are read once a batch.

## Authorize who acts

The package decides what's true of a sale: stock, limits, statuses and signatures. It doesn't know who's asking. It ships no `TicketPolicy`, as Laravel Rust's `#[policy]` can't be generic over your user yet, and its calls act on whatever hold, order or ticket they're given. So check these before you call:

| Call | Check first |
| --- | --- |
| `Hold::find_active(id)`, then `checkout()` or `release()` | `hold.user_id == Some(user.ticketing_id())`. A guest's hold has no user, so keep its id in the guest's session rather than taking one from the request |
| `ticket.qr_code()`, `ticket.transfer_to(&friend)` | `ticket.user_id == Some(user.ticketing_id())` |
| `entry.hold()` of a waitlist entry | `entry.user_id == user.ticketing_id()` |
| A buyer's own `order.refund()` or `ticket.refund()` | `order.user_id == Some(user.ticketing_id())`, and leave out tickets they gave away: a refund voids a transferred ticket and pays its buyer back |
| `hold.pay(..)`, `order.cancel()`, refunds for others, `event.check_in(..)`, `Tickets::stats(..)` and the `ticketing:*` commands | Staff only |
| `.for_user(&user)`, `waiting_room().join(&user)`, `waitlist().join(&user)` | The signed-in user, never an id the request names |
| `.expires_in(..)`, `.success_url(..)`, `.cancel_url(..)` | Your own values, never the request's: a buyer would hold for a year, or be sent elsewhere after paying |

A few more things are yours to decide:

- **Limits count accounts.** `max_per_user` and an admission are each account's, so a guest has no limits, and one person with many accounts has many. Put a sale that bots will rush behind a waiting room, which only signed-in buyers get through, and make accounts cost something to open.
- **Rate-limit checkout**, since a promo code is a guess away.

## Test your application

`FakeGateway` stands in for Stripe, and its webhooks go through the same code a real payment does. Without `STRIPE_SECRET` in the test environment, the provider registered in `app::configure()` uses one, which a test resolves:

```rust
#[laravel::test]
async fn buying_a_ticket(app: Application) -> laravel::Result<()> {
    let gateway = app.resolve::<FakeGateway>().await;

    let checkout = ga.hold(2).for_user(&user).await?.checkout().await?;
    gateway.pay(&checkout.session_id).await?;                         // checkout.session.completed
    Webhooks::receive(gateway.refunded_webhook(&checkout.session_id)).await?; // charge.refunded, in full
    assert_eq!(user.tickets().count().await?, 0);
    Ok(())
}
```

A test that builds its own application can share one fake between its instances: `TicketingServiceProvider::new().gateway(gateway.clone())`. `gateway.fail(true)` makes every call fail, as an outage would, and `gateway.partly_refunded_webhook(&id, amount)` is a partial refund made in the dashboard. Each of `gateway.sessions()` keeps the `lines` checkout gave it, and the fake's checkout page shows them. `Outbox::publish()` publishes the events a test waits for, with `event::fake()` to record them.

**What Stripe is sent.** The Stripe gateway calls Stripe through the framework's HTTP client, so in a test whose application has `STRIPE_SECRET=sk_test_...`, `client::fake()` answers for Stripe and keeps each form, its `line_items` among them:

```rust
let http = client::fake().with("api.stripe.com/*", json!({ "id": "cs_test_1", "url": "https://checkout.stripe.com/c/pay/cs_test_1" }));
ga.hold(2).await?.checkout().with_promo("EARLY").await?;
let form = http.sent()[0].data();
assert_eq!(form["line_items[0][price_data][product_data][name]"], "2 × General admission");
```

**Time.** Holds run out, refunds are sent again and waiting rooms let batches in by the database's clock. `refresh_database` runs each test in one transaction, which stops that clock (PostgreSQL's `now()` is the transaction's start), and `app.travel(..)` moves only the application's clock. `laravel_ticketing::testing::travel(span)` lets `span` pass for the package's timers instead, then the sweeper and the waiting room's turn do what they would:

```rust
let hold = ga.hold(2).expires_in(10.minutes()).await?;
testing::travel(11.minutes()).await?;
assert_eq!(Tickets::sweep().await?.expired_holds, 1);  // its tickets are back on sale

testing::travel(1.hours()).await?;                     // past a refund's back-off
assert_eq!(Tickets::sweep().await?.refunds, 1);

testing::travel(10.seconds()).await?;                  // a room's next turn, every 10 s
WaitingRoom::admit().await?;                           // as the tick would
```

It moves each stored time the package compares with the clock back by `span`: holds' ends, refunds' and webhooks' back-offs, waiting rooms' openings and turns, admissions' ends, price tiers' and promo codes' windows. It's refused in production. The frozen clock is the moment the test's transaction began, a little before `laravel::now()` during the test, so to pass a time the test set from `laravel::now()`, such as a waiting room's `opens_at` an hour on, travel a little further: `61.minutes()`.

**Stripe's webhook.** `sign_stripe_webhook(body, secret, timestamp)` signs a recorded Stripe payload for the route, with `STRIPE_WEBHOOK_SECRET` the test's. The package acts only on sessions it opened, which it names in their metadata, so a payload to replay needs it:

| Event | Where the order is named |
| --- | --- |
| `checkout.session.completed`, `checkout.session.async_payment_succeeded`, `checkout.session.expired` | `data.object.metadata.ticketing_order_id`, with the session's `id`, `payment_intent`, `payment_status` (`paid`), `amount_total` and `currency` |
| `charge.refunded` | `data.object.metadata.ticketing_order_id`, which Stripe copies from the payment intent, with `payment_intent`, `amount_refunded` and `currency` |
| `refund.failed` | `data.object.metadata.ticketing_order_id`, with the refund's `id` |

The order's id is a string, as Stripe sends metadata. An event with an `account` is ignored, and so is one whose `ticketing_prefix` isn't the application's `STRIPE_PREFIX`. `tests/webhooks/checkout.session.completed.json` in this repository is a recorded one.

The package's own suite runs several `Application`s on one database, as separate servers: `cargo test` on SQLite, and on PostgreSQL or MySQL with `TEST_DATABASE_URL` and the driver's feature, as CI does.

## Trying it out

`examples/ticketing-demo` is a small box office: an event page, holds, Stripe Checkout in test mode (or the fake without keys), the webhook, my tickets with QR codes, and a check-in page. `tests/demo.rs` walks through it, and CI builds it.

```shell
cargo run --example ticketing-demo -- key:generate
cargo run --example ticketing-demo -- migrate
cargo run --example ticketing-demo -- serve
```

Open `http://localhost:8000`, sign in with a name, hold tickets, check out with the code `EARLY` and pay on the fake gateway's page, then paste a ticket's payload into the check-in page twice. For Stripe test mode, put `STRIPE_SECRET=sk_test_...` and `STRIPE_WEBHOOK_SECRET=whsec_...` in `.env`, and run `stripe listen --forward-to localhost:8000/stripe/webhook`.

## What isn't supported yet

Several prices for one seat, such as an adult's and a child's; choosing the seats of a bundle, whose holds take the best side by side; refunding part of a bundle; and taxes by the buyer's country, such as EU VAT for buyers abroad, or rounded on the total rather than on each line.

## License

MIT
