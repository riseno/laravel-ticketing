//! Upgrading from 0.1: a database that laravel-ticketing 0.1.1, from crates.io, filled through its
//! own API, then migrated and used by this version.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use common::{User, after, application, user};
use laravel::db::{self, col, values};
use laravel::event;
use laravel::testing::prelude::*;
use laravel_ticketing::prelude::*;
use laravel_ticketing::{
    Currency, HoldRecord, LineKind, OrderPaid, OrderStatus, Outbox, RefundIssued, testing,
};
use laravel_ticketing_0_1 as old;

impl old::HasTickets for User {}

/// What 0.1.1 made, by id.
#[derive(Default)]
struct Made {
    ga: i64,
    late: i64,
    reserved: i64,
    weekend: i64,
    partly_refunded: i64,
    bundled: i64,
    seats_held: i64,
    unpaid: i64,
    unpaid_session: String,
    ariary: i64,
    dinars: i64,
    dollars: i64,
}

/// An instance of 0.1.1 on `url`, its own migrations run, with its fake gateway.
async fn version_0_1(url: &str) -> (Application, old::FakeGateway) {
    let gateway = old::FakeGateway::new();
    let given = gateway.clone();
    let app = application(url)
        .with_providers(move |providers| {
            providers.add(old::TicketingServiceProvider::new().gateway(given));
        })
        .create();
    app.command("migrate:fresh --force")
        .await
        .assert_successful();
    (app, gateway)
}

/// A paid order of `hold`, through 0.1.1's checkout and its fake gateway's webhook.
async fn bought(gateway: &old::FakeGateway, hold: &old::Hold, promo: Option<&str>) -> old::Order {
    let checkout = match promo {
        Some(code) => hold.checkout().with_promo(code).await,
        None => hold.checkout().await,
    }
    .unwrap();
    gateway.pay(&checkout.session_id).await.unwrap();
    old::Order::find_or_fail(checkout.order.id).await.unwrap()
}

