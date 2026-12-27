# Changelog

## 0.5.0

- Supports `laravel-rust` 0.7.0, which it now requires, with `laravel-currency` 0.4. laravel-ticketing 0.4.x stays on `laravel-rust` 0.5 and `laravel-currency` 0.3. No API changes; nothing else was forced. MySQL's upserts now fail on a conflict with a second unique index; the purchase-count tables it upserts into have none.

## 0.4.0

- Supports `laravel-rust` 0.5.0, which it now requires, with `laravel-currency` 0.3. laravel-ticketing 0.3.x stays on `laravel-rust` 0.4 and `laravel-currency` 0.2. No API changes; the 0.5.0 breaks (job dispatch returning an `Option`, `retry_on_lost_connection`'s removal, `App`'s new fields) don't touch it.
- The repository's tests no longer set `RUST_MIN_STACK`: laravel-rust 0.5.0 keeps large futures off the stack in debug builds, which was what `schedule:run` overflowed.
- laravel-rust 0.5.0 runs a write outside a transaction again after a dropped connection. Every stock, promo-code and refund write is inside a transaction. The lease claims that count an attempt (`attempts + 1` on a webhook, a refund retry or an outbox row) run outside one, so a drop after the commit counts one extra attempt, which only lengthens that row's backoff once.

## 0.3.1

Released on 2026-12-21.

- With `TICKETING_BATCH_HOLDS` on, a hold made inside the app's own transaction, such as a `db::transaction(..)`, is made in that transaction, as a hold made with batching off is, so it commits or rolls back with the app's work. laravel-rust 0.4.0's `db::in_transaction()` tells it so. 0.3.0 sent it to the server's batch writer, whose own transaction committed it apart from the app's, so a rollback kept the hold, and on SQLite waited for the app's write lock until the hold failed with "database is locked", after 100 s in the new test. Holds made outside a transaction are batched as before.
- The distributed test of a pooled ticket type deleted while it's held deletes it on two servers at once, and checks that the pool gets each hold's tickets back once.
- The distributed test of a seat refunded on one server and held again on the others has each buyer try until the refund is done, then once more, where it gave up after 50 tries, which a refund slow on a busy runner outlasted: nobody held the seat on SQLite in CI.

## 0.3.0

Released on 2026-12-20.

- Moves to laravel-rust 0.4.0 (pinned `=0.4.0`) and laravel-currency 0.2. Nothing in the public API changes. 0.2 is for laravel-rust 0.3.
- Nothing in 0.4.0 changed what ticketing uses, so no code needed a fix. SQLite's transactions begin immediately in 0.4.0, and the distributed tests pass on it.
- Debug builds of the tests on PostgreSQL and MySQL overflowed their 2 MB test threads in `schedule:run`, which needs about twice the stack on laravel-rust 0.4.0 that it did on 0.3.0, so `.cargo/config.toml` sets `RUST_MIN_STACK` to 4 MB for this repository's tests.
- The test of upgrading from 0.1 is removed: it filled a database with laravel-ticketing 0.1.1 from crates.io, which is built on laravel-rust 0.3, and its models and provider can't run beside 0.4's in one test binary. The migrations it covered are unchanged.

## 0.2.3

Released on 2026-12-14.

