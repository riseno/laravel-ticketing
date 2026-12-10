# Changelog

## 0.1.0

- First release, for `laravel-rust` 0.3.0: events and the ticket types, pools, price tiers and promo codes the business defines, as models; holds that never oversell, each one conditional `UPDATE`; Stripe Checkout with its signed webhook; tickets with signed QR codes, transfers and check-in at an event's door; refunds of whole orders, single tickets or some money; and a waitlist that offers returned stock to the next in line.
- Reserved seating in venues laid out once, with seat maps, chosen seats held all or none and the best seats side by side; bundles of several ticket types at a price of their own, held all or none; and a waiting room that lets a rush in by batches, in a fair line, with signed admission tokens that holds need.
- Every guarantee is the database's, timed by its clock, so any number of servers can serve a sale, and the sweeper and the outbox's publisher are safe on every server at once. Domain events go through an outbox, written in the transaction that made the change. Tested on SQLite, PostgreSQL 16 and MySQL 8.4.
- Refusals are errors with a check each, such as `error.is_sold_out()`, a plain message for buyers and a JSON body for clients. `FakeGateway`, its checkout page and `testing::travel` test an application without Stripe or waiting.