/// Fill the database as 0.1.1 does: in krónur, which it kept in Stripe's hundredths, in ariary,
/// whole at Stripe, in dinars, in Stripe's hundredths, and in dollars and Kuwaiti dinars, in the
/// same units as ISO 4217, each with its code in lowercase.
async fn fill(gateway: &old::FakeGateway) -> Made {
    let money = old::Money::new;
    let (taylor, jess, abigail, nuno) = (
        user("Taylor").await,
        user("Jess").await,
        user("Abigail").await,
        user("Nuno").await,
    );
    let hall = old::Venue::create().name("Harpa").await.unwrap();
    let stalls = hall.sections().create().name("Stalls").await.unwrap();
    stalls.add_row("A", 1..=4).await.unwrap();
    stalls.add_row("B", 1..=4).await.unwrap();
    let airwaves = old::Event::create()
        .name("Iceland Airwaves")
        .venue(&hall)
        .await
        .unwrap();
    let types = airwaves.ticket_types();
    let ga = (types.create().name("General admission").capacity(100))
        .price(money(500_000, "isk"))
        .await
        .unwrap();
    let parking = (types.create().name("Parking").capacity(50))
        .price(money(100_000, "isk"))
        .await
        .unwrap();
    let late = (types.create().name("Late").capacity(50))
        .price(money(550_000, "isk"))
        .await
        .unwrap();
    late.price_tiers()
        .create()
        .name("Door")
        .price(money(600_000, "isk"))
        .await
        .unwrap();
    let reserved = (types.create().name("Reserved").capacity(0))
        .price(money(500_000, "isk"))
        .await
        .unwrap();
    (reserved.add_seats(&stalls).rows(["A"]))
        .price(money(700_000, "isk"))
        .await
        .unwrap();
    reserved.add_seats(&stalls).await.unwrap();
    let reserved = old::TicketType::find_or_fail(reserved.id).await.unwrap();
    let weekend = (airwaves.bundles().create().name("Weekend"))
        .price(money(900_000, "isk"))
        .await
        .unwrap();
    weekend.add(&ga).await.unwrap();
    weekend.add(&parking).await.unwrap();
    (airwaves.promo_codes().create().code("FRIENDS"))
        .amount_off(50_000)
        .await
        .unwrap();

    // Three tickets, 500 ISK off, one refunded by 0.1.1 at its share...
    let hold = ga.hold(3).for_user(&taylor).await.unwrap();
    let partly_refunded = bought(gateway, &hold, Some("FRIENDS")).await;
    let tickets = partly_refunded.tickets().get().await.unwrap();
    tickets[0].refund().await.unwrap();
    let bundled = bought(
        gateway,
        &weekend.hold(1).for_user(&abigail).await.unwrap(),
        None,
    )
    .await;
    let seats: Vec<i64> = (reserved.seats())
        .filter(old::EventSeat::price.is_not_null())
        .pluck(old::EventSeat::id)
        .await
        .unwrap();
    let seats_held = (reserved.hold_seats(seats[..2].to_vec()))
        .for_user(&jess)
        .expires_in(1.hours())
        .await
        .unwrap();
    // ...and an order whose refund in the gateway's dashboard came before its payment, so the
    // webhook waits to be handled again...
    let unpaid = ga
        .hold(2)
        .for_user(&nuno)
        .expires_in(1.hours())
        .await
        .unwrap();
    let checkout = unpaid.checkout().await.unwrap();
    let refunded = gateway.partly_refunded_webhook(&checkout.session_id, money(150_000, "isk"));
    assert!(matches!(
        old::Webhooks::receive(refunded).await.unwrap(),
        old::Received::Deferred(_)
    ));

    let mut sold = Vec::new();
    for (event, price) in [
        ("Antananarivo", money(10_000, "mga")),
        ("Baghdad", money(2_500_000, "iqd")),
        ("Rust Fest", money(4_900, "usd")),
        ("Kuwait", money(5_120, "kwd")),
    ] {
        let event = old::Event::create().name(event).await.unwrap();
        let ticket_type = (event.ticket_types().create().name("General admission"))
            .capacity(10)
            .price(price)
            .await
            .unwrap();
        (event.promo_codes().create().code("FRIENDS"))
            .amount_off(1_000)
            .await
            .unwrap();
        sold.push(
            bought(gateway, &ticket_type.hold(1).await.unwrap(), None)
                .await
                .id,
        );
    }
    Made {
        ga: ga.id,
        late: late.id,
        reserved: reserved.id,
        weekend: weekend.id,
        partly_refunded: partly_refunded.id,
        bundled: bundled.id,
        seats_held: seats_held.id,
        unpaid: checkout.order.id,
        unpaid_session: checkout.session_id,
        ariary: sold[0],
        dinars: sold[1],
        dollars: sold[2],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn money_0_1_kept_in_stripes_units_is_in_iso_units_after_the_upgrade() {
    let mut made = Made::default();
    let cluster = after(async |url| {
        let (app, gateway) = version_0_1(url).await;
        made = app.scope(async || fill(&gateway).await).await;
    })
    .await;
    cluster
        .app()
        .command("migrate --force")
        .await
        .assert_successful();

    cluster
        .on(0, async || {
            let isk = |amount: i64| Money::of(amount, "ISK").unwrap();
            // Every code is in capitals...
            for (table, column) in [
                ("ticketing_ticket_types", "price_currency"),
                ("ticketing_price_tiers", "price_currency"),
                ("ticketing_bundles", "price_currency"),
                ("ticketing_holds", "unit_price_currency"),
                ("ticketing_holds", "subtotal_currency"),
                ("ticketing_orders", "subtotal_currency"),
                ("ticketing_orders", "discount_currency"),
                ("ticketing_orders", "total_currency"),
                ("ticketing_orders", "refunded_currency"),
                ("ticketing_refunds", "currency"),
                ("ticketing_tickets", "price_currency"),
            ] {
                let codes: Vec<String> = db::table(table).pluck(column).await.unwrap();
                assert!(!codes.is_empty(), "{table}");
                assert!(
                    codes.iter().all(|code| *code == code.to_uppercase()),
                    "{table}.{column}: {codes:?}"
                );
            }

            // ...prices and promo codes' amounts off are whole krónur...
            let ga = TicketType::find_or_fail(made.ga).await.unwrap();
            assert_eq!(ga.price, isk(5_000));
            let late = TicketType::find_or_fail(made.late).await.unwrap();
            assert_eq!(late.current_price().await.unwrap(), Some(isk(6_000)));
            let tier = late.price_tiers().first().await.unwrap().unwrap();
            assert_eq!(tier.price, isk(6_000));
            let weekend = Bundle::find_or_fail(made.weekend).await.unwrap();
            assert_eq!(weekend.price, isk(9_000));
            let off = |event: i64| async move {
                PromoCode::query()
                    .filter(PromoCode::event_id.eq(event))
                    .first()
                    .await
                    .unwrap()
                    .unwrap()
                    .amount_off
                    .money()
            };
            assert_eq!(off(ga.event_id).await, Some(isk(500)));
            let reserved = TicketType::find_or_fail(made.reserved).await.unwrap();
            let mut seats: Vec<(Option<i64>, Option<i64>)> = (reserved.seats().get())
                .await
                .unwrap()
                .into_iter()
                .map(|seat| (seat.price, seat.held_price))
                .collect();
            seats.sort_unstable();
            assert_eq!(
                seats,
                [
                    (None, None),
                    (None, None),
                    (None, None),
                    (None, None),
                    (Some(7_000), None),
                    (Some(7_000), None),
                    (Some(7_000), Some(7_000)),
                    (Some(7_000), Some(7_000)),
                ]
            );
            let held = HoldRecord::find_or_fail(made.seats_held).await.unwrap();
            assert_eq!((held.unit_price, held.subtotal), (isk(5_000), isk(14_000)));

            // ...and so are orders, refunds and tickets, ariary in hundredths, dinars in fils...
            let order = Order::find_or_fail(made.partly_refunded).await.unwrap();
            assert_eq!(
                (order.subtotal, order.discount, order.total, order.refunded),
                (isk(15_000), isk(500), isk(14_500), isk(4_833))
            );
            let refund = order.refunds().first().await.unwrap().unwrap();
            assert_eq!(refund.amount, isk(4_833));
            assert_eq!((refund.tax, refund.fees), (isk(0), isk(0)));

            // An order 0.2 didn't price has a line of what it cost, one of its discount under
            // it, and no tax or fee...
            assert_eq!((order.tax, order.fees), (isk(0), isk(0)));
            let lines: Vec<(LineKind, String, Option<i64>, i64, Money, Money)> =
                (order.lines().get().await.unwrap().into_iter())
                    .map(|line| {
                        (
                            line.kind,
                            line.description,
                            line.parent,
                            line.quantity,
                            line.unit_price,
                            line.amount,
                        )
                    })
                    .collect();
            assert_eq!(
                lines,
                [
                    (
                        LineKind::Ticket,
                        "General admission".into(),
                        None,
                        3,
                        isk(5_000),
                        isk(15_000)
                    ),
                    (
                        LineKind::Discount,
                        "FRIENDS".into(),
                        Some(1),
                        1,
                        isk(-500),
                        isk(-500)
                    ),
                ]
            );
            let bundle = Order::find_or_fail(made.bundled).await.unwrap();
            let lines = bundle.lines().get().await.unwrap();
            assert!(
                lines.len() == 1
                    && (lines[0].kind, lines[0].quantity, lines[0].amount)
                        == (LineKind::Bundle, 1, isk(9_000)),
                "{lines:?}"
            );
            let tickets = order
                .tickets()
                .order_by(Ticket::number)
                .get()
                .await
                .unwrap();
            assert!(tickets.iter().all(|ticket| ticket.price == isk(5_000)));
            let bundled = Order::find_or_fail(made.bundled).await.unwrap();
            let prices: Vec<Money> = (bundled.tickets().order_by(Ticket::number))
                .get()
                .await
                .unwrap()
                .into_iter()
                .map(|ticket| ticket.price)
                .collect();
            assert_eq!(prices, [isk(7_500), isk(1_500)]);
            for (order, total, amount_off) in [
                (made.ariary, Money::of("10000.00", "MGA").unwrap(), 100_000),
                (made.dinars, Money::of("25000.000", "IQD").unwrap(), 10_000),
                (made.dollars, Money::of("49.00", "USD").unwrap(), 1_000),
            ] {
                let order = Order::find_or_fail(order).await.unwrap();
                assert_eq!(order.total, total);
                let amount_off = Money::of_minor(amount_off, total.currency).unwrap();
                assert_eq!(off(order.event_id).await, Some(amount_off), "{total}");
            }

            // The events 0.1.1 wrote and didn't publish yet carry the same money...
            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<OrderPaid>(|paid| {
                paid.order_id == made.partly_refunded
                    && (
                        paid.subtotal,
                        paid.discount,
                        paid.tax,
                        paid.fees,
                        paid.total,
                    ) == (isk(15_000), isk(500), isk(0), isk(0), isk(14_500))
            });
            events.assert_dispatched_where::<OrderPaid>(|paid| {
                paid.order_id == made.ariary && paid.total == Money::of(10_000, "MGA").unwrap()
            });
            events.assert_dispatched_where::<RefundIssued>(|issued| {
                issued.order_id == made.partly_refunded
                    && (issued.amount, issued.tax, issued.fees) == (isk(4_833), isk(0), isk(0))
            });

            // ...and the order 0.1.1 refunded a ticket of is refunded to its last króna, though
            // 0.2 shares the odd one out otherwise...
            let rest = order.refund().tickets(&tickets[1..]).await.unwrap();
            assert_eq!(rest.amount, isk(9_667));
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refunded),
                (OrderStatus::Refunded, isk(14_500))
            );

            // ...the seats 0.1.1 held check out at their price...
            let hold = Hold::find_active(made.seats_held).await.unwrap().unwrap();
            let checkout = hold.checkout().await.unwrap();
            assert_eq!(checkout.order.total, isk(14_000));
            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let paid = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(paid.status, OrderStatus::Paid);

            // ...and the dashboard's refund of 1,500 ISK that waited for its payment is that much.
            cluster.gateway.pay(&made.unpaid_session).await.unwrap();
            testing::travel(1.minutes()).await.unwrap();
            assert_eq!(Tickets::sweep().await.unwrap().webhooks, 1);
            let unpaid = Order::find_or_fail(made.unpaid).await.unwrap();
            assert_eq!(
                (unpaid.status, unpaid.total, unpaid.refunded),
                (OrderStatus::Paid, isk(10_000), isk(1_500))
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_0_1_0_discounted_to_half_a_krona_adds_up_to_its_total_after_the_upgrade() {
    let mut made = (0, 0);
    let cluster = after(async |url| {
        let (app, gateway) = version_0_1(url).await;
        made = app
            .scope(async || {
                let lake = old::Event::create().name("Lake Mývatn").await.unwrap();
                let adult = (lake.ticket_types().create().name("Adult").capacity(10))
                    .price(old::Money::new(499_000, "isk"))
                    .await
                    .unwrap();
                (lake.promo_codes().create().code("LAKE15"))
                    .percent_off(15)
                    .await
                    .unwrap();
                let whole = bought(&gateway, &adult.hold(3).await.unwrap(), Some("LAKE15")).await;
                let parted = bought(&gateway, &adult.hold(3).await.unwrap(), Some("LAKE15")).await;
                let tickets = parted.tickets().get().await.unwrap();
                tickets[0].refund().await.unwrap();
                tickets[1].refund().await.unwrap();
                // As 0.1.0 priced and refunded them, which kept 15% of 14,970 ISK and each
                // ticket's share of the rest in Stripe's hundredths, to the half króna...
                (db::table("ticketing_orders").filter(col("id").is_in([whole.id, parted.id])))
                    .update(values! { discount_amount: 224_550, total_amount: 1_272_450 })
                    .await
                    .unwrap();
                (db::table("ticketing_orders").filter(col("id").eq(parted.id)))
                    .update(values! { refunded_amount: 848_300 })
                    .await
                    .unwrap();
                (db::table("ticketing_refunds").filter(col("order_id").eq(parted.id)))
                    .update(values! { amount_amount: 424_150 })
                    .await
                    .unwrap();
                let events: Vec<(i64, String)> = db::table("ticketing_outbox")
                    .select(["id", "payload"])
                    .filter(col("name").eq("RefundIssued"))
                    .get()
                    .await
                    .unwrap();
                for (id, payload) in events {
                    let mut event: serde_json::Value = serde_json::from_str(&payload).unwrap();
                    event["amount"]["amount"] = 424_150.into();
                    (db::table("ticketing_outbox").filter(col("id").eq(id)))
                        .update(values! { payload: event.to_string() })
                        .await
                        .unwrap();
                }
                (whole.id, parted.id)
            })
            .await;
    })
    .await;
    cluster
        .app()
        .command("migrate --force")
        .await
        .assert_successful();

    cluster
        .on(0, async || {
            let isk = |amount: i64| Money::of(amount, "ISK").unwrap();
            for id in [made.0, made.1] {
                // The total to the nearest króna, and the discount what's between it and the
                // subtotal, so the lines add up to it...
                let order = Order::find_or_fail(id).await.unwrap();
                assert_eq!(
                    (order.subtotal, order.discount, order.total),
                    (isk(14_970), isk(2_245), isk(12_725))
                );
                let lines = order.lines().get().await.unwrap();
                let counted: i64 = (lines.iter())
                    .filter(|line| line.counts())
                    .map(|line| line.amount.amount)
                    .sum();
                assert_eq!(counted, order.total.amount, "{lines:?}");
            }
            // ...and the refunds 0.1.0 made add up to what it says it refunded.
            let parted = Order::find_or_fail(made.1).await.unwrap();
            let refunds = parted.refunds().get().await.unwrap();
            let refunds: Vec<i64> = refunds.iter().map(|refund| refund.amount.amount).collect();
            assert_eq!(refunds.iter().sum::<i64>(), 8_483, "{refunds:?}");
            assert_eq!(parted.refunded, isk(8_483));
            let events = event::fake();
            Outbox::publish().await.unwrap();
            let mut issued: Vec<i64> = (events.dispatched::<RefundIssued>().iter())
                .map(|issued| issued.amount.amount)
                .collect();
            issued.sort_unstable();
            let mut kept = refunds.clone();
            kept.sort_unstable();
            assert_eq!(issued, kept, "each event says what its refund gave back");

            // Refunded on 0.2, each gives back its total, to the króna...
            let whole = Order::find_or_fail(made.0).await.unwrap();
            let mut back = Vec::new();
            for ticket in whole
                .tickets()
                .order_by(Ticket::number)
                .get()
                .await
                .unwrap()
            {
                back.push(ticket.refund().await.unwrap().amount.amount);
            }
            assert_eq!(back, [4_241, 4_242, 4_242]);
            let rest = parted.refund().await.unwrap();
            assert_eq!(rest.amount, isk(4_242));
            for id in [made.0, made.1] {
                let order = Order::find_or_fail(id).await.unwrap();
                let given: i64 = (order.refunds().get().await.unwrap().iter())
                    .map(|refund| refund.amount.amount)
                    .sum();
                assert_eq!((order.refunded, given), (order.total, order.total.amount));
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_currency_laravel_currency_doesnt_know_stops_the_upgrade_until_it_is_defined() {
    let mut event = 0;
    let cluster = after(async |url| {
        let (app, _) = version_0_1(url).await;
        event = app
            .scope(async || {
                // Bulgaria's leva, which ISO 4217 withdrew when it took the euro...
                let sofia = old::Event::create().name("Sofia").await.unwrap();
                (sofia
                    .ticket_types()
                    .create()
                    .name("General admission")
                    .capacity(10))
                .price(old::Money::new(4_900, "bgn"))
                .await
                .unwrap();
                sofia.id
            })
            .await;
    })
    .await;
    let migrated = cluster.app().command("migrate --force").await;
    migrated.assert_failed();
    let said = format!("{}{}", migrated.output(), migrated.error_output());
    assert!(
        said.contains("ticketing_ticket_types.price_currency has money in `bgn`")
            && said.contains("Currency::define(\"BGN\", 2)"),
        "{said}"
    );

    Currency::define("BGN", 2).unwrap();
    cluster
        .app()
        .command("migrate --force")
        .await
        .assert_successful();
    cluster
        .on(0, async || {
            let ticket_type = TicketType::query()
                .filter(TicketType::event_id.eq(event))
                .first()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ticket_type.price, Money::of("49.00", "BGN").unwrap());
            let codes: Vec<String> = db::table("ticketing_ticket_types")
                .filter(col("event_id").eq(event))
                .pluck("price_currency")
                .await
                .unwrap();
            assert_eq!(codes, ["BGN"]);
        })
        .await;
}

/// A ticket type's price as stored.
async fn price(ticket_type: i64) -> (i64, String) {
    let price: Option<(i64, String)> = db::table("ticketing_ticket_types")
        .select(["price_amount", "price_currency"])
        .filter(col("id").eq(ticket_type))
        .first()
        .await
        .unwrap();
    price.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_stopped_part_way_runs_again_and_changes_everything_once() {
    let mut made = (0, 0);
    let cluster = after(async |url| {
        let (app, gateway) = version_0_1(url).await;
        made = app
            .scope(async || {
                let airwaves = old::Event::create().name("Iceland Airwaves").await.unwrap();
                let ga = (airwaves.ticket_types().create())
                    .name("General admission")
                    .capacity(10)
                    .price(old::Money::new(500_000, "isk"))
                    .await
                    .unwrap();
                let order = bought(&gateway, &ga.hold(2).await.unwrap(), None).await;
                (ga.id, order.id)
            })
            .await;
    })
    .await;
    // The migration stops at a statement, as when its server dies there: 1 stops 0.2's first
    // at its events, after the money in every table; 2 stops the second at its events, after
    // the orders' lines...
    let stop = Arc::new(AtomicU8::new(1));
    let lines = Arc::new(AtomicBool::new(false));
    let (stops, lined) = (Arc::clone(&stop), Arc::clone(&lines));
    cluster
        .on(0, async || {
            db::manager().before_executing(move |query| {
                let sql = query.sql.trim_start().to_lowercase();
                if sql.starts_with("insert") && sql.contains("ticketing_order_lines") {
                    lined.store(true, Ordering::SeqCst);
                }
                let events = sql.starts_with("update") && sql.contains("ticketing_outbox");
                match stops.load(Ordering::SeqCst) {
                    1 if events => Err(laravel::Error::msg("the server died")),
                    2 if events && lined.load(Ordering::SeqCst) => {
                        Err(laravel::Error::msg("the server died"))
                    }
                    _ => Ok(()),
                }
            });
        })
        .await;
    cluster
        .app()
        .command("migrate --force")
        .await
        .assert_failed();
    let kept = cluster.on(0, async || price(made.0).await).await;
    assert_eq!(kept, (500_000, "isk".to_owned()), "nothing changed");
    stop.store(2, Ordering::SeqCst);
    cluster
        .app()
        .command("migrate --force")
        .await
        .assert_failed();
    assert!(lines.load(Ordering::SeqCst));
    stop.store(0, Ordering::SeqCst);
    cluster
        .app()
        .command("migrate --force")
        .await
        .assert_successful();

    cluster
        .on(0, async || {
            let isk = |amount: i64| Money::of(amount, "ISK").unwrap();
            assert_eq!(price(made.0).await, (5_000, "ISK".to_owned()));
            let order = Order::find_or_fail(made.1).await.unwrap();
            assert_eq!(
                (order.subtotal, order.tax, order.fees, order.total),
                (isk(10_000), isk(0), isk(0), isk(10_000))
            );
            let lines = order.lines().get().await.unwrap();
            assert!(
                lines.len() == 1
                    && (lines[0].kind, lines[0].amount) == (LineKind::Ticket, isk(10_000)),
                "{lines:?}"
            );
            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<OrderPaid>(|paid| {
                paid.order_id == made.1
                    && (paid.subtotal, paid.tax, paid.total) == (isk(10_000), isk(0), isk(10_000))
            });
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_in_0_1s_shape_after_the_upgrade_is_kept_back_not_published() {
    let cluster = common::cluster(1).await;
    cluster
        .on(0, async || {
            // As a 0.1 server left running after the migration would write it, in Stripe's units...
            db::table("ticketing_outbox")
                .insert(values! {
                    event_id: "01JOLD",
                    name: "OrderPaid",
                    payload: r#"{"id":"01JOLD","order_id":1,"user_id":null,"total":{"amount":500000,"currency":"isk"},"late":false}"#,
                    created_at: laravel::now().timestamp(),
                })
                .await
                .unwrap();
            let events = event::fake();
            assert_eq!(Outbox::publish().await.unwrap(), 0);
            events.assert_not_dispatched::<OrderPaid>();
            let error: Option<String> = db::table("ticketing_outbox")
                .filter(col("event_id").eq("01JOLD"))
                .value("last_error")
                .await
                .unwrap();
            assert!(error.is_some_and(|error| error.contains("subtotal")));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_0_1_issued_is_issued_after_the_upgrade_and_one_it_didnt_issue_is_swept() {
    let mut made = (0, 0);
    let cluster = after(async |url| {
        let (app, gateway) = version_0_1(url).await;
        made = app
            .scope(async || {
                let concert = old::Event::create().name("Rust Fest").await.unwrap();
                let ga = (concert.ticket_types().create().name("GA").capacity(10))
                    .price(old::Money::new(4_900, "usd"))
                    .await
                    .unwrap();
                let issued = bought(&gateway, &ga.hold(2).await.unwrap(), None).await;
                // As though 0.1 stopped between taking the payment and issuing the tickets...
                let unissued = bought(&gateway, &ga.hold(1).await.unwrap(), None).await;
                db::table("ticketing_tickets")
                    .filter(col("order_id").eq(unissued.id))
                    .delete()
                    .await
                    .unwrap();
                (issued.id, unissued.id)
            })
            .await;
    })
    .await;
    cluster
        .app()
        .command("migrate --force")
        .await
        .assert_successful();
    cluster
        .on(0, async || {
            let unissued: Vec<i64> = db::table("ticketing_orders")
                .filter(col("issued_at").is_null())
                .pluck("id")
                .await
                .unwrap();
            assert_eq!(unissued, [made.1]);
            assert_eq!(Tickets::sweep().await.unwrap().reissued, 1);
            let order = Order::find_or_fail(made.1).await.unwrap();
            assert_eq!(order.tickets().count().await.unwrap(), 1);
        })
        .await;
}
