# API reference

Every public item of `laravel-ticketing`, by what it's for. `use laravel_ticketing::prelude::*;` brings in `Error`, `Event`, `HasTickets`, `Hold`, `Money`, `Order`, `Pool`, `PriceTier`, `PromoCode`, `Ticket`, `TicketType` and `Tickets`. Each item's doc comment has an example.

## Setup

| Item | What it does |
| --- | --- |
| `TicketingServiceProvider::new()` | Registers the migrations, gateway, webhook route, commands, sweeper schedule and outbox tick |
| `TicketingServiceProvider::gateway(gateway)` | Uses this `PaymentGateway` instead of Stripe or the fake |
| `HasTickets` | Implemented by the application's user: `ticketing_id()`, `ticketing_email()`, `tickets()`, `holds()`, `orders()` |
| `TicketingConfig`, `StripeConfig` | The configuration sections below |

## Models

Each is a `#[model]`: `create()`, `find`, `query()`, `update!` and route model binding work as for the application's models.

| Model | Table | Methods beyond the model's |
| --- | --- | --- |
| `Event` | `ticketing_events` | `ticket_types()`, `pools()`, `promo_codes()` |
| `TicketType` | `ticketing_ticket_types` | `available()`, `current_price()`, `waitlist()`, `price_tiers()`, `event()`, `pool()` |
| `Pool` | `ticketing_pools` | `available()` |
| `PriceTier` | `ticketing_price_tiers` | |
| `PromoCode` | `ticketing_promo_codes` | `discount(&subtotal)`; codes are stored in capitals |
| `HoldRecord` | `ticketing_holds` | `subtotal()`; `Hold` wraps it |
| `Order` | `ticketing_orders` | `refund()`, `cancel()`, `tickets()` |
| `Ticket` | `ticketing_tickets` | `qr_code()`, `transfer_to(&user)` |
| `WaitlistEntry` | `ticketing_waitlist_entries` | `hold()` |

Statuses: `HoldStatus` (`Active`, `Paid`, `Expired`, `Released`), `OrderStatus` (`Pending`, `Paid`, `Expired`, `Cancelled`, `Refunding`, `Refunded`, and `as_str()`), `TicketStatus` (`Valid`, `Refunded`, `Cancelled`), `WaitlistStatus` (`Waiting`, `Offered`, `Converted`, `Expired`, `Left`).

`Money { amount, currency }`: `Money::new(amount, currency)`, `Money::usd(cents)`, `Money::eur(cents)`, `with_amount(n)`, `times(n)`, and `Display` as `49.00 USD`. A model field `price: Money` is the columns `price_amount` and `price_currency`.

## Selling

| Item | What it does |
| --- | --- |
| `Tickets::hold(&ticket_type, quantity)` | A `HoldRequest`: `.for_user(&user)`, `.expires_in(span)`, then await for a `Hold` |
| `Hold<Unpaid>` | `checkout()`, `release()`, `pay(payment)`, `Hold::find_active(id)`; dereferences to `HoldRecord` |
| `Hold<Paid>` | `order()`, `issue()`, which returns the tickets once |
| `Unpaid`, `Paid` | The hold's states |
| `Checkout` | From `hold.checkout()`: `.with_promo(code)`, `.email(address)`, `.idempotency_key(key)`, `.success_url(url)`, `.cancel_url(url)`, then await for a `CheckoutSession { order, session_id, url }` |
| `Payment::offline(reference)` | A payment taken outside a gateway, for `hold.pay` |
| `Tickets::check_in(payload)` | A `CheckIn`: `.at_gate(gate)`, `.for_event(&event)`, then await for the `Ticket` |
| `Waitlist` | From `ticket_type.waitlist()`: `join(&user)` (a `JoinWaitlist` with `.quantity(n)`), `leave(&user)`, `position(&user)`, `waiting()` |
| `Tickets::sweep()` | Expires holds, retries webhooks and refunds, issues missing tickets; returns a `Sweep` |
| `Tickets::stats(&event)` | Each ticket type's and pool's `Stats` |

## Payments

| Item | What it does |
| --- | --- |
| `PaymentGateway` | `name()`, `create_checkout(&CheckoutRequest)`, `expire_checkout(&order)`, `refund(&order, idempotency_key)` |
| `CheckoutRequest` | `order`, `description`, `success_url`, `cancel_url`, `idempotency_key` |
| `GatewaySession` | `id`, `url` |
| `Stripe::new(secret)` | The Stripe gateway (feature `stripe`) |
| `FakeGateway` | `new()`, `sessions()`, `refunds()`, `expired()`, `fail(bool)`, `pay(session)`, `paid(session)`, `expired_webhook(session)`, `refunded_webhook(session)`; `FakeSession`, `FakeRefund` |
| `Webhooks::receive(webhook)` | Stores a `Webhook { id, gateway, kind, event }` once and handles its `PaymentEvent` (`Paid`, `Expired`, `Refunded`); returns `Received` (`Handled`, `Duplicate`, `Deferred(error)`, `Ignored`) |
| `stripe_webhook` | The `POST` handler the provider routes at `STRIPE_WEBHOOK_PATH` |
| `verify_stripe_signature`, `sign_stripe_webhook`, `parse_stripe_event` | Stripe's `t=…,v1=…` signature scheme, and its events as a `Webhook` |

## Events

Written to `ticketing_outbox` in the transaction that made the change, then dispatched as Laravel events. Each has an `id`, a ULID that's the same on every delivery, and implements `TicketingEvent` (`NAME`, `id()`), `Event` and `Queueable`.