- Deleting a ticket type with active holds releases them first, in the transaction that deletes it, each as a buyer's release ends it, under the same locks, so they give back what they took: their pool's stock, their buyers' counts against the event's limit and their waiting-room admissions. A bundle's hold with a part of it is released whole, and its other parts' stock is offered to their waitlists. 0.2.2 deleted the holds with the ticket type, so a pool it shared sold that many fewer tickets for good, and a bundle's other parts stayed held: for good when the part deleted was the one its buyer holds it by, or else as a hold without that part. Each hold released records `HoldReleased`, and a later `hold.checkout()` of a bundle's hold whose first part is left fails with `Error::HoldClosed`, as it does of a hold its buyer released, where 0.2.2 made its order without the part deleted; a box office's `hold.pay(..)` of it still takes its other parts' stock again while there's enough, as it does for any hold released.
- Making a hold takes its event's row in share mode first, as making an order does, so it waits for a ticket type or an event being deleted, and the delete locks the event's row by a write, so on MySQL a hold made as its ticket type is deleted no longer deadlocks with the delete, and on PostgreSQL the delete doesn't wait on a late payment counting its buyer against the event. The load test holds as many a second as 0.2.2's.
- The distributed test of bundles rushed on three servers checks that each hold refused doesn't fit what was left at the end, or its buyer's limit, where it asked for more than 20 held, which a rush whose big bundles take the pool first can fall short of: 19 were held on SQLite in CI.

## 0.2.2

Released 2026-12-12.

- Deleting an event or a ticket type checks for orders and deletes it in one transaction, with the event's row locked, which `hold.pay(..)` and `hold.checkout()` wait for before they read the hold to make its order: the delete is refused with `Error::NotDeletable` for an order that committed first, and an order that comes after finds its hold gone, or its bundle without the part deleted, on every database. 0.2.1 checked with a plain read, so an order made between the check and the delete was deleted with the event on PostgreSQL and SQLite, and on PostgreSQL a bundle's order could be paid for a part deleted meanwhile. As the `deleting` hook deletes the row itself, `Event::destroy(ids)` and `TicketType::destroy(ids)` count 0 for those rows, and the `Deleted` event still fires for each.
- `hold.checkout()` of a hold whose order expired or was cancelled unpaid fails with `Error::HoldClosed` or `Error::HoldExpired`, 409, as a checkout of an ended hold does, where 0.2.1 returned its dead checkout session; a paid order's checkout still returns it.
- The sweeper logs an item it can't handle, a hold, a webhook, a refund or an order's tickets, counts it in the new `Sweep::failed`, and goes on with the rest, which 0.2.1 left for the next minute behind it; `ticketing:sweep` warns when any failed.
- A waitlist offer holds the ticket type as it is when the offer locks it, so a change staff made since the caller read it no longer fails the hold's end or the refund that offered it, and an entry for more than a `max_per_order` lowered since it joined leaves the line, as one past a user's or the event's limit does.
- A hold of the best seats side by side that the best seats read first don't have reads the next best a page at a time, each twice the last, where 0.2.1 read every seat on sale of the type, under its row lock.
- Fewer queries: `Tickets::stats` counts check-ins, waiting entries and active holds in three queries for the event, where it made three a ticket type; a bundle's ticket types are read in one query, a refund of a bundle's tickets counts those returned in one, `current_price` reads a type with tiers in one, and an order's tickets are inserted and their `TicketIssued` events recorded in one statement each.
- `ticketing:bench` and the load test report holds held per second beside those tried, most of which a rush refuses as sold out.

## 0.2.1

Released 2026-12-12.

### Upgrading from 0.2.0

