# API reference

Every public item of `laravel-ticketing`, by what it's for. `use laravel_ticketing::prelude::*;` brings in `Admission`, `Bundle`, `Error`, `Event`, `Fee`, `HasTickets`, `Hold`, `Money`, `Order`, `Pool`, `PriceTier`, `PromoCode`, `Refund`, `Seat`, `Section`, `TaxRate`, `Ticket`, `TicketType`, `TicketingError`, `Tickets` and `Venue`. Each item's doc comment has an example.

## Setup

| Item | What it does |
| --- | --- |
| `TicketingServiceProvider::new()` | Registers the migrations (named `0001_01_02_*`, to run before the application's own), the gateway, the webhook route, the commands, the sweeper's schedule, the outbox's and waiting rooms' ticks, the JSON body of refusals, and, with the fake gateway outside production, its checkout page |
| `TicketingServiceProvider::gateway(gateway)` | Uses this `PaymentGateway` instead of Stripe or the fake |
| `HasTickets` | Implemented by the application's user, keyed by a `u64` or an `i64` (`UserKey`): `ticketing_id()`, the `i64` the package's `user_id` columns hold; `ticketing_email()`; `tickets()` and `orders()`, queries as relations are; `holds()`, awaited for its `Hold`s |
| `TicketingConfig`, `StripeConfig` | The configuration sections below |
| `testing::travel(span)` | Lets `span` pass for the package's timers, under a test transaction's frozen clock: it moves holds' ends, refunds' and webhooks' back-offs, waiting rooms' openings and turns, admissions' ends, and price tiers' and promo codes' windows back by `span`. Refused in production |

## Models

Each is a `#[model]`: `create()`, `find`, `query()`, `update!` and route model binding work as for the application's models. A method that lists rows is a query, as a relation is, so `.get()`, `.count()` and `.filter(..)` follow it: `order.tickets().get().await?`, `hold.seats().get().await?`.

| Model | Table | Methods beyond the model's |
| --- | --- | --- |
| `Event` | `ticketing_events` | `ticket_types()`, `pools()`, `promo_codes()`, `bundles()`, `tax_rates()`, the rates of its ticket types without their own, `fees()`, `venue()`, `seat_map()`, `waiting_room()`, `check_in(payload)`; `max_per_user` caps a user across its types; deleting one with orders is refused |
| `TicketType` | `ticketing_ticket_types` | `hold(quantity)`, `hold_seats(seat_ids)`, `quote(quantity)`, `quote_seats(seat_ids)`, `available()`, `current_price()`, `waitlist()`, `price_tiers()`, `tax_rates()`, its own, which replace its event's, `applicable_tax_rates()`, its own or else its event's, in one query, `fees()`, its event's, `event()`, `pool()`, `seats()`, `add_seats(&section)`; `seated` once it has seats, when `capacity` is its number of seats; made or changed into another currency than its event's fixed fees and amounts off, it's refused, as is a change of its `pool_id` or `seated` while it has tickets held or sold, or deleting it with orders; deleting one releases its active holds first, a bundle's whole |
| `Pool` | `ticketing_pools` | `available()` |
| `PriceTier` | `ticketing_price_tiers` | |
| `PromoCode` | `ticketing_promo_codes` | `discount(&subtotal)`, which comes off the tickets before tax; `amount_off`, an `AmountOff`, the money a code created with `.amount_off(money)` takes off, in the currency of the event's ticket types, which `amount_off.money()` reads, or `percent_off`, a `Percent` from 0 to 100, `.percent_off(15)` or `.percent_off("12.5")`; codes are stored in capitals, created or changed |
| `TaxRate` | `ticketing_tax_rates` | One of an event's, or a ticket type's own: `name`, `percent` (a `Percent`, 0 to 100, `.percent(20)` or `.percent("8.875")`), `inclusive`, which is `true` unless created with `.inclusive(false)`, when it's added at checkout. Each rate on a line is a percentage of the same price, without the taxes it includes |
| `Fee` | `ticketing_fees` | One of an event's: created with `.amount(money)`, a ticket, or with `.per_order(true)` an order, in the currency of the event's ticket types, or `.percent("2.5")` of what the tickets cost after their discount; `amount`, a `FeeAmount`, which `amount.money()` reads, `percent`, a `Percent`, `per_order`, `taxed`, `absorbed`, `refundable`, which is `true` unless it says otherwise |
| `HoldRecord` | `ticketing_holds` | `seats()`, a query of `Seat`s; `parts()`, awaited for its parts; `subtotal`, what its tickets cost at their prices, each seat at its own, or for a part of a bundle's hold its share of the bundle's price, before any discount, tax added at checkout or fee; `admission_id`, the waiting room admission it counts against; `bundle_id`, `bundle_quantity` and `bundle_hold_id`, the first part's id, for a hold of a bundle; `Hold` wraps it |
| `Bundle` | `ticketing_bundles` | `hold(quantity)`, `quote(quantity)`, `ticket_types()`, whose `joined()` reads each with its `BundleItem`, the join row, with its `quantity` in one bundle; `add(&ticket_type)`, an `AddToBundle` with `.quantity(n)`; `price`, what one bundle costs |
| `Order` | `ticketing_orders` | `refund()`, `cancel()`, `tickets()`, `refunds()`, `lines()`, its `OrderLine`s in order; `subtotal`, `discount`, `tax` (every tax, those the prices include too), `fees` (those the buyer pays) and `total`, the subtotal less the discount, plus the fees and the taxes the prices don't include; `refunded` is what its refunds gave back; `bundle_id` for a bundle's, whose `quantity` is all its tickets; `checkout_expires_at`, `success_url` and `cancel_url`, what the checkout that opened its session asked the gateway for, which a retry asks again |
| `Ticket` | `ticketing_tickets` | `qr_code()`, `transfer_to(&user)`, `refund()`; `seat_id` and `seat_label` for a seat, `price`, which weighs its refund share, its share of the bundle's price for a bundle's; `bundle_number`, which of its order's bundles it's in, refunded together |
| `Refund` | `ticketing_refunds` | `tickets()`, `order()`; `amount` (the columns `amount` and `currency`), and the `tax` and `fees` in it, `quantity`, `reason`, `status`, `last_error` |
| `OrderLine` | `ticketing_order_lines` | A line of an order as checkout priced it, with the rates and fees in force then: `number` from 1, `kind` (`LineKind`: `Ticket`, `Seat`, `Bundle`, `Discount`, `Tax`, `Fee`), `parent`, the number of the line a discount, a tax or a bundle's ticket line is under, `description`, `ticket_type_id`, `seat_id`, `bundle_id`, `tax_rate_id`, `fee_id`, `quantity`, `unit_price`, `amount` (negative for a discount; the columns `amount` and `currency`), `base`, what a tax's or a percentage fee's `percent` is of, `inclusive`, `absorbed`, `refundable`; `counts()`, whether the total adds it. Updating or deleting one fails, as refunds are shared out from them. Orders made before 0.2 have a line of what they cost and one of their discount |
| `WaitlistEntry` | `ticketing_waitlist_entries` | `hold()` |
| `Venue` | `ticketing_venues` | `sections()` |
| `Section` | `ticketing_sections` | `seats()`, `add_row(name, numbers)`: an `AddRow` with `.accessible(numbers)`, `.companion(numbers)`, awaited for the row's `Seat`s |
| `Seat` | `ticketing_seats` | `row`, `number`, `label`, `row_index`, `position`, `rank` (lower is better), `accessible`, `companion`, `x` and `y` in its section |
| `EventSeat` | `ticketing_event_seats` | One per event and seat on sale: `ticket_type_id`, its own `price`, `rank`, `status`, `hold_id`, `held_price` |

Statuses: `LineKind` (above), `HoldStatus` (`Active`, `Paid`, `Expired`, `Released`), `OrderStatus` (`Pending`, `Paid`, `Expired`, `Cancelled`, `Refunding`, `Refunded`, and `as_str()`), `TicketStatus` (`Valid`, `Refunded`, `Cancelled`), `RefundStatus` (`Pending`, `Refunded`, `Failed`), `WaitlistStatus` (`Waiting`, `Offered`, `Converted`, `Expired`, `Left`), `SeatStatus` (`Available`, `Held`, `Sold`). These, `Admission`, `PaymentEvent`, `Received` and `Error` are `#[non_exhaustive]`: a later version may add a variant, so a `match` needs a `_` arm. So are the models, the events, `CheckoutRequest`, `CheckoutSession`, `Payment`, `FakeSession`, `FakeRefund`, `Sweep`, `Stats`, the seat map's structs and the configuration sections: a later version may add a field, so code outside the package reads them and doesn't build them. `Money`, `Webhook` and `GatewaySession`, which an application or its gateway builds, aren't.

`Money` is [laravel-currency](https://github.com/riseno/laravel-currency)'s, with its `stripe` feature, re-exported with its `Currency` and `Rounding`: `Money { amount, currency }`, `Copy`, the amount in the currency's minor units as ISO 4217 counts them (cents for USD, yen for JPY, fils for KWD, whole krónur for ISK). `Money::of("49.00", "USD")?`, `Money::of(49, "USD")?` (an integer is whole units), `Money::of_minor(4900, "USD")?`, `times(n)?`, `add(money)?`, `format()` and the rest are laravel-currency's, which its `docs/api.md` lists, and `Display` is `49.00 USD`. A model field `price: Money` is the columns `price_amount` and `price_currency`, the code in capitals, and its JSON is `{"amount": 4900, "currency": "USD"}`; a refund's and an order line's `amount` are the columns `amount` and `currency`. Money a model may not have is in two nullable columns, as `#[embed]` takes no `Option<Money>`: a fee's `amount`, a `FeeAmount` (`amount`, `currency`), and a promo code's `amount_off`, an `AmountOff` (`amount_off`, `amount_off_currency`), set with money, or `None::<Money>`, read with `money()`, and money or `null` in JSON. Stripe is sent `money.to_stripe_amount()`, its own units (`500000` for 5,000 ISK), and its webhooks' amounts are read with `Money::from_stripe`. Discounts, taxes, percentage fees and refund shares the package works out are amounts Stripe takes: discounts rounded down by laravel-currency's `for_stripe(Rounding::Down)`, each tax and percentage fee rounded half up, once, on its own line, and shares split by `allocate_for_stripe`: whole ariary for MGA, tens of fils for BHD, JOD, KWD, OMR and TND, and hundredths of the dinar for IQD and LYD. In a currency the application defined, they're in its minor units.

`Percent` is every percentage, a tax rate's, a fee's, a promo code's and a line's: exact, stored as its decimal text, JSON as that text (`"8.875"`), and shown as the number. Its setters take what laravel-currency's money takes, an integer or decimal text, never a float; text that isn't a number is refused with the model's own error, as a percent past 100 is. A fee of an amount, a code of an amount off and a line without a rate have none, which `is_some()` tells and which shows as nothing and is `null` in JSON. It parses with `"2.5".parse::<Percent>()`.

## Selling

| Item | What it does |
| --- | --- |
| `ticket_type.hold(quantity)` | A `HoldRequest`: `.for_user(&user)`, `.expires_in(span)`, `.accessible()`, `.admission(token)`, then await for a `Hold`. For a ticket type with seats, the best side by side; for a sale with a waiting room, the buyer's admission token is needed |
| `ticket_type.hold_seats(seat_ids)` | A `HoldRequest` for these seats, one ticket each: all of them, or a refusal |
| `bundle.hold(quantity)` | A `HoldRequest` for every ticket type in the bundle, `quantity` times what one has: a hold of each, made together, or the first one's refusal; the `Hold` is the first, and `parts()` lists them |
| `ticket_type.add_seats(&section)` | An `AddSeats`: `.rows(names)`, `.price(money)`, then await for how many went on sale; those on sale already are left as they are |
| `event.seat_map()` | A `SeatMap { event_id, venue_id, sections }` of `MapSection { id, name, rows }`, `MapRow { name, seats }` and `MapSeat { id, number, label, x, y, accessible, companion, ticket_type_id, price, status }`, with `is_available()`; it serializes to JSON |
| `event.waiting_room()` | The event's `WaitingRoom`: `create()`, `join(&user)` and `admission(&user)` (an `Admission`, or `None` when not in line), `leave(&user)`, `close()` |
| `WaitingRoom::create()` | A `CreateWaitingRoom`: `.opens_at(time)` (now), `.admit(buyers)` (100), `.every(span)` (10 seconds), `.admission_lasts(span)` (10 minutes), `.max_per_admission(tickets)` (the event's `max_per_user`, or 4), then await to set the room up; on a room there is, only what it names changes |
| `Admission` | `Early { opens_at }`, before the sale opens, when places are drawn at random; `Waiting { position, expected_at }`; `Admitted { token, quantity, expires_at }`; `Expired`, when joining again goes to the back. It serializes with a `status` |
| `WaitingRoom::admit()` | Lets the next batch of every waiting room whose turn has come in, and returns how many; the tick runs it every second on every server |
| `Hold<Unpaid>` | `checkout()`, `release()`, `pay(payment)`, which first closes the buyer's open checkout session at the gateway, or fails with `Gateway` and records nothing; `Hold::find_active(id)`; dereferences to `HoldRecord` |
| `Hold<Paid>` | `order()`, `issue()`, which returns the tickets once |
| `Unpaid`, `Paid` | The hold's states |
| `ticket_type.quote(quantity)`, `ticket_type.quote_seats(seat_ids)`, `bundle.quote(quantity)` | A `QuoteRequest`: `.with_promo(code)`, checked as checkout checks it, without taking a use, then await for a `Quote { lines, subtotal, discount, tax, fees, total }`: the lines a checkout would write now, through checkout's own pricing, unsaved (`id` and `order_id` 0), and their totals, as JSON for a price page. It holds nothing and checks no stock or limits, so the hold can still refuse; `quote(n)` of a ticket type with seats prices the best a hold would take now, and `quote_seats` the seats chosen, whatever their status |
| `Checkout` | From `hold.checkout()`: `.with_promo(code)`, `.email(address)`, `.idempotency_key(key)`, `.success_url(url)`, `.cancel_url(url)`, then await for a `CheckoutSession { order, session_id, url }` |
| `Payment::offline(reference)` | A payment taken outside a gateway, for `hold.pay` |
| `order.refund()`, `ticket.refund()` | A `RefundRequest`: `.tickets(&tickets)`, `.amount(money)`, then await for a `Refund`. Without either, everything left of the order but its fees that aren't refundable; a ticket's share is its share of each of the order's lines, so of its tax and fees too. `.amount` alone is money only, with the tickets kept, and may give back of an order whose tickets were all refunded, such as the fees they kept; its `tax` and `fees`, as a dashboard's or a late payment's refund's, are in proportion to what's left of each. A ticket of a bundle is refunded with the others of its bundle |
| `event.check_in(payload)` | A `CheckIn` at the event's door: `.at_gate(gate)`, then await for the `Ticket`; another event's ticket is `WrongEvent` |
| `Waitlist` | From `ticket_type.waitlist()`: `join(&user)` (a `JoinWaitlist` with `.quantity(n)` and `.admission(token)`, which a sale with a waiting room needs), `leave(&user)`, `position(&user)`, `waiting()` |
| `Tickets::sweep()` | Expires holds, retries webhooks and refunds, issues missing tickets; returns a `Sweep` |
| `Tickets::stats(&event)` | Each ticket type's and pool's `Stats` |

## Payments

| Item | What it does |
| --- | --- |
| `PaymentGateway` | `name()`, `create_checkout(&CheckoutRequest)`, `expire_checkout(&order)`, which is fine for a session that expired already and fails with `PaidElsewhere` for one that was paid, `refund(&order, &amount, idempotency_key)`, all or part of the payment; every amount is `Money`, in ISO 4217's minor units |
| `CheckoutRequest` | `order`, `lines`, the order's `OrderLine`s, `description`, `success_url`, `cancel_url`, `idempotency_key`, `expires_at`: when the hold runs out, for the session to close then, or as soon after as the gateway allows. Stripe gets it clamped to 30 minutes to a day, counted from the order's creation, 40 minutes after it for a shorter hold, and the first checkout's time is kept on the order, `checkout_expires_at`, so a retry sends the same however late it comes. A first try that never reached Stripe, whose time is too soon for a new session when it's retried, is asked again with a new one |
| `GatewaySession` | `id`, `url` |
| `Stripe::new(secret)` | The Stripe gateway (feature `stripe`): a session's line items are the order's tickets, seats or bundles after their discount, its fees the buyer pays, and its taxes added at checkout, a line a rate, which come to its total; or one line of the total, past Stripe's 100. A line without a discount is its quantity at its unit price, and one with a discount one item of what it comes to, named as `2 × Lawn`. It calls Stripe through the framework's HTTP client, so `client::fake()` answers for it in a test |
| `FakeGateway` | `new()`, `sessions()`, `refunds()`, `expired()`, `fail(bool)`, `pay(session)`, `paid(session)`, `expired_webhook(session)`, `refunded_webhook(session)`, `partly_refunded_webhook(session, amount_refunded)`; `FakeSession` (with the `expires_at` checkout asked for, and the `lines` it gave, which the fake's checkout page shows), `FakeRefund`. An application resolves the one the provider registers without `STRIPE_SECRET`: `app.resolve::<FakeGateway>().await` |
| `/ticketing/fake-checkout/{session}` | The fake's checkout page, routed outside production with the fake gateway only: the order, and buttons that `POST` to `/pay`, sending the payment's webhook, then to the checkout's success URL, or to `/cancel`, sending the session's expiry, which gives the hold back, then to its cancel URL (its `.success_url(..)` and `.cancel_url(..)`, else `TICKETING_SUCCESS_URL` and `TICKETING_CANCEL_URL`, or their defaults) |
| `Webhooks::receive(webhook)` | Stores a `Webhook { id, gateway, kind, event }` once per gateway and id, and handles its `PaymentEvent` (`Paid { session_id, payment_id, order_id, amount }`, left unsettled when `amount` isn't the order's total, so a gateway that counts in other units than ISO 4217's converts its amounts first, as `Money::from_stripe` does Stripe's, `Expired`, `Refunded { payment_id, amount_refunded }`, the payment's total refunded so far, and `RefundFailed { refund_id }`, the gateway's id of a refund it took and couldn't pay back); returns `Received` (`Handled`, `Duplicate`, `Deferred(error)`, `Ignored`) |
| `stripe_webhook` | The `POST` handler the provider routes at `STRIPE_WEBHOOK_PATH`; it ignores an event that `stripe_event_is_for` says is another application's |
| `verify_stripe_signature`, `sign_stripe_webhook`, `parse_stripe_event` | Stripe's `t=…,v1=…` signature scheme, and its events as a `Webhook`: checkout events only of sessions the package opened, and none of a connected account's. The package's sessions, their payment intents (so their charges) and its refunds carry `metadata[ticketing_order_id]`, the order's id as a string, which a recorded event needs to be replayed, and with `STRIPE_PREFIX`, `metadata[ticketing_prefix]` |
| `stripe_event_is_for(body, prefix)` | Whether a Stripe event is the application's with this `STRIPE_PREFIX`: not when it carries another `ticketing_prefix`, or one when `prefix` is `None`; yes when it carries none, as a session opened before the prefix was set. For an application that hands `parse_stripe_event`'s webhooks to `Webhooks::receive` itself |

## Events

Written to `ticketing_outbox` in the transaction that made the change, then dispatched as Laravel events. Each has an `id`, a ULID that's the same on every delivery, and implements `TicketingEvent` (`NAME`, `id()`), `Event` and `Queueable`. A listener takes `laravel::event::Event<OrderPaid>`, with the path written out, as the prelude's `Event` is the package's model:

```rust
#[listener(queued)]
async fn email_tickets(paid: laravel::event::Event<OrderPaid>) -> laravel::Result<()> {
    // ..
    Ok(())
}
```

| Event | Fields besides `id` | When |
| --- | --- | --- |
| `TicketsHeld` | `hold_id`, `ticket_type_id`, `user_id`, `quantity` | A hold took stock, a waitlist offer included |
| `HoldExpired` | the same | A hold ran out unpaid |
| `HoldReleased` | the same | A hold was released, or its checkout session expired |
| `OrderPaid` | `order_id`, `user_id`, `subtotal`, `discount`, `tax`, `fees`, `total`, `late` | A payment settled; `late` when it came after the hold ran out. Paid through the gateway or free, its tickets are issued in the same transaction, so they exist when it's published; after a box office's `hold.pay(..)`, they come with `issue()` |
| `TicketIssued` | `ticket_id`, `order_id`, `ticket_type_id`, `user_id` | A ticket was issued |
| `TicketTransferred` | `ticket_id`, `from_user_id`, `to_user_id` | A ticket changed hands |
| `TicketCheckedIn` | `ticket_id`, `event_id`, `gate` | A ticket was admitted |
| `RefundIssued` | `refund_id`, `order_id`, `user_id`, `amount`, `tax`, `fees`, `ticket_ids`, `reason` | A refund of some or all of an order reached the gateway, or was made in its dashboard |
| `RefundFailed` | `refund_id`, `order_id`, `user_id`, `amount` | A refund the gateway took failed since, so the buyer is to be paid back another way |
| `OrderRefunded` | `order_id`, `user_id`, `amount`, `reason` | Every ticket of the order was refunded, and the last refund reached the gateway |
| `OrderCancelled` | `order_id`, `user_id` | A paid order was cancelled without a refund |
| `WaitlistOffered` | `waitlist_entry_id`, `hold_id`, `ticket_type_id`, `user_id`, `quantity` | Returned stock was held for the next in line |
| `WaitingRoomAdmitted` | `event_id`, `user_id`, `quantity`, `expires_at` | A buyer was let in from the event's waiting room |

| Item | What it does |
| --- | --- |
| `Outbox::publish()` | Publishes what's waiting, with a lease per row; safe on every server |
| `Outbox::pending()` | How many events wait |
| `Inbox::once(consumer, event_id, work)` | Runs `work` once per consumer and event id, in a transaction with the mark |

## Errors

`Error` converts into `laravel::Error` with its status. `TicketingError`, in the prelude, gives `laravel::Error` a check per variant, `is_` and its name in snake case, such as `error.is_sold_out()`; `Error::from_laravel(&error)` gets the refusal back to match on its fields.

- **`Display`** is the developer's message, which names the call to make next. It's logged at `debug` when a refusal is rendered.
- **`message()`** is the buyer's, or staff's, in plain words, with no code in it: what to show.
- **`code()`** is the variant in snake case, as its check names it: `sold_out` for `SoldOut`.
- **A request that expects JSON** gets the refusal's status and `{"message": message(), "error": code(), ..}` with the variant's fields by name, such as `{"message": "Only 2 VIP tickets left.", "error": "sold_out", "ticket_type": "VIP", "requested": 3, "available": 2}`. `AlreadyCheckedIn`'s `at` is an RFC 3339 time, and `RefundTooLarge`'s amounts are money, as `{"amount": 4900, "currency": "USD"}`. A variant's own `message` field is in the plain message. A page gets the framework's error page, and a `5xx` the framework's response.

| Variant | Status | When |
| --- | --- | --- |
| `SoldOut { ticket_type, requested, available }` | 409 | Fewer are left than asked for, on the type or its pool |
| `NotOnSale { ticket_type }` | 409 | The type has price tiers and none is on |
| `InvalidQuantity { quantity }` | 422 | A hold or waitlist entry for less than one |
| `OrderLimitExceeded { ticket_type, max }` | 422 | More than `max_per_order` |
| `UserLimitExceeded { ticket_type, max, already }` | 422 | Past the type's `max_per_user` |
| `EventLimitExceeded { event, max, already }` | 422 | Past the event's `max_per_user`, across its types |
| `HoldExpired { hold }` | 410 | Checkout of a hold whose time is up |
| `HoldClosed { hold, status }` | 409 | Checkout of a released, expired or paid hold |
| `PaidElsewhere { order }` | 409 | A box office's `hold.pay(..)` of an order paid already: at its checkout session, though the gateway's webhook may not have come yet, or by another payment. Take no money for it |
| `PromoCodeNotFound { code }` | 422 | No such code for the event |
| `PromoCodeUsedUp { code, max_uses }` | 422 | Every use is taken |
| `PromoCodeExpired { code }` | 422 | Past `expires_at` |
| `IdempotencyKeyReused { key }` | 422 | A checkout key used with another of the buyer's holds |
| `AlreadyCheckedIn { at, gate }` | 409 | A second scan, or a transfer of a used ticket |
| `InvalidTicket` | 422 | A forged, misread or replaced payload |
| `TicketVoid { ticket, status }` | 409 | A refunded or cancelled ticket, scanned or refunded again |
| `WrongEvent { ticket }` | 409 | A ticket for another event than the one checking it in |
| `NotTheHolder { ticket }` | 409 | A transfer of a ticket that moved since it was loaded |
| `OrderNotPaid { order, status, action }` | 409 | A refund or cancellation of an unpaid order, or of tickets of one refunded in full, or tickets issued for one refunded or cancelled since it was paid |
| `TicketsUsed { order, action }` | 409 | A refund or cancellation with a checked-in ticket |
| `RefundTooLarge { order, requested, refundable }` | 422 | An amount past what the order has left to refund |
| `InvalidRefund { order, message }` | 422 | No tickets named, a ticket of another order, or an amount of nothing or in another currency |
| `SeatTaken { seats }` | 409 | Chosen seats another buyer holds or bought, by label |
| `SeatNotForSale { ticket_type, seat }` | 422 | A seat the ticket type doesn't sell for its event, or a seat for a type without seats |
| `NoSeatsTogether { ticket_type, requested, accessible }` | 409 | No block of that many side by side is left, with an accessible seat when asked |
| `AccessibleSeat { seat }` | 422 | A chosen accessible seat, without `.accessible()` |
| `CompanionSeat { seat }` | 422 | A chosen companion seat, without an accessible seat |
| `InvalidSeats { message }` | 422 | A row without seats or named twice, seats of another venue, a price in another currency, or seats for a ticket type that sold without them |
| `NoWaitingRoom { event }` | 404 | Joining the waiting room of an event without one |
| `AdmissionRequired { event }` | 403 | A hold or a waitlist join without an admission token, of a sale with a waiting room |
| `InvalidAdmission { message }` | 403 | A forged token, another event's or another buyer's, or one given up by leaving or joining again |
| `AdmissionExpired { expired_at }` | 410 | A hold with an admission whose time ran out |
| `AdmissionUsedUp { quantity, used }` | 422 | A hold past what the admission's holds may have, or a late box-office payment past it |
| `InvalidWaitingRoom { message }` | 422 | A waiting room that lets nobody in, or for no time |
| `InvalidBundle { bundle, message }` | 422 | A bundle with no ticket types, a ticket type of another event or in another currency, or a quantity under one in it |
| `InvalidTaxRate { tax_rate, message }` | 422 | A tax rate without a name, or whose percent isn't a number from 0 to 100 |
| `InvalidFee { fee, message }` | 422 | A fee created or changed without a name, with both an amount and a percent or neither, a percentage per order, an amount below nothing or in another currency than the event's tickets; at checkout, one below nothing or in another currency than the order's; a ticket type made or changed into another currency than the fee's. Each message says what to do instead |
| `InvalidPromoCode { code, message }` | 422 | A promo code created or changed with a percentage off that isn't a number from 0 to 100, or an amount off below nothing or in another currency than the event's tickets; a ticket type made or changed into another currency than the amount off's. Each message says what to do instead |
| `TicketTypeInUse { ticket_type, change }` | 409 | A ticket type's `pool_id` or `seated` changed while it has tickets held or sold; `change` is `pool` or `seats` |
| `NotDeletable { name }` | 409 | Deleting an event or a ticket type that has orders, its own or a bundle's |
| `Gateway(message)` | 502 | The gateway refused or was unreachable, or couldn't close the session of a hold paid at a box office |
| `InvalidSignature(message)` | 400 | A webhook whose signature doesn't match |
| `NotConfigured(message)` | 500 | A missing setting, such as the QR key |

## Configuration

| Variable | Default | What it sets |
| --- | --- | --- |
| `TICKETING_HOLD_MINUTES` | `10` | How long a hold lasts |
| `TICKETING_WAITLIST_HOLD_MINUTES` | `15` | How long a waitlist offer lasts |
| `TICKETING_BATCH_HOLDS` | `false` | Each server writes its holds of a ticket type, or of a bundle, in batches of up to 64: one stock update per batch, and the buyers' counts against their limits and admissions read and written once, each shared out first come, first served when it runs out; a hold made inside the app's own transaction is made in it, not batched |
| `TICKETING_QR_KEY` | `APP_KEY` | The key that QR payloads' and admission tokens' signing key is drawn from, the same on every server |
| `TICKETING_SUCCESS_URL` | `APP_URL/tickets` | Where Stripe sends a buyer who paid |
| `TICKETING_CANCEL_URL` | `APP_URL` | Where Stripe sends a buyer who left |
| `STRIPE_SECRET` | unset: the fake gateway | Stripe's secret key |
| `STRIPE_WEBHOOK_SECRET` | | The webhook endpoint's signing secret |
| `STRIPE_WEBHOOK_PATH` | `/stripe/webhook` | The webhook route |
| `STRIPE_WEBHOOK_TOLERANCE` | `300` | How old a signature may be, in seconds |
| `STRIPE_API_BASE` | `https://api.stripe.com` | Stripe's API, for a mock server |
| `STRIPE_PREFIX` | unset | The application's own name on a Stripe account it shares, such as `shop`: it starts the idempotency keys (`shop-ticketing-order-7-checkout`), and tags sessions, payments and refunds as `metadata[ticketing_prefix]`, so the webhook route ignores other applications' events. Unset, the keys are `ticketing-order-7-checkout`, `ticketing-order-7-expire` and `ticketing-refund-3`, and nothing is tagged |

## Console

| Command | What it does |
| --- | --- |
| `ticketing:sweep` | `Tickets::sweep()`; scheduled every minute (`SweepCommand`), so `schedule:run` every minute from cron, or `schedule:work`, must run, or holds that ran out keep their tickets |
| `ticketing:stats <event>` | The event's stock, check-ins and waitlist (`StatsCommand`) |
| `ticketing:outbox:publish` | `Outbox::publish()` once (`PublishCommand`) |
| `ticketing:bench [--tickets N] [--buyers N] [--concurrency N] [--force]` | Races buyers for a new event's tickets, reports holds tried and held per second, and checks nothing was oversold (`BenchCommand`) |

## Tables

`ticketing_venues`, `ticketing_sections`, `ticketing_seats`, `ticketing_event_seats` (one per event and seat on sale), `ticketing_events`, `ticketing_pools`, `ticketing_ticket_types`, `ticketing_price_tiers`, `ticketing_promo_codes`, `ticketing_tax_rates`, `ticketing_fees`, `ticketing_purchases` (each user's count per type), `ticketing_event_purchases` (and per event), `ticketing_holds`, `ticketing_orders`, `ticketing_order_lines` (each order's lines, as priced), `ticketing_refunds`, `ticketing_idempotency_keys`, `ticketing_tickets`, `ticketing_waitlist_entries`, `ticketing_webhook_events` (one per gateway and event id), `ticketing_outbox`, `ticketing_inbox`, `ticketing_waiting_rooms` (one per event, with its turn), `ticketing_waiting_room_entries` (one per event and buyer: their place, then their admission), `ticketing_bundles`, `ticketing_bundle_items` (one per bundle and ticket type in it, with how many).
