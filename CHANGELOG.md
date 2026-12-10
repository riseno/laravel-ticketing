# Changelog

## 0.1.1

Released 2026-12-10.

- A checkout retried after a crash, however late, asks Stripe for the `expires_at` its first try asked, kept on the order as `checkout_expires_at`, so Stripe accepts its idempotency key; a first try that never reached Stripe is asked again with a new time once its own is too soon.
- `hold.pay(..)` closes the buyer's open checkout session at the gateway before it records the payment, so a box-office sale can't be paid twice, and fails with `Error::Gateway` while the session can't be closed. Stripe's errors other than a `4xx` on expiring a session now count as failures.
- Webhooks are stored once per gateway and event id, so two gateways' events with one id are each handled.
- `STRIPE_PREFIX` names an application on a Stripe account it shares: it starts every idempotency key, and tags the package's sessions, payments and refunds as `metadata[ticketing_prefix]`, so the webhook route ignores other applications' events. `stripe_event_is_for(body, prefix)` makes the same check for applications that receive webhooks themselves. Unset, the keys are as before.
- A hold made with a `TicketType` loaded before its pool, seats or limits per order or per user changed takes nothing, as the stock update checks them against the row.
- Promo code discounts are rounded down, and refund shares split, to amounts Stripe takes in ISK, UGX and its three-decimal currencies.
- The fake gateway's checkout page sends the buyer back to the checkout's own success and cancel URLs, which orders keep.
- Two migrations: `ticketing_orders` gains `checkout_expires_at`, `success_url` and `cancel_url`, and `ticketing_webhook_events` is keyed by `(gateway, id)`.
- With `TICKETING_BATCH_HOLDS`, a batch reads its buyers' counts against their limits per user and their admissions once, shares them out in the order its holds came, and writes them in a statement per table, where each signed-in hold took four or five statements of its own. Every limit still holds for each hold, on every server, with batching on, off or mixed.
- A batch of holds of a bundle reads the bundle's ticket types once, where each hold read them.
- A batch of holds of a bundle whose ticket types share a pool gives its seated part seats when the bundle's other ticket type took what the pool had left in the batch: such a part was held without seats.

## 0.1.0

- First release, for `laravel-rust` 0.3.0: events and the ticket types, pools, price tiers and promo codes the business defines, as models; holds that never oversell, each one conditional `UPDATE`; Stripe Checkout with its signed webhook; tickets with signed QR codes, transfers and check-in at an event's door; refunds of whole orders, single tickets or some money; and a waitlist that offers returned stock to the next in line.
- Reserved seating in venues laid out once, with seat maps, chosen seats held all or none and the best seats side by side; bundles of several ticket types at a price of their own, held all or none; and a waiting room that lets a rush in by batches, in a fair line, with signed admission tokens that holds need.
- Every guarantee is the database's, timed by its clock, so any number of servers can serve a sale, and the sweeper and the outbox's publisher are safe on every server at once. Domain events go through an outbox, written in the transaction that made the change. Tested on SQLite, PostgreSQL 16 and MySQL 8.4.
- Refusals are errors with a check each, such as `error.is_sold_out()`, a plain message for buyers and a JSON body for clients. `FakeGateway`, its checkout page and `testing::travel` test an application without Stripe or waiting.