- Run `laravel migrate`: this release adds migrations `0001_01_02_000010` and `0001_01_02_000011`, which add and back-fill `orders.issued_at` and add indexes, and took 8 s on PostgreSQL and 22 s on MySQL at 900,000 orders.
- Handle the new errors, all 409: `Error::PaidElsewhere` (a box office's `hold.pay(..)` of an order paid some other way), `Error::TicketTypeInUse` (changing `pool_id` or `seated` of a ticket type with tickets held or sold) and `Error::NotDeletable` (deleting an event or a ticket type that has orders).

- A box office's `hold.pay(..)` of an order the buyer paid for at its checkout session, before or after the gateway's webhook came, or that another payment paid, fails with the new `Error::PaidElsewhere`, 409, and records nothing, so the till takes no second payment; 0.2.0 took it, and a late webhook's card payment was then dropped. `PaymentGateway::expire_checkout` fails with it for a session that was paid: Stripe's, when Stripe won't expire a session it says is complete, and the fake's, for a session given to `paid(..)` or `pay(..)`. A gateway's own `expire_checkout` that returns `Ok` for a paid session still lets the till take the money. A card payment that comes for an order paid already some other way is logged as an error, to refund one of them by hand.
- A box-office payment refused because its hold's stock was sold since is recorded as the till's, so its refund isn't sent to the gateway the buyer had opened checkout at.
- A ticket type's `pool_id` or `seated` changed while it has tickets held or sold is refused with the new `Error::TicketTypeInUse`, 409, as its holds and orders would give their stock back to a pool or seats they didn't take it from; 0.2.0 moved it, and the old pool's count stayed taken for good.
- Deleting an event, or a ticket type, that has orders, its own or a bundle's, is refused with the new `Error::NotDeletable`, 409, on every database, so the orders, tickets and refunds the books need stay; 0.2.0 deleted them with it on PostgreSQL and SQLite, and failed with a foreign key error on MySQL. One without orders still deletes, with its holds and the rest.
- A migration, `0001_01_02_000010`, adds the orders' `issued_at`, set when an order's tickets are issued, and sets it for the paid orders that have their tickets. The sweeper looks for a paid order whose tickets weren't issued by it, so it no longer counts every paid order's tickets each minute.
- A migration, `0001_01_02_000011`, indexes what the package looks up and deletes by: a buyer's orders, a refund by the gateway's id, an order's refunds, a refund's tickets, a ticket type's check-ins and newest holds, an event's tickets by status, and the foreign keys deleting an event goes through. With `0001_01_02_000010`, it took 8 s on PostgreSQL 16 and 22 s on MySQL 8.4 at 900,000 orders and 1.6 million tickets, so run them outside a sale.

## 0.2.0

Released 2026-12-11.

0.2 keeps money as laravel-currency's `Money`, in ISO 4217's units, and prices each order with its event's taxes and booking fees, so stored amounts, totals and some calls change. Read [Upgrading from 0.1](#upgrading-from-01), below, before you deploy it: every server stops for its migrations, and the queue empties first.

- **Breaking:** money is [laravel-currency](https://crates.io/crates/laravel-currency)'s `Money`, with its `stripe` feature, still `laravel_ticketing::Money` and in the prelude: amounts in ISO 4217's minor units and codes in capitals, where 0.1 kept Stripe's units and lowercase codes. `Money::new`, `Money::usd`, `Money::eur` and `with_amount` are gone, `times` returns a `Result`, and `Currency` and `Rounding` are re-exported beside `Money`.
- Stripe is sent each amount in its own units, by laravel-currency's `to_stripe_amount`, and its webhooks' amounts are read by `Money::from_stripe`. A checkout's line shows the quantity at a unit price only when Stripe takes that unit price.
- Discounts round down by `for_stripe`, and refund shares, a bundle's parts and its tickets' prices are split by `allocate_for_stripe`, which gives an odd cent to the first shares, where 0.1 gave it to the last.
- A refund of an order's last tickets gives back what's left of the order, so one that 0.1 refunded in part still adds up to its total.
- A migration, `0001_01_02_000008`, puts every stored currency code in capitals and rescales the amounts of ISK, UGX, UYI, MGA, CLF, UYW, IQD and LYD, in the money columns, the seats' own prices, the promo codes' amounts off, and the events and webhooks still to be handled. It stops at a currency laravel-currency doesn't know, and says how to define it. An order that 0.1.0 discounted or refunded to a fraction of a króna, a shilling or an Uruguayan peso still adds up: its total goes to the nearest unit and its discount is the rest of its subtotal, so its lines add up to its total, and its refunds are what it refunded, shared out by laravel-currency's allocation, as are the `RefundIssued` events of them still to be published.
- Taxes: `event.tax_rates()` and `ticket_type.tax_rates()` create `TaxRate`s, such as `.name("VAT").percent("20")`, in the prices unless `.inclusive(false)` adds them at checkout. A ticket type with rates of its own is taxed by those instead of its event's; several rates on one ticket type are each a percentage of the same price; a zero-rated or exempt type has a rate of `"0"`.
- Booking fees: `event.fees()` creates `Fee`s of `.amount(money)` a ticket, or with `.per_order(true)` an order, or a `.percent("2.5")` of the tickets after their discount; `.taxed(true)` taxes one as its tickets are, `.absorbed(true)` records it without charging the buyer, and `.refundable(false)` keeps it out of refunds of tickets.
- **Breaking:** orders have `tax` and `fees`, and `total` adds the fees and the taxes added at checkout to the subtotal less the discount. Each order keeps its `OrderLine`s (`order.lines()`): its tickets, seats or bundle with a line for each ticket type in it, and the discount, taxes and fees on them, priced at checkout with the rates and fees in force then; updating or deleting one fails. Each tax is rounded half up, once, on its own line, to an amount Stripe takes, and a taxed fee's once a rate, whatever tickets it's on: a 700 ISK fee with 11% VAT in it carries 69 ISK of VAT on two tickets of one ticket type and on a bundle of two.
- A promo code comes off the tickets before tax: off the price with tax for a rate in the prices, off the price before tax for one added at checkout. **Breaking:** `.amount_off(..)` takes `Money`, in the currency of the event's ticket types, and `code.amount_off.money()` reads it.
- Stripe Checkout gets a line item for each ticket, seat or bundle line after its discount, each fee the buyer pays and each tax rate added at checkout, with the computed tax, which come to the order's total; `CheckoutRequest` has the order's `lines`.
- **Breaking:** a ticket's refund is its share of each of the order's lines, so of the tax and fees with its price, and `Refund` has the `tax` and `fees` in it. `order.refund()` and refunds of tickets leave out fees that aren't refundable, and `.amount(..)` may give back money of an order whose tickets were all refunded. Money given back without tickets carries the tax and fees in proportion to what's left of each, so refunds never give back more of either than the order charged.
- **Breaking:** `OrderPaid` carries `subtotal`, `discount`, `tax` and `fees` beside `total`, and `RefundIssued` the `tax` and `fees` in its `amount`.
- New refusals: `InvalidTaxRate`, `InvalidFee`, `InvalidPromoCode`, for creating or changing a rate, a fee or a promo code, such as a fee or a code in another currency than the event's tickets, and for a ticket type made or changed into another currency than its event's fixed fees or amounts off. Each says what to do instead, such as "so charge it in USD or make it a percentage".
- A migration, `0001_01_02_000009`, adds `ticketing_tax_rates`, `ticketing_fees` and `ticketing_order_lines`, the orders' and refunds' `tax` and `fees`, and promo codes' `amount_off_currency`, names a refund's money `amount` and `currency`, where 0.1 had `amount_amount` and `amount_currency`, and keeps promo codes' `percent_off` as decimal text. Orders made before have a line of what they cost and one of their discount, and no tax or fee. Stopped part way, as by a crash, it runs again to the end: on MySQL, whose schema changes commit as they go, it skips what it did.
- Quotes: `ticket_type.quote(n)`, `ticket_type.quote_seats(ids)` and `bundle.quote(n)`, with `.with_promo(code)`, are awaited for a `Quote` of the lines and totals a checkout would charge now, priced by checkout's own code, holding nothing, taking no use of the code, and checking no stock or limits. `ticket_type.applicable_tax_rates()` lists the rates its tickets are taxed by, its own or else its event's, and `ticket_type.fees()` the fees they pay.
- **Breaking:** every percentage is a `Percent`, whose setters take an integer or decimal text as laravel-currency's money does: `.percent_off(20)` or `.percent_off("12.5")`, `.percent(20)` or `.percent("8.875")`. `PromoCode.percent_off`, `TaxRate.percent`, `Fee.percent` and `OrderLine.percent` are `Percent`s; a promo code's percentage off may have decimals, and one that isn't a number from 0 to 100 is refused with `InvalidPromoCode`, as a rate's or a fee's is.
- **Breaking:** a fee's money is `fee.amount`, a `FeeAmount`, and a promo code's `code.amount_off`, an `AmountOff`, each read with `money()`, set with `.amount(money)` and `.amount_off(money)`, and money or `null` in their JSON. A fee's columns are `amount` and `currency`, as are an order line's and a refund's.
- `FakeSession` keeps the `lines` checkout gave the gateway, and the fake's checkout page shows them, with the tax and fees. `FakeSession` is no longer `PartialEq`.

### Upgrading from 0.1

0.2 keeps money as laravel-currency's `Money`. For most currencies only the code's case changes; for eight, whose Stripe units aren't ISO 4217's, the amounts change too:

| Currency | 0.1 kept, as Stripe counts | 0.2 keeps, as ISO 4217 counts | 5,000 of it, 0.1 then 0.2 |
| --- | --- | --- | --- |
| ISK, UGX, UYI | hundredths | whole units | `500000`, `5000` |
| MGA | whole units | hundredths | `5000`, `500000` |
| CLF, UYW | hundredths | ten-thousandths | `500000`, `50000000` |
| IQD, LYD | hundredths | thousandths | `500000`, `5000000` |
| every other | its minor units | the same | `500000` for USD, `5000` for JPY, `5000000` for KWD |

**Deploy it with every server stopped.** 0.1 and 0.2 can't share a migrated database: 0.1 would compare the payments its webhooks bring, in lowercase, with orders in capitals and leave them unsettled, and send Stripe the eight currencies' amounts in the wrong units. So:

1. Stop the web servers and the scheduler, so no hold, payment or event comes in. Stripe sends again the webhooks it couldn't deliver.
2. Let 0.1's queue workers finish the queue, as with `queue:work --stop-when-empty`, and retry or delete the failed jobs of queued listeners.
3. Define any currency of your own, or one ISO 4217 withdrew, such as BGN, with `Currency::define("BGN", 2)` in your application's `configure()`, before `Application::configure()`.
4. Deploy 0.2, run `migrate`, then start everything.

**In code.** `Money` is `Copy`, its constructors return a `Result`, and it takes codes in any case:

```rust
// 0.1
let ga = concert.ticket_types().create().name("GA").capacity(500).price(Money::usd(4900)).await?;
let krona = Money::new(500_000, "isk");          // 5,000 ISK, in Stripe's hundredths
let three = ga.price.times(3);
let fee = ga.price.with_amount(250);
let usd = order.total.currency == "usd";
gateway.partly_refunded_webhook(&session, order.total.clone());

// 0.2
let ga = concert.ticket_types().create().name("GA").capacity(500).price(Money::of("49.00", "USD")?).await?;
let krona = Money::of(5_000, "ISK")?;            // or Money::from_stripe(500_000, "isk")?
let three = ga.price.times(3)?;
let fee = Money { amount: 250, ..ga.price };     // or Money::of_minor(250, ga.price.currency)?
let usd = order.total.currency.code() == "USD";
gateway.partly_refunded_webhook(&session, order.total);
```

- `Money::usd(n)` and `Money::new(n, c)` are `Money::of_minor(n, c)?`. An integer given to `Money::of` is whole units, so `Money::of(4900, "USD")?` is $4,900.00, not $49.00.
- A promo code's `amount_off`, an `EventSeat`'s `price` and `held_price`, and `.amount(..)` of a refund are in ISO 4217's minor units too.
- A `PaymentGateway` of your own gets ISO amounts in `CheckoutRequest.order` and `refund(&order, &amount, ..)`, and gives them in `PaymentEvent::Paid`'s `amount` and `Refunded`'s `amount_refunded`: convert from your gateway's units, as the Stripe gateway does with `Money::from_stripe`. The order's `total` has its fees and added taxes in it, and `CheckoutRequest.lines` has its lines, to show as the gateway's line items.
- `Display` is still `49.00 USD`, with ISO's decimals: `5 ISK` and `100.00 MGA`, where 0.1 showed `5.00 ISK` and `100 MGA`.
- The prelude brings in `Fee` and `TaxRate` too, so a file that also glob-imports a type of either name from elsewhere names the one it means.
- `FakeSession` keeps the `lines` checkout gave the fake, and is no longer `PartialEq` or `Eq`: a test compares a session's fields, such as `amount`, rather than whole sessions.

**In JSON.** Models, events, the seat map and refusals carry the code in capitals and ISO's amount: `{"amount": 4900, "currency": "usd"}` is `{"amount": 4900, "currency": "USD"}`, and `{"amount": 500000, "currency": "isk"}` is `{"amount": 5000, "currency": "ISK"}`. laravel-currency reads codes in any case. A promo code's `amount_off` is money too, or `null`, and its `percent_off` decimal text, `"20"` where 0.1 wrote `20`. Orders and refunds have `tax` and `fees` beside their other money.

**In stored data.** The migration `0001_01_02_000008` rewrites, in one transaction on SQLite, PostgreSQL and MySQL:

- every `*_currency` column of ticket types, price tiers, bundles, holds, orders, refunds and tickets, in capitals, and the amount beside it, rescaled for the currencies above;
- the seats' own prices and held prices, in their ticket type's currency, and promo codes' `amount_off`, in their event's currency when all its ticket types have one;
- the outbox's events not published yet and the webhooks not handled yet, whose money is rescaled and in capitals. Published events and handled webhooks are history the package doesn't read again, and stay as 0.1 wrote them.

An amount of ISK, UGX or UYI that isn't whole units, which only a price set so or a 0.1.0 discount or refund could make, goes to the nearest unit, but what must add up still does: an order's total goes to the nearest unit and its discount is the rest of its subtotal, and its refunds are what it refunded, shared out by laravel-currency's allocation. A currency laravel-currency doesn't know stops the migration with an error that names the table and the code, and says to define it; nothing is changed until it runs again.

The migration `0001_01_02_000009`:

- adds the tables `ticketing_tax_rates`, `ticketing_fees` and `ticketing_order_lines`, the orders' and refunds' `tax_amount`, `tax_currency`, `fees_amount` and `fees_currency`, and promo codes' `amount_off_currency`, which it fills in where the event's ticket types have one currency;
- renames `ticketing_refunds.amount_amount` and `amount_currency` to `amount` and `currency`, and makes `ticketing_promo_codes.percent_off` decimal text, so queries, reports and exports an application writes against those columns change with them;
- gives every order made before a line of what it cost, its tickets' or its bundle's, and one of its discount, named by its code, and no tax or fee, so its lines add up to its total, and gives the outbox's events still to be published their new fields.

Stopped part way, as by a crash, it runs again to the end: on MySQL, whose schema changes commit as they go, it skips what it did.

**Promo codes.** An amount off is money, in the currency of the event's ticket types, and a percentage off is a `Percent`, which takes an integer, as before, or decimal text:

```rust
// 0.1
concert.promo_codes().create().code("FRIENDS").amount_off(1000).await?;
concert.promo_codes().create().code("EARLY").percent_off(20).await?;
let off = code.amount_off;          // Option<i64>
let percent = code.percent_off;     // Option<i64>

// 0.2
concert.promo_codes().create().code("FRIENDS").amount_off(Money::of("10.00", "USD")?).await?;
concert.promo_codes().create().code("EARLY").percent_off(20).await?; // or .percent_off("12.5")
let off = code.amount_off.money();  // Option<Money>
let percent = code.percent_off;     // a Percent, such as 20 or 12.5, or none
```

- A code that the migration left without a currency, of an event whose ticket types mix currencies, takes its amount off in the order's currency, as before.
- A `Percent` shows as its number, so `format!("{}% off", code.percent_off)` is `20% off`, and `code.percent_off.is_some()` says whether a code has one. It's never a float. A tax rate's and a fee's `.percent(..)` take the same.
- A code is checked, and put in capitals, when it's changed as when it's created. A percentage off that isn't a number from 0 to 100 is refused with `InvalidPromoCode`, where 0.1 took one past 100 as 100, and so is an amount off below nothing, which 0.1 took as nothing, or in another currency than the event's tickets.

**Taxes and fees.** An order made after the upgrade is priced with the event's tax rates and fees, and one made before keeps what it cost:

- `order.total` is `subtotal` less `discount`, plus `fees` and the taxes added at checkout. An event without rates or fees sells at the same totals as before.
- An event with a fixed fee or a promo code with an amount off sells in one currency: creating or changing a fee, a code or a ticket type that would mix them is refused with `InvalidFee` or `InvalidPromoCode`, which say what to do instead, such as "so charge it in USD or make it a percentage". Events whose ticket types mix currencies still work without either, with percentage fees and codes. These checks are the models' hooks, which writes through the query builder, `insert` or `upsert` skip.
- An order's lines can't be updated or deleted through `OrderLine`, as its refunds are shared out from them.

**Refunds.**

- A ticket's refund is its share of each of the order's lines: its price and its share of the discount, tax and fees, each split by `allocate_for_stripe`, which gives an odd cent to the first tickets, where 0.1 gave it to the last. The order's last tickets get what's left of it, so an order 0.1 refunded in part still refunds to its total.
- A fee created `.refundable(false)` stays out of refunds of tickets and of `order.refund()`. `order.refund().amount(..)` can still give it back, even of an order whose tickets were all refunded, where 0.1 refused money for a refunding or refunded order with `OrderNotPaid`.
- Money given back without tickets, by `.amount(..)`, Stripe's dashboard or a late payment's refund, carries the tax and fees in proportion to what's left of each, in `refund.tax` and `refund.fees`.

**Stripe.**

- Checkout sends a line item for each line of the order, where 0.1 sent one line of the total: a line without a discount is its quantity at its unit price, one with a discount one item of what it comes to, as `2 × Lawn`, and a session for seats has a line a seat; then each fee the buyer pays and each tax rate added at checkout. They come to the order's total, so a payment still settles only at that amount.
- An amount Stripe can't take as it is, such as a price of 5.125 KWD, whose last digit Stripe wants to be 0, is refused before Stripe is called, with laravel-currency's `Error::Stripe`, where 0.1 sent it and Stripe refused it: such a checkout fails, and such a refund stays pending with the error as its `last_error`. Round prices like it with laravel-currency's `for_stripe`.
- A checkout session that 0.1 opened but didn't save, as when a server died mid-checkout, less than a day before the upgrade, fails with `Error::Gateway` when its checkout is retried on 0.2, which sends Stripe another form under the same idempotency key. The session's webhook still pays the order, by its metadata, at the same total.

**In events.** Their money is laravel-currency's, so a listener reads `paid.total.amount` in ISO's units. `OrderPaid` carries `subtotal`, `discount`, `tax` and `fees`, and its `total` has the fees and the taxes added at checkout in it; `RefundIssued` carries `tax` and `fees`. The outbox's waiting events are migrated with the rest, with no tax or fee. A queued listener's job that 0.1 pushed carries 0.1's event, which 0.2 can't decode at all, in any currency: an `OrderPaid` has no `subtotal`, `discount`, `tax` or `fees`, and a `RefundIssued` no `tax` or `fees`, so each such job fails with "missing field `subtotal`" and lands in `failed_jobs`, where a retry on 0.2 fails again. That's why the queue empties first: the application's queue isn't the package's to rewrite. A job that failed so is a listener that didn't run, for the order its payload names.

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