| Event | Fields besides `id` | When |
| --- | --- | --- |
| `TicketsHeld` | `hold_id`, `ticket_type_id`, `user_id`, `quantity` | A hold took stock, a waitlist offer included |
| `HoldExpired` | the same | A hold ran out unpaid |
| `HoldReleased` | the same | A hold was released, or its checkout session expired |
| `OrderPaid` | `order_id`, `user_id`, `total`, `late` | A payment settled; `late` when it came after the hold ran out |
| `TicketIssued` | `ticket_id`, `order_id`, `ticket_type_id`, `user_id` | A ticket was issued |
| `TicketTransferred` | `ticket_id`, `from_user_id`, `to_user_id` | A ticket changed hands |
| `TicketCheckedIn` | `ticket_id`, `event_id`, `gate` | A ticket was admitted |
| `OrderRefunded` | `order_id`, `user_id`, `amount`, `reason` | A refund reached the gateway, or was made in its dashboard |
| `OrderCancelled` | `order_id`, `user_id` | A paid order was cancelled without a refund |
| `WaitlistOffered` | `waitlist_entry_id`, `hold_id`, `ticket_type_id`, `user_id`, `quantity` | Returned stock was held for the next in line |

| Item | What it does |
| --- | --- |
| `Outbox::publish()` | Publishes what's waiting, with a lease per row; safe on every server |
| `Outbox::pending()` | How many events wait |
| `Inbox::once(consumer, event_id, work)` | Runs `work` once per consumer and event id, in a transaction with the mark |

## Errors

`Error` converts into `laravel::Error` with its status; `Error::from_laravel(&error)` gets it back.

| Variant | Status | When |
| --- | --- | --- |
| `SoldOut { ticket_type, requested, available }` | 409 | Fewer are left than asked for, on the type or its pool |
| `NotOnSale { ticket_type }` | 409 | The type has price tiers and none is on |
| `InvalidQuantity { quantity }` | 422 | A hold or waitlist entry for less than one |
| `OrderLimitExceeded { ticket_type, max }` | 422 | More than `max_per_order` |
| `UserLimitExceeded { ticket_type, max, already }` | 422 | Past `max_per_user` |
| `HoldExpired { hold }` | 410 | Checkout of a hold whose time is up |
| `HoldClosed { hold, status }` | 409 | Checkout of a released, expired or paid hold |
| `PromoCodeNotFound { code }` | 422 | No such code for the event |
| `PromoCodeUsedUp { code, max_uses }` | 422 | Every use is taken |
| `PromoCodeExpired { code }` | 422 | Past `expires_at` |
| `IdempotencyKeyReused { key }` | 422 | A checkout key used with another hold |
| `AlreadyCheckedIn { at, gate }` | 409 | A second scan, or a transfer of a used ticket |
| `InvalidTicket` | 422 | A forged, misread or replaced payload |
| `TicketVoid { ticket, status }` | 409 | A refunded or cancelled ticket |
| `WrongEvent { ticket }` | 409 | A ticket for another event than `for_event` |
| `NotTheHolder { ticket }` | 409 | A transfer of a ticket that moved since it was loaded |
| `OrderNotPaid { order, status, action }` | 409 | A refund or cancellation of an unpaid order |
| `TicketsUsed { order, action }` | 409 | A refund or cancellation with a checked-in ticket |
| `Gateway(message)` | 502 | The gateway refused or was unreachable |
| `InvalidSignature(message)` | 400 | A webhook whose signature doesn't match |
| `NotConfigured(message)` | 500 | A missing setting, such as the QR key |

## Configuration

| Variable | Default | What it sets |
| --- | --- | --- |
| `TICKETING_HOLD_MINUTES` | `10` | How long a hold lasts |
| `TICKETING_WAITLIST_HOLD_MINUTES` | `15` | How long a waitlist offer lasts |
| `TICKETING_BATCH_HOLDS` | `false` | The per-server single writer for holds |
| `TICKETING_QR_KEY` | `APP_KEY` | The key that signs QR payloads, the same on every server |
| `TICKETING_SUCCESS_URL` | `APP_URL/tickets` | Where Stripe sends a buyer who paid |
| `TICKETING_CANCEL_URL` | `APP_URL` | Where Stripe sends a buyer who left |
| `STRIPE_SECRET` | unset: the fake gateway | Stripe's secret key |
| `STRIPE_WEBHOOK_SECRET` | | The webhook endpoint's signing secret |
| `STRIPE_WEBHOOK_PATH` | `/stripe/webhook` | The webhook route |
| `STRIPE_WEBHOOK_TOLERANCE` | `300` | How old a signature may be, in seconds |
| `STRIPE_API_BASE` | `https://api.stripe.com` | Stripe's API, for a mock server |

## Console

| Command | What it does |
| --- | --- |
| `ticketing:sweep` | `Tickets::sweep()`; scheduled every minute (`SweepCommand`) |
| `ticketing:stats <event>` | The event's stock, check-ins and waitlist (`StatsCommand`) |
| `ticketing:outbox:publish` | `Outbox::publish()` once (`PublishCommand`) |
| `ticketing:bench [--tickets N] [--buyers N] [--concurrency N] [--force]` | Races buyers for a new event's tickets, reports holds per second, and checks nothing was oversold (`BenchCommand`) |

## Tables

`ticketing_events`, `ticketing_pools`, `ticketing_ticket_types`, `ticketing_price_tiers`, `ticketing_promo_codes`, `ticketing_purchases` (each user's count per type), `ticketing_holds`, `ticketing_orders`, `ticketing_idempotency_keys`, `ticketing_tickets`, `ticketing_waitlist_entries`, `ticketing_webhook_events`, `ticketing_outbox`, `ticketing_inbox`.
