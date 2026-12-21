//! Each feature's happy path, and every refusal, on one instance.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use common::{
    Cluster, FakeStripe, WEBHOOK_SECRET, buy, cluster, cluster_with, concert, configure,
    forget_session, fresh, labels, outbox, refused, run_out, seat, usd, user, with_stripe,
    with_stripe_envs,
};
use hmac::{Hmac, KeyInit, Mac};
use laravel::db::{self, col, values};
use laravel::event;
use laravel::http::client;
use laravel::model::update;
use laravel::prelude::{Json, Params};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_ticketing::prelude::*;
use laravel_ticketing::{
    Currency, EventSeat, FakeGateway, HoldRecord, HoldStatus, Inbox, LineKind, OrderLine,
    OrderPaid, OrderRefunded, OrderStatus, Outbox, Payment, PaymentEvent, PaymentGateway, Quote,
    Received, RefundFailed, RefundIssued, RefundStatus, SeatStatus, Stats, Stripe, TicketCheckedIn,
    TicketIssued, TicketStatus, TicketsHeld, WaitingRoom, WaitingRoomAdmitted, WaitlistOffered,
    WaitlistStatus, Webhook, Webhooks, consistent, sign_stripe_webhook, testing,
};
use serde_json::json;
use sha2::Sha256;

fn hours(n: i64) -> Timestamp {
    laravel::now().plus(n.hours()).timestamp()
}

async fn one() -> Cluster {
    cluster(1).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_checked_out_and_paid_issues_tickets_and_publishes_its_events() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let taylor = user("Taylor").await;
            let (_concert, ga) = concert(500).await;

            let hold = ga.hold(2).for_user(&taylor).await.unwrap();
            assert_eq!((hold.quantity, hold.status), (2, HoldStatus::Active));
            assert_eq!(hold.unit_price, usd(4900));
            assert_eq!((fresh(&ga).await.held, fresh(&ga).await.sold), (2, 0));
            assert_eq!(taylor.holds().await.unwrap().len(), 1);

            let checkout = hold.checkout().await.unwrap();
            assert!(
                checkout
                    .url
                    .starts_with("http://tickets.test/ticketing/fake-checkout/cs_fake_")
            );
            assert_eq!(checkout.order.total, usd(9800));
            assert_eq!(cluster.gateway.sessions().len(), 1);

            assert_eq!(
                cluster.gateway.pay(&checkout.session_id).await.unwrap(),
                Received::Handled
            );
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert!(order.paid_at.is_some());
            let tickets = taylor.tickets().get().await.unwrap();
            assert_eq!(tickets.len(), 2);
            assert!(
                tickets
                    .iter()
                    .all(|ticket| ticket.status == TicketStatus::Valid)
            );
            assert_eq!((fresh(&ga).await.held, fresh(&ga).await.sold), (0, 2));
            assert!(taylor.holds().await.unwrap().is_empty());
            assert_eq!(taylor.orders().get().await.unwrap()[0].id, order.id);

            let events = event::fake();
            assert_eq!(Outbox::publish().await.unwrap(), 4);
            events.assert_dispatched_times::<TicketsHeld>(1);
            events.assert_dispatched_where::<OrderPaid>(|paid| {
                paid.order_id == order.id && !paid.late
            });
            events.assert_dispatched_times::<TicketIssued>(2);
            assert_eq!(Outbox::pending().await.unwrap(), 0);
            assert_eq!(Outbox::publish().await.unwrap(), 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_gateways_checkout_page_pays_or_cancels_its_session_outside_production() {
    let cluster = one().await;
    let ((paid, paid_order), (cancelled, cancelled_hold)) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let mut pages = Vec::new();
            for _ in 0..2 {
                let hold = ga.hold(2).await.unwrap();
                let checkout = hold.checkout().await.unwrap();
                let page = checkout.url.replace("http://tickets.test", "");
                pages.push((page, checkout.order.id, hold.id));
            }
            let (first, second) = (pages.remove(0), pages.remove(0));
            ((first.0, first.1), (second.0, second.2))
        })
        .await;
    let app = cluster.app();
    app.get(&paid)
        .await
        .assert_ok()
        .assert_see("2 tickets for Rust Fest")
        .assert_see("Pay 98.00 USD");
    app.post(format!("{paid}/pay"))
        .await
        .assert_redirect_to("/tickets");
    app.get(&paid)
        .await
        .assert_ok()
        .assert_see("This order is paid.")
        .assert_dont_see("Pay 98.00 USD");
    app.post(format!("{cancelled}/cancel"))
        .await
        .assert_redirect_to("/");
    app.get("/ticketing/fake-checkout/cs_fake_none")
        .await
        .assert_not_found();
    cluster
        .on(0, async || {
            let order = Order::find_or_fail(paid_order).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(order.tickets().count().await.unwrap(), 2);
            let hold = HoldRecord::find_or_fail(cancelled_hold).await.unwrap();
            assert_eq!(hold.status, HoldStatus::Released);
        })
        .await;

    // With Stripe, in production or not, there's no such page, even for a session of the fake's...
    for env in ["production", "local"] {
        let stripe = with_stripe(&cluster, env);
        stripe.get(&paid).await.assert_not_found();
        stripe
            .post(format!("{cancelled}/pay"))
            .await
            .assert_not_found();
    }
}

/// `GET /hold/{ticket_type}`: hold three.
async fn hold_three(Params(id): Params<i64>) -> laravel::Result<Json<Hold>> {
    let ticket_type = TicketType::find_or_fail(id).await?;
    Ok(Json(ticket_type.hold(3).await?))
}

/// `GET /events/{event}/scans/{payload}`: check the ticket in at the north gate.
async fn scan(Params((event, payload)): Params<(i64, String)>) -> laravel::Result<Json<Ticket>> {
    let event = Event::find_or_fail(event).await?;
    Ok(Json(event.check_in(&payload).at_gate("North").await?))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_tells_a_json_client_what_it_is_and_why_in_plain_words() {
    let cluster = cluster_with(1, |builder, _| {
        builder.with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/hold/{ticket_type}", hold_three);
                route.get("/events/{event}/scans/{payload}", scan);
            });
        })
    })
    .await;
    let (concert, ga, payload) = cluster
        .on(0, async || {
            let (concert, ga) = concert(2).await;
            let taylor = user("Taylor").await;
            buy(&cluster, &ga.hold(1).for_user(&taylor).await.unwrap()).await;
            let payload = taylor.tickets().get().await.unwrap()[0].qr_code().unwrap();
            (concert, ga, payload)
        })
        .await;
    let app = cluster.app();
    let json = |path: String| app.get(path).header("accept", "application/json");

    json(format!("/hold/{}", ga.id))
        .await
        .assert_status(409)
        .assert_exact_json(json!({
            "message": "Only 1 General admission ticket left.",
            "error": "sold_out",
            "ticket_type": "General admission",
            "requested": 3,
            "available": 1,
        }));
    // A page gets the framework's, with its status...
    app.get(format!("/hold/{}", ga.id))
        .await
        .assert_status(409)
        .assert_dont_see("sold_out");

    let scan = format!("/events/{}/scans/{payload}", concert.id);
    json(scan.clone()).await.assert_ok();
    let used = json(scan).await;
    used.assert_status(409)
        .assert_json_path("error", "already_checked_in")
        .assert_json_path("gate", "North")
        .assert_json_path_where("at", |at: String| !at.is_empty())
        .assert_json_path_where("message", |message: String| {
            message.starts_with("This ticket was checked in at ")
                && message.ends_with(" at gate North.")
        });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn testing_travel_moves_the_packages_timers_on_under_a_frozen_clock() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            // One transaction, as `refresh_database` runs a test in, which freezes PostgreSQL's
            // clock...
            db::transaction(async |_| {
                let (concert, ga) = concert(10).await;
                let _hold = ga.hold(2).expires_in(1.minutes()).await?;
                assert_eq!(Tickets::sweep().await?.expired_holds, 0);
                testing::travel(61.seconds()).await?;
                assert_eq!(Tickets::sweep().await?.expired_holds, 1);
                assert_eq!(fresh(&ga).await.held, 0);

                let checkout = buy(&cluster, &ga.hold(1).await?).await;
                let order = Order::find_or_fail(checkout.order.id).await?;
                cluster.gateway.fail(true);
                order.refund().await?;
                cluster.gateway.fail(false);
                assert_eq!(
                    Tickets::sweep().await?.refunds,
                    0,
                    "it waits out its back-off"
                );
                testing::travel(31.seconds()).await?;
                assert_eq!(Tickets::sweep().await?.refunds, 1);

                let room = concert.waiting_room();
                room.create().admit(1).every(10.seconds()).await?;
                for name in ["Taylor", "Abigail", "Jess"] {
                    room.join(&user(name).await).await?;
                }
                assert_eq!(WaitingRoom::admit().await?, 1);
                assert_eq!(WaitingRoom::admit().await?, 0, "the next turn is 10 s away");
                testing::travel(10.seconds()).await?;
                assert_eq!(WaitingRoom::admit().await?, 1);
                testing::travel(10.seconds()).await?;
                assert_eq!(WaitingRoom::admit().await?, 1);
                Ok(())
            })
            .await
            .unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_for_more_than_is_left_is_sold_out() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(3).await;
            let _first = ga.hold(2).await.unwrap();

            let error = refused(ga.hold(2).await);
            assert_eq!(
                error,
                Error::SoldOut {
                    ticket_type: "General admission".into(),
                    requested: 2,
                    available: 1
                }
            );
            assert!(error.to_string().contains("join the waitlist"));
            assert_eq!(
                refused(ga.hold(0).await),
                Error::InvalidQuantity { quantity: 0 }
            );
            assert_eq!(fresh(&ga).await.held, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_shares_one_capacity_between_ticket_types() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let venue = concert
                .pools()
                .create()
                .name("Venue")
                .capacity(3)
                .await
                .unwrap();
            let make = async |name: &str| {
                concert
                    .ticket_types()
                    .create()
                    .name(name)
                    .capacity(3)
                    .price(usd(4900))
                    .pool(&venue)
                    .await
                    .unwrap()
            };
            let (ga, vip) = (make("GA").await, make("VIP").await);

            let _ga = ga.hold(2).await.unwrap();
            assert_eq!(
                refused(vip.hold(2).await),
                Error::SoldOut {
                    ticket_type: "VIP".into(),
                    requested: 2,
                    available: 1
                }
            );
            let _vip = vip.hold(1).await.unwrap();
            assert_eq!(
                fresh(&vip).await.held,
                1,
                "the refused hold took nothing from its type"
            );
            assert_eq!(venue.fresh().await.unwrap().unwrap().held, 3);
            let stats = Tickets::stats(&concert).await.unwrap();
            assert_eq!(stats.len(), 3);
            assert!(stats[2].pool && stats[2].available == 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_slots_are_ticket_types_with_their_own_capacity() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let museum = Event::create().name("Museum, Saturday").await.unwrap();
            let slot = async |starts: i64, capacity: i64| {
                museum
                    .ticket_types()
                    .create()
                    .name(format!("{starts}:00 entry"))
                    .capacity(capacity)
                    .price(usd(1500))
                    .slot_starts_at(hours(starts))
                    .slot_ends_at(hours(starts + 1))
                    .await
                    .unwrap()
            };
            let (ten, eleven) = (slot(10, 1).await, slot(11, 5).await);

            let _ten = ten.hold(1).await.unwrap();
            assert!(matches!(refused(ten.hold(1).await), Error::SoldOut { .. }));
            let _eleven = eleven.hold(1).await.unwrap();

            let slots = museum
                .ticket_types()
                .filter(TicketType::slot_starts_at.is_not_null())
                .order_by(TicketType::slot_starts_at)
                .get()
                .await
                .unwrap();
            assert_eq!(
                slots.iter().map(TicketType::available).collect::<Vec<_>>(),
                [0, 4]
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn price_tiers_price_holds_in_their_window_and_close_the_sale_outside_it() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(100).await;
            ga.price_tiers()
                .create()
                .name("Early bird")
                .price(usd(3900))
                .ends_at(hours(2))
                .await
                .unwrap();
            ga.price_tiers()
                .create()
                .name("Regular")
                .price(usd(4900))
                .starts_at(hours(2))
                .await
                .unwrap();
            assert_eq!(ga.current_price().await.unwrap(), Some(usd(3900)));
            let hold = ga.hold(2).await.unwrap();
            assert_eq!(hold.subtotal, usd(7800));

            let later = concert
                .ticket_types()
                .create()
                .name("Door")
                .capacity(10)
                .price(usd(5900))
                .await
                .unwrap();
            later
                .price_tiers()
                .create()
                .name("At the door")
                .price(usd(5900))
                .starts_at(hours(5))
                .await
                .unwrap();
            assert_eq!(
                refused(later.hold(1).await),
                Error::NotOnSale {
                    ticket_type: "Door".into()
                }
            );
            assert_eq!(fresh(&later).await.held, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_batching_its_holds_makes_and_refuses_them_as_one_that_doesnt() {
    let cluster = cluster_with(1, |builder, _| {
        builder.with_env("TICKETING_BATCH_HOLDS", "true")
    })
    .await;
    cluster
        .on(0, async || {
            let (taylor, abigail) = (user("Taylor").await, user("Abigail").await);
            let concert = Event::create()
                .name("Rust Fest")
                .max_per_user(3)
                .await
                .unwrap();
            let ga = concert
                .ticket_types()
                .create()
                .name("GA")
                .capacity(4)
                .price(usd(4900))
                .max_per_user(2)
                .await
                .unwrap();
            let vip = concert
                .ticket_types()
                .create()
                .name("VIP")
                .capacity(10)
                .price(usd(14900))
                .await
                .unwrap();

            let hold = ga.hold(2).for_user(&taylor).await.unwrap();
            assert_eq!((hold.user_id, hold.quantity), (Some(taylor.id), 2));
            assert_eq!(hold.unit_price, usd(4900));
            assert!(hold.expires_at > laravel::now().plus(9.minutes()).timestamp());
            assert_eq!(
                refused(ga.hold(1).for_user(&taylor).await),
                Error::UserLimitExceeded {
                    ticket_type: "GA".into(),
                    max: 2,
                    already: 2
                }
            );
            assert_eq!(
                refused(vip.hold(2).for_user(&taylor).await),
                Error::EventLimitExceeded {
                    event: "Rust Fest".into(),
                    max: 3,
                    already: 2
                }
            );
            assert_eq!(
                refused(ga.hold(3).for_user(&abigail).await),
                Error::SoldOut {
                    ticket_type: "GA".into(),
                    requested: 3,
                    available: 2
                }
            );
            vip.price_tiers()
                .create()
                .name("Later")
                .price(usd(9900))
                .starts_at(hours(5))
                .await
                .unwrap();
            assert!(vip.hold(1).await.unwrap_err().is_not_on_sale());

            // A refusal took nothing, though the batch it was in was committed...
            assert_eq!((fresh(&ga).await.held, fresh(&vip).await.held), (2, 0));
            let counted: Vec<i64> = db::table("ticketing_purchases")
                .filter(col("user_id").eq(taylor.id))
                .order_by("ticket_type_id")
                .pluck("quantity")
                .await
                .unwrap();
            assert_eq!(counted, [2]);
            assert_eq!(outbox("TicketsHeld").await, 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batching_servers_holds_inside_the_apps_transaction_commit_or_roll_back_with_it() {
    let cluster = cluster_with(1, |builder, _| {
        builder.with_env("TICKETING_BATCH_HOLDS", "true")
    })
    .await;
    cluster
        .on(0, async || {
            let taylor = user("Taylor").await;
            let (_, weekend, ticket_types) = common::weekend(10, 10).await;
            let [saturday, ..] = &ticket_types;
            let held = async || {
                let mut held = Vec::new();
                for ticket_type in &ticket_types {
                    let ticket_type = fresh(ticket_type).await;
                    assert_eq!(consistent(&ticket_type).await.unwrap(), Ok(()));
                    held.push(ticket_type.held);
                }
                held
            };
            let counted = async || -> i64 {
                (db::table("ticketing_event_purchases").filter(col("user_id").eq(taylor.id)))
                    .value("quantity")
                    .await
                    .unwrap()
                    .unwrap_or(0)
            };
            // Outside a transaction, the batcher writes the hold...
            let _outside = saturday.hold(1).for_user(&taylor).await.unwrap();

            // ...and inside the app's own, it's made in that transaction, which sees it and takes
            // it back with the rest when it rolls back...
            let rolled_back = db::transaction(async |_| {
                let hold = saturday.hold(2).for_user(&taylor).await.unwrap();
                let _bundle = weekend.hold(1).for_user(&taylor).await.unwrap();
                assert!(HoldRecord::find(hold.id).await?.is_some());
                Err::<(), _>(laravel::Error::msg("the app changed its mind"))
            })
            .await;
            assert_eq!(
                rolled_back.unwrap_err().to_string(),
                "the app changed its mind"
            );
            assert_eq!(held().await, [1, 0, 0]);
            assert_eq!(counted().await, 1);
            assert_eq!(outbox("TicketsHeld").await, 1);

            // ...or keeps it when it commits, past a refusal it went on from.
            db::transaction(async |_| {
                assert!(saturday.hold(10).await.unwrap_err().is_sold_out());
                let _hold = saturday.hold(2).for_user(&taylor).await?;
                let _bundle = weekend.hold(1).await?;
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(held().await, [4, 1, 1]);
            assert_eq!(counted().await, 3);
            assert_eq!(outbox("TicketsHeld").await, 5);
            let _after = saturday.hold(1).await.unwrap();
            assert_eq!(held().await, [5, 1, 1]);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_payment_whose_pool_sold_out_is_refunded_and_takes_nothing_from_its_ticket_type() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let venue = concert
                .pools()
                .create()
                .name("Venue")
                .capacity(2)
                .await
                .unwrap();
            let mut types = Vec::new();
            for name in ["GA", "VIP"] {
                types.push(
                    concert
                        .ticket_types()
                        .create()
                        .name(name)
                        .capacity(2)
                        .price(usd(4900))
                        .pool(&venue)
                        .await
                        .unwrap(),
                );
            }
            let late = types[0].hold(2).await.unwrap();
            let checkout = late.checkout().await.unwrap();
            run_out(late.id).await;
            Tickets::sweep().await.unwrap();
            let _someone_else = types[1].hold(2).await.unwrap();

            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Refunded);
            assert_eq!(
                (fresh(&types[0]).await.sold, fresh(&types[0]).await.held),
                (0, 0)
            );
            let venue = venue.fresh().await.unwrap().unwrap();
            assert_eq!((venue.sold, venue.held), (0, 2));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn promo_codes_discount_once_each_use_and_refuse_when_used_up_unknown_or_expired() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(100).await;
            concert
                .promo_codes()
                .create()
                .code("early")
                .percent_off(20)
                .max_uses(1)
                .await
                .unwrap();
            concert
                .promo_codes()
                .create()
                .code("OLD")
                .amount_off(usd(500))
                .expires_at(hours(-1))
                .await
                .unwrap();

            let first = ga.hold(2).await.unwrap();
            let checkout = first.checkout().with_promo("Early").await.unwrap();
            assert_eq!(checkout.order.discount, usd(1960));
            assert_eq!(checkout.order.total, usd(7840));

            let second = ga.hold(1).await.unwrap();
            assert_eq!(
                refused(second.checkout().with_promo("EARLY").await),
                Error::PromoCodeUsedUp {
                    code: "EARLY".into(),
                    max_uses: 1
                }
            );
            assert_eq!(
                refused(second.checkout().with_promo("NOPE").await),
                Error::PromoCodeNotFound {
                    code: "NOPE".into()
                }
            );
            assert_eq!(
                refused(second.checkout().with_promo("old").await),
                Error::PromoCodeExpired { code: "OLD".into() }
            );
            let plain = second.checkout().await.unwrap();
            assert_eq!(plain.order.total, usd(4900));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_promo_codes_use_comes_back_when_its_order_expires_unpaid() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(100).await;
            let code = concert
                .promo_codes()
                .create()
                .code("ONE")
                .percent_off(50)
                .max_uses(1)
                .await
                .unwrap();
            let hold = ga.hold(1).await.unwrap();
            let checkout = hold.checkout().with_promo("ONE").await.unwrap();
            assert_eq!(code.fresh().await.unwrap().unwrap().uses, 1);

            run_out(hold.id).await;
            assert_eq!(Tickets::sweep().await.unwrap().expired_holds, 1);
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Expired);
            assert_eq!(code.fresh().await.unwrap().unwrap().uses, 0);
            assert_eq!(
                cluster.gateway.expired(),
                std::slice::from_ref(&checkout.session_id)
            );

            let next = ga.hold(1).await.unwrap();
            assert_eq!(
                next.checkout()
                    .with_promo("ONE")
                    .await
                    .unwrap()
                    .order
                    .discount,
                usd(2450)
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn limits_per_order_and_per_user_are_kept() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let taylor = user("Taylor").await;
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = concert
                .ticket_types()
                .create()
                .name("GA")
                .capacity(100)
                .price(usd(4900))
                .max_per_order(4)
                .max_per_user(3)
                .await
                .unwrap();

            assert_eq!(
                refused(ga.hold(5).for_user(&taylor).await),
                Error::OrderLimitExceeded {
                    ticket_type: "GA".into(),
                    max: 4
                }
            );
            let first = ga.hold(2).for_user(&taylor).await.unwrap();
            assert_eq!(
                refused(ga.hold(2).for_user(&taylor).await),
                Error::UserLimitExceeded {
                    ticket_type: "GA".into(),
                    max: 3,
                    already: 2
                }
            );
            assert_eq!(
                fresh(&ga).await.held,
                2,
                "the refused hold gave its stock back"
            );
            first.release().await.unwrap();
            let _again = ga.hold(3).for_user(&taylor).await.unwrap();
            let _anyone = ga.hold(4).await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn holds_end_by_the_sweeper_or_by_release_and_give_their_stock_back() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let short = ga.hold(2).expires_in(1.hour()).await.unwrap();
            let released = ga.hold(3).await.unwrap();
            let kept = ga.hold(1).await.unwrap();
            assert_eq!(Tickets::sweep().await.unwrap().expired_holds, 0);

            run_out(short.id).await;
            assert_eq!(
                refused(short.checkout().await),
                Error::HoldExpired { hold: short.id },
                "a hold whose time is up can't be checked out, swept or not"
            );
            assert_eq!(Tickets::sweep().await.unwrap().expired_holds, 1);
            assert_eq!(
                refused(short.checkout().await),
                Error::HoldClosed {
                    hold: short.id,
                    status: "expired".into()
                }
            );
            released.release().await.unwrap();
            assert_eq!(fresh(&ga).await.held, 1);
            assert_eq!(
                kept.fresh().await.unwrap().unwrap().status,
                HoldStatus::Active
            );
            assert_eq!(
                (outbox("HoldExpired").await, outbox("HoldReleased").await),
                (1, 1)
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_is_idempotent_for_a_hold_and_for_a_key() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let first = hold.checkout().idempotency_key("key-1").await.unwrap();
            let again = hold.checkout().idempotency_key("key-1").await.unwrap();
            let other_key = hold.checkout().idempotency_key("key-2").await.unwrap();
            assert_eq!(first.order.id, again.order.id);
            assert_eq!(first.order.id, other_key.order.id);
            assert_eq!(
                (first.url.clone(), first.session_id.clone()),
                (again.url, again.session_id)
            );
            assert_eq!(cluster.gateway.sessions().len(), 1);
            assert_eq!(
                cluster.gateway.sessions()[0].idempotency_key,
                format!("ticketing-order-{}-checkout", first.order.id)
            );

            let another = ga.hold(1).await.unwrap();
            assert_eq!(
                refused(another.checkout().idempotency_key("key-1").await),
                Error::IdempotencyKeyReused {
                    key: "key-1".into()
                }
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_that_costs_nothing_is_paid_without_the_gateway() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            concert
                .promo_codes()
                .create()
                .code("COMP")
                .percent_off(100)
                .await
                .unwrap();
            let hold = ga.hold(2).await.unwrap();
            let checkout = hold.checkout().with_promo("COMP").await.unwrap();
            assert_eq!(checkout.order.status, OrderStatus::Paid);
            assert_eq!(checkout.url, "http://tickets.test/tickets");
            assert_eq!(checkout.order.tickets().count().await.unwrap(), 2);
            assert!(cluster.gateway.sessions().is_empty());

            let refund = checkout.order.refund().await.unwrap();
            assert_eq!(refund.status, RefundStatus::Refunded);
            assert_eq!(
                Order::find_or_fail(checkout.order.id).await.unwrap().status,
                OrderStatus::Refunded
            );
            assert!(
                cluster.gateway.refunds().is_empty(),
                "nothing was paid, so nothing goes to the gateway"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_webhook_does_nothing_and_an_expired_session_releases_the_hold() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            let paid = cluster.gateway.paid(&checkout.session_id);
            assert_eq!(
                Webhooks::receive(paid.clone()).await.unwrap(),
                Received::Handled
            );
            assert_eq!(Webhooks::receive(paid).await.unwrap(), Received::Duplicate);
            assert_eq!(checkout.order.tickets().count().await.unwrap(), 2);
            assert_eq!(outbox("OrderPaid").await, 1);

            let abandoned = ga.hold(3).await.unwrap();
            let left = abandoned.checkout().await.unwrap();
            let expired = cluster.gateway.expired_webhook(&left.session_id);
            assert_eq!(Webhooks::receive(expired).await.unwrap(), Received::Handled);
            assert_eq!(
                Order::find_or_fail(left.order.id).await.unwrap().status,
                OrderStatus::Cancelled
            );
            assert_eq!(
                abandoned.fresh().await.unwrap().unwrap().status,
                HoldStatus::Released
            );
            assert_eq!((fresh(&ga).await.sold, fresh(&ga).await.held), (2, 0));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_after_its_hold_expired_keeps_the_tickets_while_the_stock_is_there() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let taylor = user("Taylor").await;
            let (_concert, ga) = concert(2).await;
            let hold = ga.hold(2).for_user(&taylor).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            run_out(hold.id).await;
            Tickets::sweep().await.unwrap();
            assert_eq!(fresh(&ga).await.held, 0);

            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(taylor.tickets().get().await.unwrap().len(), 2);
            assert_eq!((fresh(&ga).await.sold, fresh(&ga).await.held), (2, 0));
            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<OrderPaid>(|paid| paid.late);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_after_its_hold_expired_and_its_stock_sold_is_refunded_and_recorded() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(2).await;
            let late = ga.hold(2).await.unwrap();
            let checkout = late.checkout().await.unwrap();
            run_out(late.id).await;
            Tickets::sweep().await.unwrap();
            let _someone_else = ga.hold(2).await.unwrap();

            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Refunded);
            assert_eq!(order.refund_reason.as_deref(), Some("payment_after_expiry"));
            assert!(order.refunded_at.is_some());
            assert_eq!(order.tickets().count().await.unwrap(), 0);
            let refunds = cluster.gateway.refunds();
            assert_eq!(refunds.len(), 1);
            assert_eq!(refunds[0].amount, usd(9800));
            assert_eq!((fresh(&ga).await.sold, fresh(&ga).await.held), (0, 2));
            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<OrderRefunded>(|refunded| {
                refunded.reason == "payment_after_expiry"
            });
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_made_in_the_gateway_voids_the_tickets_even_before_its_payment_arrives() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            let refunded = cluster.gateway.refunded_webhook(&checkout.session_id);
            assert!(matches!(
                Webhooks::receive(refunded.clone()).await.unwrap(),
                Received::Deferred(_)
            ));
            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            assert_eq!(fresh(&ga).await.sold, 2);

            // The refund waits out its back-off, then the sweeper handles it...
            db::table("ticketing_webhook_events")
                .filter(col("id").eq(&refunded.id))
                .update(values! { locked_until: None::<Timestamp> })
                .await
                .unwrap();
            assert_eq!(Tickets::sweep().await.unwrap().webhooks, 1);
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refund_reason.as_deref()),
                (OrderStatus::Refunded, Some("gateway"))
            );
            let tickets = order.tickets().get().await.unwrap();
            assert!(
                tickets
                    .iter()
                    .all(|ticket| ticket.status == TicketStatus::Refunded)
            );
            assert_eq!(fresh(&ga).await.sold, 0);
            assert_eq!(
                Webhooks::receive(refunded).await.unwrap(),
                Received::Duplicate
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stripe_route_takes_signed_recorded_events_once_and_refuses_bad_signatures() {
    let cluster = one().await;
    let app = cluster.app();
    let (order, session) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            (checkout.order, checkout.session_id)
        })
        .await;
    let body = include_str!("webhooks/checkout.session.completed.json")
        .replace("{session}", &session)
        .replace("{order}", &order.id.to_string());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let signature = sign_stripe_webhook(body.as_bytes(), WEBHOOK_SECRET, now);
    let post = |signature: String| {
        app.post("/stripe/webhook")
            .header("content-type", "application/json")
            .header("stripe-signature", signature)
            .body(body.clone())
    };

    post("t=1,v1=00".into()).await.assert_status(400);
    post(sign_stripe_webhook(body.as_bytes(), "whsec_wrong", now))
        .await
        .assert_status(400);
    post(sign_stripe_webhook(
        body.as_bytes(),
        WEBHOOK_SECRET,
        now - 3600,
    ))
    .await
    .assert_status(400);
    post(signature.clone())
        .await
        .assert_ok()
        .assert_see("Handled");
    post(signature).await.assert_ok().assert_see("Duplicate");
    cluster
        .on(0, async || {
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(order.gateway_payment_id.as_deref(), Some("pi_3Recorded"));
            assert_eq!(order.tickets().count().await.unwrap(), 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_checks_in_once_and_forged_or_foreign_codes_are_refused() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let taylor = user("Taylor").await;
            let (concert, ga) = concert(10).await;
            let hold = ga.hold(1).for_user(&taylor).await.unwrap();
            buy(&cluster, &hold).await;
            let ticket = &taylor.tickets().get().await.unwrap()[0];
            let payload = ticket.qr_code().unwrap();
            assert!(payload.starts_with(&format!("T1.{}.", ticket.id)));

            let mut forged = payload.clone();
            let last = forged.pop().unwrap();
            forged.push(if last == '0' { '1' } else { '0' });
            assert_eq!(
                refused(concert.check_in(&forged).await),
                Error::InvalidTicket
            );
            assert_eq!(
                refused(concert.check_in("hello").await),
                Error::InvalidTicket
            );
            let elsewhere = Event::create().name("Other").await.unwrap();
            assert_eq!(
                refused(elsewhere.check_in(&payload).await),
                Error::WrongEvent { ticket: ticket.id }
            );

            let admitted = concert.check_in(&payload).at_gate("A").await.unwrap();
            assert_eq!(admitted.checked_in_gate.as_deref(), Some("A"));
            let at = admitted.checked_in_at.unwrap();
            assert_eq!(
                refused(concert.check_in(&payload).at_gate("B").await),
                Error::AlreadyCheckedIn {
                    at,
                    gate: Some("A".into())
                }
            );
            // Another event's gate sends its holder on, used or not...
            assert_eq!(
                refused(elsewhere.check_in(&payload).await),
                Error::WrongEvent { ticket: ticket.id }
            );
            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<TicketCheckedIn>(|scan| {
                scan.gate.as_deref() == Some("A")
            });
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transfer_moves_the_ticket_and_the_old_code_stops_working() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess) = (user("Taylor").await, user("Jess").await);
            let (concert, ga) = concert(10).await;
            let hold = ga.hold(2).for_user(&taylor).await.unwrap();
            buy(&cluster, &hold).await;
            let tickets = taylor.tickets().get().await.unwrap();
            let old = tickets[0].qr_code().unwrap();

            let moved = tickets[0].transfer_to(&jess).await.unwrap();
            assert_eq!(moved.user_id, Some(jess.id));
            assert_eq!(jess.tickets().get().await.unwrap().len(), 1);
            assert_eq!(taylor.tickets().get().await.unwrap().len(), 1);
            assert_eq!(refused(concert.check_in(&old).await), Error::InvalidTicket);
            assert_eq!(
                refused(tickets[0].transfer_to(&taylor).await),
                Error::NotTheHolder { ticket: moved.id },
                "the stale copy says Taylor holds it"
            );
            concert.check_in(&moved.qr_code().unwrap()).await.unwrap();
            assert!(matches!(
                refused(moved.transfer_to(&taylor).await),
                Error::AlreadyCheckedIn { .. }
            ));
            assert_eq!(outbox("TicketTransferred").await, 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_voids_the_tickets_and_puts_the_stock_back_once() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let taylor = user("Taylor").await;
            let (concert, ga) = concert(10).await;
            let hold = ga.hold(2).for_user(&taylor).await.unwrap();
            let checkout = buy(&cluster, &hold).await;
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();

            let refund = order.refund().await.unwrap();
            assert_eq!(
                (refund.status, refund.amount, refund.quantity),
                (RefundStatus::Refunded, usd(9800), 2)
            );
            let refunded = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (refunded.status, refunded.refund_reason.as_deref()),
                (OrderStatus::Refunded, Some("requested"))
            );
            assert_eq!(refunded.refunded, usd(9800));
            assert!(taylor.tickets().get().await.unwrap().is_empty());
            assert_eq!(fresh(&ga).await.sold, 0);
            let refunds = cluster.gateway.refunds();
            assert_eq!(refunds.len(), 1);
            assert_eq!(
                refunds[0].idempotency_key,
                format!("ticketing-refund-{}", refund.id)
            );
            assert_eq!(
                refused(order.refund().await),
                Error::OrderNotPaid {
                    order: order.id,
                    status: "refunded".into(),
                    action: "refunded"
                }
            );

            let used = ga.hold(2).for_user(&taylor).await.unwrap();
            let used = Order::find_or_fail(buy(&cluster, &used).await.order.id)
                .await
                .unwrap();
            let ticket = used.tickets().first().await.unwrap().unwrap();
            concert.check_in(&ticket.qr_code().unwrap()).await.unwrap();
            assert_eq!(
                refused(used.refund().await),
                Error::TicketsUsed {
                    order: used.id,
                    action: "refunded"
                }
            );
            assert_eq!(
                fresh(&ga).await.sold,
                2,
                "the refused refund put nothing back"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_the_gateway_refuses_is_sent_again_by_the_sweeper() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(1).await.unwrap();
            let order = Order::find_or_fail(buy(&cluster, &hold).await.order.id)
                .await
                .unwrap();

            cluster.gateway.fail(true);
            let refund = order.refund().await.unwrap();
            assert_eq!(refund.status, RefundStatus::Pending);
            assert!(refund.last_error.unwrap().contains("failing"));
            assert_eq!(
                Order::find_or_fail(order.id).await.unwrap().status,
                OrderStatus::Refunding
            );
            assert_eq!(
                fresh(&ga).await.sold,
                0,
                "the tickets are void and the stock back already"
            );
            assert_eq!(
                Tickets::sweep().await.unwrap().refunds,
                0,
                "it waits out its back-off"
            );

            cluster.gateway.fail(false);
            db::table("ticketing_refunds")
                .filter(col("id").eq(refund.id))
                .update(values! { locked_until: None::<Timestamp> })
                .await
                .unwrap();
            assert_eq!(Tickets::sweep().await.unwrap().refunds, 1);
            assert_eq!(
                Order::find_or_fail(order.id).await.unwrap().status,
                OrderStatus::Refunded
            );
            assert_eq!(cluster.gateway.refunds().len(), 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_sweeper_finds_a_paid_order_without_tickets_without_counting_every_orders() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let issued = ga.hold(1).await.unwrap().pay(Payment::offline("cash"));
            issued.await.unwrap().issue().await.unwrap();
            // Paid, and the server stopped before it issued the tickets...
            let paid = ga.hold(2).await.unwrap().pay(Payment::offline("cash"));
            let paid = paid.await.unwrap();
            let counted = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&counted);
            db::manager().listen(move |query| {
                let sql = query.sql.to_lowercase();
                if sql.contains("count(") && sql.contains("ticketing_tickets") {
                    seen.store(true, Ordering::SeqCst);
                }
            });

            // ...so the sweeper issues them, finding the order by when its tickets were issued,
            // where it counted every paid order's tickets...
            assert_eq!(Tickets::sweep().await.unwrap().reissued, 1);
            assert!(
                !counted.load(Ordering::SeqCst),
                "the sweeper counted every paid order's tickets"
            );
            assert_eq!(paid.order().tickets().count().await.unwrap(), 2);
            // ...once.
            assert_eq!(Tickets::sweep().await.unwrap().reissued, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_voids_the_tickets_without_a_refund_and_a_box_office_sale_issues_them() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let paid = hold.pay(Payment::offline("cash")).await.unwrap();
            let order = paid.order().clone();
            assert_eq!(
                (order.status, order.gateway.as_str()),
                (OrderStatus::Paid, "offline")
            );
            let tickets = paid.clone().issue().await.unwrap();
            assert_eq!(tickets.len(), 2);
            let ids =
                |tickets: &[Ticket]| tickets.iter().map(|ticket| ticket.id).collect::<Vec<_>>();
            assert_eq!(
                ids(&paid.issue().await.unwrap()),
                ids(&tickets),
                "issuing again issues nothing new"
            );
            assert_eq!(outbox("TicketIssued").await, 2);

            let cancelled = order.cancel().await.unwrap();
            assert_eq!(cancelled.status, OrderStatus::Cancelled);
            assert!(cluster.gateway.refunds().is_empty());
            assert_eq!(fresh(&ga).await.sold, 0);
            assert_eq!(outbox("OrderCancelled").await, 1);
            let ticket = &order.tickets().get().await.unwrap()[0];
            assert!(matches!(
                refused(concert.check_in(&ticket.qr_code().unwrap()).await),
                Error::TicketVoid { .. }
            ));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_waitlist_offers_returned_stock_to_the_line_in_order() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess, sam) = (user("Taylor").await, user("Jess").await, user("Sam").await);
            let (_concert, ga) = concert(2).await;
            let hold = ga.hold(2).for_user(&taylor).await.unwrap();
            assert!(matches!(refused(ga.hold(1).await), Error::SoldOut { .. }));

            let jess_entry = ga.waitlist().join(&jess).quantity(2).await.unwrap();
            let sam_entry = ga.waitlist().join(&sam).await.unwrap();
            assert_eq!(
                ga.waitlist().join(&sam).await.unwrap().id,
                sam_entry.id,
                "joining twice keeps the place"
            );
            assert_eq!(ga.waitlist().position(&jess).await.unwrap(), Some(1));
            assert_eq!(ga.waitlist().position(&sam).await.unwrap(), Some(2));

            run_out(hold.id).await;
            Tickets::sweep().await.unwrap();
            let offered = jess_entry.fresh().await.unwrap().unwrap();
            assert_eq!(offered.status, WaitlistStatus::Offered);
            let offer = offered.hold().await.unwrap().unwrap();
            assert_eq!((offer.quantity, offer.user_id), (2, Some(jess.id)));
            assert_eq!(jess.holds().await.unwrap().len(), 1);
            assert_eq!(
                fresh(&ga).await.held,
                2,
                "nobody outside the line could take it"
            );
            assert_eq!(ga.waitlist().position(&sam).await.unwrap(), Some(1));

            buy(&cluster, &offer).await;
            assert_eq!(
                jess_entry.fresh().await.unwrap().unwrap().status,
                WaitlistStatus::Converted
            );
            assert_eq!(outbox("WaitlistOffered").await, 1);
            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<WaitlistOffered>(|offer| offer.user_id == jess.id);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offer_left_to_expire_goes_to_the_next_in_line_and_leaving_takes_you_out() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (jess, sam, kai) = (user("Jess").await, user("Sam").await, user("Kai").await);
            let (_concert, ga) = concert(1).await;
            let first = ga.waitlist().join(&jess).await.unwrap();
            assert_eq!(
                first.fresh().await.unwrap().unwrap().status,
                WaitlistStatus::Offered,
                "stock was there"
            );
            let second = ga.waitlist().join(&sam).await.unwrap();
            ga.waitlist().join(&kai).await.unwrap();
            assert!(ga.waitlist().leave(&kai).await.unwrap());
            assert_eq!(ga.waitlist().position(&kai).await.unwrap(), None);

            run_out(first.fresh().await.unwrap().unwrap().hold_id.unwrap()).await;
            Tickets::sweep().await.unwrap();
            assert_eq!(
                first.fresh().await.unwrap().unwrap().status,
                WaitlistStatus::Expired
            );
            assert_eq!(
                second.fresh().await.unwrap().unwrap().status,
                WaitlistStatus::Offered
            );
            assert_eq!(ga.waitlist().waiting().await.unwrap().len(), 0);

            let back = ga.waitlist().join(&jess).await.unwrap();
            assert_eq!(back.status, WaitlistStatus::Waiting);
            assert!(back.id > second.id, "joining again goes to the back");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_handles_each_event_once() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let mut runs = 0;
            assert!(
                Inbox::once("emails", "01JEVENT", async || {
                    runs += 1;
                    Ok(())
                })
                .await
                .unwrap()
            );
            assert!(
                !Inbox::once("emails", "01JEVENT", async || {
                    runs += 1;
                    Ok(())
                })
                .await
                .unwrap()
            );
            assert!(
                Inbox::once("analytics", "01JEVENT", async || Ok(()))
                    .await
                    .unwrap()
            );
            assert!(
                Inbox::once("emails", "01JOTHER", async || Err(laravel::Error::msg(
                    "down"
                )))
                .await
                .is_err()
            );
            assert!(
                Inbox::once("emails", "01JOTHER", async || Ok(()))
                    .await
                    .unwrap(),
                "a failure leaves it to retry"
            );
            assert_eq!(runs, 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_console_commands_sweep_show_stats_publish_and_bench() {
    let cluster = one().await;
    let app = cluster.app();
    let event = cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            run_out(hold.id).await;
            concert
        })
        .await;
    app.command("ticketing:sweep")
        .await
        .assert_successful()
        .assert_error_output_contains("Expired 1 holds");
    app.command(&format!("ticketing:stats {}", event.id))
        .await
        .assert_successful()
        .assert_output_contains("General admission");
    app.command("ticketing:outbox:publish")
        .await
        .assert_successful()
        .assert_error_output_contains("Published 2 events");
    app.command("ticketing:bench --tickets 20 --buyers 40 --concurrency 8")
        .await
        .assert_successful()
        .assert_output_contains("40 holds tried")
        .assert_error_output_contains("No ticket was oversold");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_gateway_stops_a_production_application_from_starting() {
    let error = configure("sqlite::memory:", FakeGateway::new())
        .with_env("APP_ENV", "production")
        .create()
        .boot()
        .await
        .expect_err("it shouldn't start")
        .to_string();
    assert!(error.contains("STRIPE_SECRET"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_box_office_payment_for_a_hold_whose_stock_was_resold_is_refused_and_recorded() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            // A hold paid at the till, and one whose buyer had opened checkout at the gateway...
            for checked_out in [false, true] {
                let (_concert, ga) = concert(2).await;
                let late = ga.hold(2).await.unwrap();
                if checked_out {
                    late.checkout().await.unwrap();
                }
                run_out(late.id).await;
                Tickets::sweep().await.unwrap();
                let _resold = ga.hold(2).await.unwrap();

                let id = late.id;
                assert!(matches!(
                    refused(late.pay(Payment::offline("cash")).await),
                    Error::SoldOut { requested: 2, .. }
                ));
                let order = Order::first_where(Order::hold_id.eq(id))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    (order.status, order.refund_reason.as_deref()),
                    (OrderStatus::Refunded, Some("payment_after_expiry"))
                );
                assert_eq!(order.gateway, "offline", "{checked_out}");
                assert!(
                    cluster.gateway.refunds().is_empty(),
                    "cash goes back at the till"
                );
                assert_eq!((fresh(&ga).await.sold, fresh(&ga).await.held), (0, 2));
            }
        })
        .await;
}

/// A paid order of `quantity` of `ga`, with its tickets in order and its session's id.
async fn bought(cluster: &Cluster, hold: &Hold) -> (Order, Vec<Ticket>, String) {
    let session = buy(cluster, hold).await.session_id;
    let order = Order::first_where(Order::hold_id.eq(hold.id))
        .await
        .unwrap()
        .unwrap();
    let tickets = order
        .tickets()
        .order_by(Ticket::number)
        .get()
        .await
        .unwrap();
    (order, tickets, session)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_refusal_has_a_check_on_the_error() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(1).await;
            let sold_out = ga.hold(2).await.unwrap_err();
            assert!(sold_out.is_sold_out());
            assert!(!sold_out.is_user_limit_exceeded() && !sold_out.is_invalid_quantity());
            assert!(ga.hold(0).await.unwrap_err().is_invalid_quantity());
            assert!(
                concert
                    .check_in("T1.1.x.00")
                    .await
                    .unwrap_err()
                    .is_invalid_ticket()
            );
            let hold = ga.hold(1).await.unwrap();
            assert!(
                hold.checkout()
                    .with_promo("NOPE")
                    .await
                    .unwrap_err()
                    .is_promo_code_not_found()
            );
            let other = laravel::abort(404);
            assert!(!other.is_sold_out() && !other.is_gateway());
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_events_limit_per_user_counts_its_ticket_types_together() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess) = (user("Taylor").await, user("Jess").await);
            let concert = Event::create()
                .name("Rust Fest")
                .max_per_user(4)
                .await
                .unwrap();
            let create = |name: &'static str| {
                concert
                    .ticket_types()
                    .create()
                    .name(name)
                    .capacity(100)
                    .price(usd(4900))
            };
            let ga = create("GA").max_per_user(3).await.unwrap();
            let vip = create("VIP").await.unwrap();

            let three = ga.hold(3).for_user(&taylor).await.unwrap();
            assert_eq!(
                refused(ga.hold(1).for_user(&taylor).await),
                Error::UserLimitExceeded {
                    ticket_type: "GA".into(),
                    max: 3,
                    already: 3
                },
                "the type's limit still holds"
            );
            let one_vip = vip.hold(1).for_user(&taylor).await.unwrap();
            let over = vip.hold(1).for_user(&taylor).await.unwrap_err();
            assert!(over.is_event_limit_exceeded());
            assert_eq!(
                common::error(&over),
                Error::EventLimitExceeded {
                    event: "Rust Fest".into(),
                    max: 4,
                    already: 4
                }
            );
            assert_eq!(fresh(&vip).await.held, 1, "the refused hold took nothing");
            let _jess = vip.hold(4).for_user(&jess).await.unwrap();
            let _anyone = vip.hold(10).await.unwrap();

            three.release().await.unwrap();
            let bought_vip = vip.hold(3).for_user(&taylor).await.unwrap();
            let (_order, tickets, _session) = bought(&cluster, &bought_vip).await;
            tickets[0].refund().await.unwrap();
            let _again = ga.hold(1).for_user(&taylor).await.unwrap();
            assert!(
                ga.hold(1)
                    .for_user(&taylor)
                    .await
                    .unwrap_err()
                    .is_event_limit_exceeded(),
                "a refund and a release each gave their tickets back to the count"
            );
            one_vip.release().await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_refunded_alone_gives_back_its_share_and_its_stock() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess) = (user("Taylor").await, user("Jess").await);
            let (concert, ga) = concert(3).await;
            concert
                .promo_codes()
                .create()
                .code("ODD")
                .amount_off(usd(100))
                .await
                .unwrap();
            let hold = ga.hold(3).for_user(&taylor).await.unwrap();
            hold.checkout().with_promo("ODD").await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;
            assert_eq!(order.total, usd(14600));
            ga.waitlist().join(&jess).await.unwrap();

            // Each ticket's share of its line, less its share of the discount, whose odd cent is
            // the first's...
            let refund = tickets[0].refund().await.unwrap();
            assert_eq!(
                (refund.status, refund.amount, refund.quantity),
                (RefundStatus::Refunded, usd(4866), 1)
            );
            let sent = cluster.gateway.refunds();
            assert_eq!(sent.len(), 1);
            assert_eq!(
                (sent[0].amount, sent[0].idempotency_key.clone()),
                (usd(4866), format!("ticketing-refund-{}", refund.id))
            );
            let ticket = tickets[0].fresh().await.unwrap().unwrap();
            assert_eq!(
                (ticket.status, ticket.refund_id),
                (TicketStatus::Refunded, Some(refund.id))
            );
            assert_eq!(taylor.tickets().get().await.unwrap().len(), 2);
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refunded),
                (OrderStatus::Paid, usd(4866))
            );
            assert_eq!(
                (fresh(&ga).await.sold, fresh(&ga).await.held),
                (2, 1),
                "its stock went to the waitlist"
            );
            assert_eq!(jess.holds().await.unwrap().len(), 1);
            assert!(matches!(
                refused(tickets[0].refund().await),
                Error::TicketVoid { .. }
            ));

            let rest = order.refund().tickets(&tickets[1..]).await.unwrap();
            assert_eq!((rest.amount, rest.quantity), (usd(9734), 2));
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refunded),
                (OrderStatus::Refunded, usd(14600)),
                "the shares add up to the total"
            );
            assert_eq!(order.refunds().count().await.unwrap(), 2);

            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<RefundIssued>(|issued| {
                issued.ticket_ids == [tickets[0].id] && issued.amount == usd(4866)
            });
            events.assert_dispatched_where::<RefundIssued>(|issued| {
                issued.ticket_ids == [tickets[1].id, tickets[2].id]
            });
            events.assert_dispatched_where::<OrderRefunded>(|refunded| {
                refunded.amount == usd(14600) && refunded.reason == "requested"
            });
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_of_money_keeps_the_tickets_and_no_refund_passes_what_was_paid() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;

            let goodwill = order.refund().amount(usd(1000)).await.unwrap();
            assert_eq!(
                (goodwill.status, goodwill.quantity),
                (RefundStatus::Refunded, 0)
            );
            assert!(goodwill.tickets().get().await.unwrap().is_empty());
            assert_eq!(fresh(&ga).await.sold, 2, "the tickets stay sold");
            assert_eq!(
                refused(order.refund().amount(usd(9000)).await),
                Error::RefundTooLarge {
                    order: order.id,
                    requested: usd(9000),
                    refundable: usd(8800)
                }
            );
            for wrong in [
                order.refund().amount(Money::of_minor(100, "EUR").unwrap()),
                order.refund().amount(usd(0)),
                order.refund().tickets(&[]),
            ] {
                assert!(matches!(refused(wrong.await), Error::InvalidRefund { .. }));
            }
            let other = ga.hold(1).await.unwrap();
            let (_other, others, _session) = bought(&cluster, &other).await;
            assert!(matches!(
                refused(order.refund().tickets(&others).await),
                Error::InvalidRefund { .. }
            ));

            let first = tickets[0].refund().await.unwrap();
            assert_eq!(first.amount, usd(4900));
            let second = tickets[1].refund().await.unwrap();
            assert_eq!(second.amount, usd(3900), "capped at what was left");
            assert_eq!(
                Order::find_or_fail(order.id).await.unwrap().status,
                OrderStatus::Refunded
            );
            assert_eq!(
                refused(order.refund().await),
                Error::OrderNotPaid {
                    order: order.id,
                    status: "refunded".into(),
                    action: "refunded"
                }
            );

            let fee = others[0].refund().amount(usd(4400)).await.unwrap();
            assert_eq!((fee.amount, fee.quantity), (usd(4400), 1));
            assert_eq!(fresh(&ga).await.sold, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_used_at_the_door_stays_and_its_order_refunds_the_rest() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;
            concert
                .check_in(&tickets[0].qr_code().unwrap())
                .await
                .unwrap();
            let used = Error::TicketsUsed {
                order: order.id,
                action: "refunded",
            };
            assert_eq!(refused(tickets[0].refund().await), used);
            assert_eq!(refused(order.refund().await), used);
            let refund = order.refund().tickets(&tickets[1..]).await.unwrap();
            assert_eq!(refund.amount, usd(4900));
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                order.status,
                OrderStatus::Paid,
                "one ticket is still in use"
            );
            assert_eq!(fresh(&ga).await.sold, 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refunds_made_in_the_gateways_dashboard_count_once_and_a_full_one_voids_the_rest() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let (order, tickets, session) = bought(&cluster, &hold).await;
            let gateway = &cluster.gateway;
            tickets[0].refund().await.unwrap();

            // The gateway's word for the package's own refund adds nothing...
            Webhooks::receive(gateway.partly_refunded_webhook(&session, usd(4900)))
                .await
                .unwrap();
            assert_eq!(order.refunds().count().await.unwrap(), 1);

            Webhooks::receive(gateway.partly_refunded_webhook(&session, usd(6900)))
                .await
                .unwrap();
            let dashboard = order
                .refunds()
                .filter(Refund::reason.eq("gateway"))
                .first()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (dashboard.amount, dashboard.quantity, dashboard.status),
                (usd(2000), 0, RefundStatus::Refunded)
            );
            assert_eq!(
                tickets[1].fresh().await.unwrap().unwrap().status,
                TicketStatus::Valid,
                "a partial refund in the dashboard is of money"
            );
            // An older total arriving late adds nothing either...
            Webhooks::receive(gateway.partly_refunded_webhook(&session, usd(4900)))
                .await
                .unwrap();
            assert_eq!(order.refunds().count().await.unwrap(), 2);

            Webhooks::receive(gateway.refunded_webhook(&session))
                .await
                .unwrap();
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refunded, order.refund_reason.as_deref()),
                (OrderStatus::Refunded, usd(9800), Some("gateway"))
            );
            assert_eq!(
                tickets[1].fresh().await.unwrap().unwrap().status,
                TicketStatus::Refunded
            );
            assert_eq!(fresh(&ga).await.sold, 0);
            assert_eq!(gateway.refunds().len(), 1, "only the package's own");
            assert_eq!(outbox("RefundIssued").await, 3);
            assert_eq!(outbox("OrderRefunded").await, 1);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stripe_gets_the_amount_of_a_partial_refund_and_a_key_of_its_own() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let (order, _tickets, _session) = bought(&cluster, &hold).await;
            let http = client::fake().with("api.stripe.com/v1/refunds", json!({ "id": "re_1" }));
            let stripe = Stripe::new("sk_test_123");
            let id = stripe
                .refund(&order, &usd(1500), "ticketing-refund-7")
                .await
                .unwrap();
            assert_eq!(id, "re_1");
            http.assert_sent(|request| {
                let form = String::from_utf8_lossy(request.body());
                request.url() == "https://api.stripe.com/v1/refunds"
                    && request.header("idempotency-key") == Some("ticketing-refund-7")
                    && form.contains("amount=1500")
                    && form.contains(&format!(
                        "payment_intent={}",
                        order.gateway_payment_id.as_deref().unwrap()
                    ))
            });

            // Krónur go in Stripe's hundredths, and fils Stripe doesn't take aren't sent...
            let krona = Money::of(1500, "ISK").unwrap();
            stripe
                .refund(&order, &krona, "ticketing-refund-8")
                .await
                .unwrap();
            http.assert_sent(|request| {
                request.header("idempotency-key") == Some("ticketing-refund-8")
                    && String::from_utf8_lossy(request.body()).contains("amount=150000&")
            });
            let fils = Money::of("5.125", "KWD").unwrap();
            let refused = stripe.refund(&order, &fils, "ticketing-refund-9").await;
            assert!(refused.unwrap_err().to_string().contains("for_stripe"));
            assert_eq!(http.sent().len(), 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_venue_is_laid_out_once_and_each_event_sells_and_maps_its_seats() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let hall = Venue::create().name("Town Hall").await.unwrap();
            let stalls = hall.sections().create().name("Stalls").await.unwrap();
            let front = stalls
                .add_row("A", 1..=4)
                .accessible([1])
                .companion([2])
                .await
                .unwrap();
            stalls.add_row("B", 1..=4).await.unwrap();
            let balcony = hall.sections().create().name("Balcony").await.unwrap();
            balcony.add_row("A", ["L1", "L2", "R1"]).await.unwrap();
            assert_eq!(
                front
                    .iter()
                    .map(|seat| seat.label.as_str())
                    .collect::<Vec<_>>(),
                [
                    "Stalls, row A, seat 1",
                    "Stalls, row A, seat 2",
                    "Stalls, row A, seat 3",
                    "Stalls, row A, seat 4"
                ]
            );
            assert_eq!(
                front
                    .iter()
                    .map(|seat| (seat.x, seat.y))
                    .collect::<Vec<_>>(),
                [(-1.5, 0.0), (-0.5, 0.0), (0.5, 0.0), (1.5, 0.0)]
            );
            assert!(front[0].accessible && front[1].companion && !front[2].accessible);
            let b2 = seat(&stalls, "B", "2").await;
            assert!(front[2].rank < front[3].rank && front[3].rank < b2.rank);
            assert!(b2.rank < seat(&balcony, "A", "L2").await.rank);

            for (row, refusal) in [
                (stalls.add_row("A", 1..=2).await, "has a row A already"),
                (
                    stalls.add_row("C", 1..=2).accessible([3]).await,
                    "has no seat 3",
                ),
                (
                    stalls.add_row("C", Vec::<i64>::new()).await,
                    "at least one seat",
                ),
            ] {
                let error = refused(row);
                assert!(
                    matches!(&error, Error::InvalidSeats { message } if message.contains(refusal)),
                    "{error}"
                );
            }

            let concert = Event::create()
                .name("Rust Fest")
                .venue(&hall)
                .await
                .unwrap();
            let reserved = concert
                .ticket_types()
                .create()
                .name("Reserved")
                .capacity(0)
                .price(usd(4900))
                .await
                .unwrap();
            let front_row = reserved
                .add_seats(&stalls)
                .rows(["A"])
                .price(usd(7900))
                .await
                .unwrap();
            assert_eq!(front_row, 4);
            assert_eq!(reserved.add_seats(&stalls).await.unwrap(), 4, "the rest");
            assert_eq!(reserved.add_seats(&stalls).await.unwrap(), 0);
            let reserved = fresh(&reserved).await;
            assert!(reserved.seated);
            assert_eq!((reserved.capacity, reserved.available()), (8, 8));
            assert_eq!(reserved.seats().count().await.unwrap(), 8);

            for (added, refusal) in [
                (
                    reserved
                        .add_seats(&balcony)
                        .price(Money::of_minor(100, "EUR").unwrap())
                        .await,
                    "priced in USD",
                ),
                (reserved.add_seats(&balcony).rows(["Z"]).await, "no row Z"),
            ] {
                let error = refused(added);
                assert!(
                    matches!(&error, Error::InvalidSeats { message } if message.contains(refusal)),
                    "{error}"
                );
            }
            let elsewhere = Venue::create().name("Elsewhere").await.unwrap();
            let pit = elsewhere.sections().create().name("Pit").await.unwrap();
            pit.add_row("A", 1..=2).await.unwrap();
            assert!(
                refused(reserved.add_seats(&pit).await)
                    .to_string()
                    .contains("another venue")
            );
            let (_other, ga) = concert_with_holds().await;
            assert!(
                refused(ga.add_seats(&stalls).await)
                    .to_string()
                    .contains("without seats")
            );

            let hold = reserved
                .hold_seats([seat(&stalls, "B", "2").await.id])
                .await
                .unwrap();
            let map = concert.seat_map().await.unwrap();
            assert_eq!(map.venue_id, Some(hall.id));
            assert_eq!(
                map.sections
                    .iter()
                    .map(|section| (section.name.as_str(), section.rows.len()))
                    .collect::<Vec<_>>(),
                [("Stalls", 2), ("Balcony", 1)]
            );
            let (a, b) = (&map.sections[0].rows[0], &map.sections[0].rows[1]);
            assert_eq!((a.name.as_str(), a.seats.len()), ("A", 4));
            assert_eq!(a.seats[2].price, Some(usd(7900)));
            assert_eq!(b.seats[0].price, Some(usd(4900)));
            assert_eq!(b.seats[1].status, Some(SeatStatus::Held));
            assert!(b.seats[0].is_available() && !b.seats[1].is_available());
            assert!(a.seats[0].accessible && a.seats[1].companion);
            let balcony = &map.sections[1].rows[0].seats[0];
            assert_eq!((balcony.ticket_type_id, balcony.status), (None, None));
            let json = serde_json::to_value(&map).unwrap();
            assert_eq!(json["sections"][0]["rows"][1]["seats"][1]["status"], "held");
            assert_eq!(
                json["sections"][0]["rows"][0]["seats"][2]["price"],
                json!({ "amount": 7900, "currency": "USD" })
            );
            hold.release().await.unwrap();
            assert!(concert.seat_map().await.unwrap().sections[0].rows[1].seats[1].is_available());
        })
        .await;
}

/// An event with general admission that has a hold already.
async fn concert_with_holds() -> (Event, TicketType) {
    let (concert, ga) = concert(10).await;
    let _hold = ga.hold(1).await.unwrap();
    (concert, ga)
}

/// An event at a hall whose stalls have two rows of four: row A at $79, with an accessible seat
/// and a companion seat at its left end, and row B at the ticket type's $49.
async fn priced_hall() -> (Event, TicketType, Section) {
    let hall = Venue::create().name("Town Hall").await.unwrap();
    let stalls = hall.sections().create().name("Stalls").await.unwrap();
    stalls
        .add_row("A", 1..=4)
        .accessible([1])
        .companion([2])
        .await
        .unwrap();
    stalls.add_row("B", 1..=4).await.unwrap();
    let concert = Event::create()
        .name("Rust Fest")
        .venue(&hall)
        .await
        .unwrap();
    let reserved = concert
        .ticket_types()
        .create()
        .name("Reserved")
        .capacity(0)
        .price(usd(4900))
        .await
        .unwrap();
    reserved
        .add_seats(&stalls)
        .rows(["A"])
        .price(usd(7900))
        .await
        .unwrap();
    reserved.add_seats(&stalls).await.unwrap();
    (concert, fresh(&reserved).await, stalls)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chosen_seats_are_held_all_or_none_each_at_its_own_price() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess) = (user("Taylor").await, user("Jess").await);
            let (concert, reserved, stalls) = priced_hall().await;
            let mut seats = Vec::new();
            for (row, number) in [("A", "1"), ("A", "2"), ("A", "3"), ("A", "4")] {
                seats.push(seat(&stalls, row, number).await.id);
            }
            let [a1, a2, a3, a4] = seats[..] else {
                unreachable!()
            };
            let mut seats = Vec::new();
            for number in ["1", "2", "3", "4"] {
                seats.push(seat(&stalls, "B", number).await.id);
            }
            let [b1, b2, b3, b4] = seats[..] else {
                unreachable!()
            };

            let hold = reserved
                .hold_seats([b3, b2])
                .for_user(&taylor)
                .await
                .unwrap();
            assert_eq!(hold.quantity, 2);
            assert_eq!(
                labels(&hold).await,
                ["Stalls, row B, seat 2", "Stalls, row B, seat 3"]
            );
            assert_eq!(hold.subtotal, usd(9800));
            assert_eq!(fresh(&reserved).await.held, 2);

            let taken = reserved
                .hold_seats([b3, b4])
                .for_user(&jess)
                .await
                .unwrap_err();
            assert!(taken.is_seat_taken());
            assert_eq!(
                common::error(&taken),
                Error::SeatTaken {
                    seats: vec!["Stalls, row B, seat 3".into()]
                }
            );
            let single = reserved.hold_seats([b4]).for_user(&jess).await.unwrap();
            assert_eq!(
                labels(&single).await,
                ["Stalls, row B, seat 4"],
                "the refused hold took none"
            );

            let (_other, ga) = concert_with_holds().await;
            assert!(
                ga.hold_seats([b1])
                    .await
                    .unwrap_err()
                    .is_seat_not_for_sale()
            );
            assert!(
                reserved
                    .hold_seats([999_999])
                    .await
                    .unwrap_err()
                    .is_seat_not_for_sale()
            );
            assert!(
                reserved
                    .hold_seats([])
                    .await
                    .unwrap_err()
                    .is_invalid_quantity()
            );
            assert!(
                reserved
                    .hold_seats([a1])
                    .await
                    .unwrap_err()
                    .is_accessible_seat()
            );
            assert!(
                reserved
                    .hold_seats([a2, a3])
                    .await
                    .unwrap_err()
                    .is_companion_seat()
            );
            let wheelchair = reserved.hold_seats([a1, a2]).accessible().await.unwrap();
            assert_eq!(wheelchair.subtotal, usd(15800));

            let front = reserved.hold_seats([a3, a4]).for_user(&jess).await.unwrap();
            assert_eq!(front.subtotal, usd(15800));
            concert
                .promo_codes()
                .create()
                .code("HALF")
                .percent_off(50)
                .await
                .unwrap();
            let checkout = front.checkout().with_promo("HALF").await.unwrap();
            assert_eq!(
                (checkout.order.subtotal, checkout.order.total),
                (usd(15800), usd(7900))
            );
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));

            hold.clone().release().await.unwrap();
            assert!(labels(&hold).await.is_empty());
            let available = reserved
                .seats()
                .filter(EventSeat::status.eq(SeatStatus::Available))
                .count()
                .await
                .unwrap();
            assert_eq!(available, 3);
            let _rest = reserved.hold_seats([b1, b2, b3]).await.unwrap();
            assert_eq!(fresh(&reserved).await.available(), 0);
            assert!(reserved.hold_seats([b2]).await.unwrap_err().is_sold_out());
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_best_seats_left_are_picked_side_by_side_from_the_front_and_the_middle() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, reserved, stalls) = common::seated(2, 6).await;
            let mut a1 = seat(&stalls, "A", "1").await;
            let mut a2 = seat(&stalls, "A", "2").await;
            update!(a1 { accessible: true }).await.unwrap();
            update!(a2 { companion: true }).await.unwrap();
            let best = async |quantity: i64| {
                let hold = reserved.hold(quantity).await.unwrap();
                labels(&hold).await
            };
            let seats = |row: &str, numbers: &[i64]| -> Vec<String> {
                numbers
                    .iter()
                    .map(|number| format!("Stalls, row {row}, seat {number}"))
                    .collect()
            };
            assert_eq!(best(2).await, seats("A", &[3, 4]));
            assert_eq!(best(2).await, seats("A", &[5, 6]));
            assert_eq!(
                best(3).await,
                seats("B", &[2, 3, 4]),
                "the first of two as good"
            );
            assert_eq!(best(1).await, seats("B", &[5]));

            // B1 and B6 are left apart, and the accessible and companion seats...
            let apart = reserved.hold(2).await.unwrap_err();
            assert!(apart.is_no_seats_together(), "{apart}");
            assert!(
                apart
                    .to_string()
                    .contains("no 2 seats side by side are left in Reserved")
            );
            assert!(matches!(
                refused(reserved.hold(3).await),
                Error::SoldOut {
                    requested: 3,
                    available: 2,
                    ..
                }
            ));
            assert!(matches!(
                refused(reserved.hold(3).accessible().await),
                Error::NoSeatsTogether {
                    requested: 3,
                    accessible: true,
                    ..
                }
            ));
            let accessible = reserved.hold(2).accessible().await.unwrap();
            assert_eq!(labels(&accessible).await, seats("A", &[1, 2]));
            assert_eq!(best(1).await, seats("B", &[1]));
            assert_eq!(best(1).await, seats("B", &[6]));
            assert!(reserved.hold(1).await.unwrap_err().is_sold_out());
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_best_seats_far_back_are_found_past_the_seats_read_first() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, reserved, stalls) = common::seated(10, 10).await;
            let mut back = seat(&stalls, "J", "5").await;
            update!(back { accessible: true }).await.unwrap();
            let hold = reserved.hold(2).accessible().await.unwrap();
            assert_eq!(
                labels(&hold).await,
                ["Stalls, row J, seat 5", "Stalls, row J, seat 6"]
            );
            let hold = reserved.hold(10).await.unwrap();
            assert_eq!(labels(&hold).await.len(), 10);
            assert!(
                labels(&hold)
                    .await
                    .iter()
                    .all(|label| label.contains("row A,"))
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_carries_its_seat_to_the_gate_and_its_refund_is_its_own_price() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess) = (user("Taylor").await, user("Jess").await);
            let (concert, reserved, stalls) = priced_hall().await;
            concert
                .promo_codes()
                .create()
                .code("FIFTH")
                .percent_off(20)
                .await
                .unwrap();
            let (a3, b3) = (seat(&stalls, "A", "3").await, seat(&stalls, "B", "3").await);
            let hold = reserved
                .hold_seats([b3.id, a3.id])
                .for_user(&taylor)
                .await
                .unwrap();
            hold.checkout().with_promo("FIFTH").await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;
            assert_eq!(order.total, usd(10240));
            assert_eq!(
                tickets
                    .iter()
                    .map(|ticket| (ticket.seat_id, ticket.seat_label.clone(), ticket.price))
                    .collect::<Vec<_>>(),
                [
                    (Some(a3.id), Some(a3.label.clone()), usd(7900)),
                    (Some(b3.id), Some(b3.label.clone()), usd(4900)),
                ]
            );
            assert_eq!(labels(&hold).await, [a3.label.clone(), b3.label.clone()]);

            let scanned = concert
                .check_in(&tickets[0].qr_code().unwrap())
                .at_gate("North")
                .await
                .unwrap();
            assert_eq!(scanned.seat_label.as_deref(), Some("Stalls, row A, seat 3"));

            let refund = tickets[1].refund().await.unwrap();
            assert_eq!(refund.amount, usd(3920), "its $49 of $128, less 20%");
            let map = concert.seat_map().await.unwrap();
            let row = |index: usize| &map.sections[0].rows[index].seats[2];
            assert_eq!(
                (row(0).status, row(1).status),
                (Some(SeatStatus::Sold), Some(SeatStatus::Available))
            );
            assert!(order.refund().await.unwrap_err().is_tickets_used());
            let again = reserved.hold_seats([b3.id]).for_user(&jess).await.unwrap();
            assert_eq!(labels(&again).await, [b3.label]);
            assert!(
                reserved
                    .hold_seats([a3.id])
                    .await
                    .unwrap_err()
                    .is_seat_taken()
            );
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_payment_takes_its_seats_back_unless_someone_has_held_them() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess, abigail) = (
                user("Taylor").await,
                user("Jess").await,
                user("Abigail").await,
            );
            let (_concert, reserved, stalls) = common::seated(1, 4).await;
            let (a3, a4) = (seat(&stalls, "A", "3").await, seat(&stalls, "A", "4").await);

            let hold = reserved
                .hold_seats([a3.id])
                .for_user(&taylor)
                .await
                .unwrap();
            let checkout = hold.checkout().await.unwrap();
            run_out(hold.id).await;
            assert_eq!(Tickets::sweep().await.unwrap().expired_holds, 1);
            assert!(labels(&hold).await.is_empty());
            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            let tickets = order.tickets().get().await.unwrap();
            assert_eq!(tickets[0].seat_label, Some(a3.label.clone()));
            assert_eq!(labels(&hold).await, std::slice::from_ref(&a3.label));

            let hold = reserved.hold_seats([a4.id]).for_user(&jess).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            run_out(hold.id).await;
            Tickets::sweep().await.unwrap();
            let theirs = reserved
                .hold_seats([a4.id])
                .for_user(&abigail)
                .await
                .unwrap();
            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refund_reason.as_deref()),
                (OrderStatus::Refunded, Some("payment_after_expiry"))
            );
            assert_eq!(labels(&theirs).await, [a4.label]);
            assert_eq!(
                (fresh(&reserved).await.sold, fresh(&reserved).await.held),
                (1, 1)
            );
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seats_that_come_back_are_offered_to_the_waitlist_as_the_best_left() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess) = (user("Taylor").await, user("Jess").await);
            let (_concert, reserved, _stalls) = common::seated(1, 3).await;
            let hold = reserved.hold(3).for_user(&taylor).await.unwrap();
            reserved.waitlist().join(&jess).quantity(2).await.unwrap();
            hold.release().await.unwrap();
            let offer = jess.holds().await.unwrap();
            assert_eq!(offer.len(), 1);
            assert_eq!(
                labels(&offer[0]).await,
                ["Stalls, row A, seat 1", "Stalls, row A, seat 2"]
            );
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_of_a_ticket_type_loaded_before_it_had_seats_takes_none() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hall = Venue::create().name("Town Hall").await.unwrap();
            let stalls = hall.sections().create().name("Stalls").await.unwrap();
            stalls.add_row("A", 1..=4).await.unwrap();
            assert_eq!(ga.add_seats(&stalls).await.unwrap(), 4);
            let stale = ga.hold(1).await.unwrap_err();
            assert!(stale.to_string().contains("load it again"), "{stale}");
            let seated = fresh(&ga).await;
            assert_eq!(seated.capacity, 4);
            let hold = seated.hold(1).await.unwrap();
            assert_eq!(labels(&hold).await.len(), 1);
            assert_eq!(consistent(&seated).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_room_draws_places_before_the_sale_and_lets_buyers_in_by_batches_in_line_order() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, _ga) = concert(100).await;
            let opens_at = hours(1);
            concert
                .waiting_room()
                .create()
                .opens_at(opens_at)
                .admit(5)
                .await
                .unwrap();
            let mut early = Vec::new();
            for i in 0..12 {
                let buyer = user(&format!("Early{i}")).await;
                let joined = concert.waiting_room().join(&buyer).await.unwrap();
                assert!(
                    matches!(joined, Admission::Early { opens_at: at } if at.as_second() == opens_at.as_second()),
                    "{joined:?}"
                );
                early.push(buyer);
            }
            assert_eq!(
                concert.waiting_room().join(&early[0]).await.unwrap(),
                concert.waiting_room().admission(&early[0]).await.unwrap().unwrap(),
                "joining twice keeps the place"
            );

            common::open_sale(&concert).await;
            let (late, later) = (user("Late").await, user("Later").await);
            assert!(matches!(
                concert.waiting_room().join(&late).await.unwrap(),
                Admission::Waiting { position: 13, .. }
            ));
            assert!(matches!(
                concert.waiting_room().join(&later).await.unwrap(),
                Admission::Waiting { position: 14, .. }
            ));
            let mut places = Vec::new();
            for buyer in &early {
                places.push(common::position(&concert, buyer).await);
            }
            let mut sorted = places.clone();
            sorted.sort_unstable();
            assert_eq!(sorted, (1..=12).collect::<Vec<u64>>(), "one place each");
            assert_ne!(places, sorted, "the places were drawn, not first come");

            // Each turn lets the next five in, in line order, and the next turn waits its time...
            assert_eq!(WaitingRoom::admit().await.unwrap(), 5);
            assert_eq!(WaitingRoom::admit().await.unwrap(), 0);
            for (buyer, place) in early.iter().zip(&places) {
                let admission = concert.waiting_room().admission(buyer).await.unwrap().unwrap();
                match admission {
                    Admission::Admitted { quantity, .. } => assert!(*place <= 5 && quantity == 4),
                    Admission::Waiting { position, .. } => assert_eq!(position, place - 5),
                    other => panic!("{other:?}"),
                }
            }
            let (Admission::Waiting { expected_at: sixth, .. }, Admission::Waiting { expected_at: last, .. }) = (
                concert.waiting_room().admission(&early[places.iter().position(|p| *p == 6).unwrap()]).await.unwrap().unwrap(),
                concert.waiting_room().admission(&later).await.unwrap().unwrap(),
            ) else {
                panic!("still waiting");
            };
            assert!(last.as_second() - sixth.as_second() >= 10, "two turns later");

            common::next_turn(&concert).await;
            assert_eq!(WaitingRoom::admit().await.unwrap(), 5);
            common::next_turn(&concert).await;
            assert_eq!(WaitingRoom::admit().await.unwrap(), 4);
            assert!(matches!(
                concert.waiting_room().admission(&later).await.unwrap(),
                Some(Admission::Admitted { .. })
            ));
            common::next_turn(&concert).await;
            assert_eq!(WaitingRoom::admit().await.unwrap(), 0, "nobody is left waiting");
            let room = db::table("ticketing_waiting_rooms")
                .filter(col("event_id").eq(concert.id));
            assert_eq!(room.clone().value::<i64>("batches").await.unwrap(), Some(3));
            assert_eq!(room.value::<i64>("admitted").await.unwrap(), Some(14));
            assert_eq!(outbox("WaitingRoomAdmitted").await, 14);

            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<WaitingRoomAdmitted>(|admitted| {
                admitted.user_id == later.id && admitted.quantity == 4
            });
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn holds_of_a_sale_with_a_waiting_room_need_the_buyers_own_admission_standing_or_seated() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, reserved, stalls) = common::seated(2, 10).await;
            let ga = concert
                .ticket_types()
                .create()
                .name("General admission")
                .capacity(3)
                .price(usd(4900))
                .await
                .unwrap();
            concert.waiting_room().create().await.unwrap();
            let (taylor, abigail) = (user("Taylor").await, user("Abigail").await);
            let a1 = seat(&stalls, "A", "1").await;
            let a1 = EventSeat::query()
                .filter(EventSeat::seat_id.eq(a1.id))
                .first()
                .await
                .unwrap()
                .unwrap();

            // Without an admission, no hold, standing or seated, a buyer's or a guest's...
            let required = ga.hold(1).for_user(&taylor).await.unwrap_err();
            assert!(required.is_admission_required() && !required.is_invalid_admission());
            assert!(matches!(
                refused(ga.hold(1).await),
                Error::AdmissionRequired { event } if event == "Rust Fest"
            ));
            assert!(matches!(
                refused(reserved.hold(1).for_user(&taylor).await),
                Error::AdmissionRequired { .. }
            ));
            assert!(matches!(
                refused(reserved.hold_seats([a1.id]).for_user(&taylor).await),
                Error::AdmissionRequired { .. }
            ));

            assert!(matches!(
                concert.waiting_room().join(&taylor).await.unwrap(),
                Admission::Waiting { position: 1, .. }
            ));
            concert.waiting_room().join(&abigail).await.unwrap();
            assert_eq!(WaitingRoom::admit().await.unwrap(), 2);
            let token = common::token(&concert, &taylor).await;

            // Up to its quantity, of any of the event's types, and a hold that ends gives back...
            let first = ga
                .hold(2)
                .for_user(&taylor)
                .admission(&token)
                .await
                .unwrap();
            assert!(first.admission_id.is_some());
            let chosen = reserved
                .hold_seats([a1.id])
                .for_user(&taylor)
                .admission(&token)
                .await
                .unwrap();
            assert_eq!(labels(&chosen).await, ["Stalls, row A, seat 1"]);
            let used_up = reserved.hold(2).for_user(&taylor).admission(&token).await;
            assert_eq!(
                refused(used_up),
                Error::AdmissionUsedUp {
                    quantity: 4,
                    used: 3
                }
            );
            assert_eq!(fresh(&reserved).await.held, 1, "the refusal took no seat");
            let last = ga
                .hold(1)
                .for_user(&taylor)
                .admission(&token)
                .await
                .unwrap();
            first.release().await.unwrap();
            let pair = reserved
                .hold(2)
                .for_user(&taylor)
                .admission(&token)
                .await
                .unwrap();
            assert_eq!(labels(&pair).await.len(), 2);

            // Another buyer's, a guest's, a forged and another event's use of it are refused...
            let invalid = |error: Error| matches!(error, Error::InvalidAdmission { .. });
            assert!(invalid(refused(
                ga.hold(1).for_user(&abigail).admission(&token).await
            )));
            assert!(invalid(refused(ga.hold(1).admission(&token).await)));
            let forged = token.replacen("A1.", "A1.9", 1);
            assert!(invalid(refused(
                ga.hold(1).for_user(&taylor).admission(forged).await
            )));
            assert!(invalid(refused(
                ga.hold(1).for_user(&taylor).admission("A1.1.1.1.00").await
            )));
            let (other, other_ga) = common::concert(10).await;
            other.waiting_room().create().await.unwrap();
            other.waiting_room().join(&taylor).await.unwrap();
            WaitingRoom::admit().await.unwrap();
            let elsewhere = common::token(&other, &taylor).await;
            assert!(matches!(
                refused(ga.hold(1).for_user(&taylor).admission(&elsewhere).await),
                Error::InvalidAdmission { message } if message.contains("another event")
            ));
            let _hold = other_ga
                .hold(1)
                .for_user(&taylor)
                .admission(&elsewhere)
                .await
                .unwrap();

            // An admission runs out by the database's clock, and joining again goes to the back...
            common::run_out_admission(&concert, &taylor).await;
            let expired = ga.hold(1).for_user(&taylor).admission(&token).await;
            assert!(
                refused(expired)
                    .to_string()
                    .contains("join the waiting room again")
            );
            assert_eq!(
                concert.waiting_room().admission(&taylor).await.unwrap(),
                Some(Admission::Expired)
            );
            assert!(matches!(
                concert.waiting_room().join(&taylor).await.unwrap(),
                Admission::Waiting { position: 1, .. }
            ));
            assert!(invalid(refused(
                ga.hold(1).for_user(&taylor).admission(&token).await
            )));
            let abigails = common::token(&concert, &abigail).await;
            assert!(concert.waiting_room().leave(&abigail).await.unwrap());
            assert!(invalid(refused(
                ga.hold(1).for_user(&abigail).admission(&abigails).await
            )));
            assert_eq!(
                concert.waiting_room().admission(&abigail).await.unwrap(),
                None
            );

            // Joining the waitlist needs the buyer's live admission too, so nobody skips the line
            // through it...
            let join = async |token: Option<&str>| {
                let join = ga.waitlist().join(&abigail).quantity(2);
                match token {
                    Some(token) => join.admission(token).await,
                    None => join.await,
                }
            };
            assert!(matches!(
                refused(join(None).await),
                Error::AdmissionRequired { .. }
            ));
            let admitted = async || {
                concert.waiting_room().join(&abigail).await.unwrap();
                common::next_turn(&concert).await;
                WaitingRoom::admit().await.unwrap();
                common::token(&concert, &abigail).await
            };
            let abigails = admitted().await;
            assert!(invalid(refused(join(Some(&token)).await)));
            common::run_out_admission(&concert, &abigail).await;
            assert!(matches!(
                refused(join(Some(&abigails)).await),
                Error::AdmissionExpired { .. }
            ));

            // ...though its offers need none, and once the room closes, no hold does...
            let abigails = admitted().await;
            let entry = join(Some(&abigails)).await.unwrap();
            assert_eq!(entry.status, WaitlistStatus::Offered, "stock was there");
            last.release().await.unwrap();
            assert!(concert.waiting_room().close().await.unwrap());
            assert!(!concert.waiting_room().close().await.unwrap());
            let _hold = ga
                .hold(1)
                .for_user(&taylor)
                .admission(&token)
                .await
                .unwrap();
            assert!(invalid(refused(
                ga.hold(1).for_user(&taylor).admission("forged").await
            )));
            assert_eq!(consistent(&fresh(&ga).await).await.unwrap(), Ok(()));
            assert_eq!(consistent(&fresh(&reserved).await).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_room_is_set_up_once_per_event_changed_in_place_and_refused_when_it_cant_work() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, _ga) = concert(10).await;
            let taylor = user("Taylor").await;
            assert!(matches!(
                refused(concert.waiting_room().join(&taylor).await),
                Error::NoWaitingRoom { .. }
            ));
            assert_eq!(
                concert.waiting_room().admission(&taylor).await.unwrap(),
                None
            );
            assert!(!concert.waiting_room().leave(&taylor).await.unwrap());

            let room = db::table("ticketing_waiting_rooms").filter(col("event_id").eq(concert.id));
            let settings = async || {
                let row = room.clone();
                (
                    row.clone().value::<i64>("admit").await.unwrap().unwrap(),
                    row.clone().value::<i64>("every_ms").await.unwrap().unwrap(),
                    row.clone()
                        .value::<i64>("lasts_seconds")
                        .await
                        .unwrap()
                        .unwrap(),
                    row.value::<i64>("max_per_admission")
                        .await
                        .unwrap()
                        .unwrap(),
                )
            };
            concert.waiting_room().create().await.unwrap();
            assert_eq!(settings().await, (100, 10_000, 600, 4));
            assert!(
                matches!(
                    concert.waiting_room().join(&taylor).await.unwrap(),
                    Admission::Waiting { position: 1, .. }
                ),
                "it opens now unless it says"
            );
            concert
                .waiting_room()
                .create()
                .admit(500)
                .every(30.seconds())
                .admission_lasts(15.minutes())
                .max_per_admission(2)
                .await
                .unwrap();
            assert_eq!(settings().await, (500, 30_000, 900, 2));
            concert.waiting_room().create().admit(1000).await.unwrap();
            assert_eq!(
                settings().await,
                (1000, 30_000, 900, 2),
                "only what it names changes"
            );
            assert_eq!(room.clone().count().await.unwrap(), 1);

            let limited = Event::create()
                .name("Limited")
                .max_per_user(6)
                .await
                .unwrap();
            limited.waiting_room().create().await.unwrap();
            assert_eq!(
                db::table("ticketing_waiting_rooms")
                    .filter(col("event_id").eq(limited.id))
                    .value::<i64>("max_per_admission")
                    .await
                    .unwrap(),
                Some(6),
                "the event's limit per user"
            );

            for wrong in [
                concert.waiting_room().create().admit(0).await,
                concert.waiting_room().create().every(0.seconds()).await,
                concert
                    .waiting_room()
                    .create()
                    .admission_lasts(0.seconds())
                    .await,
                concert.waiting_room().create().max_per_admission(0).await,
            ] {
                assert!(wrong.unwrap_err().is_invalid_waiting_room());
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admissions_tickets_come_back_when_a_hold_runs_out_and_count_again_when_it_is_paid_late()
{
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            concert
                .waiting_room()
                .create()
                .max_per_admission(2)
                .await
                .unwrap();
            let taylor = user("Taylor").await;
            concert.waiting_room().join(&taylor).await.unwrap();
            WaitingRoom::admit().await.unwrap();
            let token = common::token(&concert, &taylor).await;
            let used = async || {
                db::table("ticketing_waiting_room_entries")
                    .filter(col("user_id").eq(taylor.id))
                    .value::<i64>("used")
                    .await
                    .unwrap()
            };

            let hold = ga
                .hold(2)
                .for_user(&taylor)
                .admission(&token)
                .await
                .unwrap();
            let checkout = hold.checkout().await.unwrap();
            assert_eq!(used().await, Some(2));
            run_out(hold.id).await;
            Tickets::sweep().await.unwrap();
            assert_eq!(used().await, Some(0), "the hold ran out unpaid");

            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            assert_eq!(
                Order::find_or_fail(checkout.order.id).await.unwrap().status,
                OrderStatus::Paid
            );
            assert_eq!(used().await, Some(2), "paid late, it counts again");
            assert_eq!(
                refused(ga.hold(1).for_user(&taylor).admission(&token).await),
                Error::AdmissionUsedUp {
                    quantity: 2,
                    used: 2
                }
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_holds_every_ticket_type_in_it_or_none_and_is_refunded_a_bundle_at_a_time() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, weekend, [saturday, sunday, parking]) = common::weekend(10, 3).await;
            let (taylor, abigail) = (user("Taylor").await, user("Abigail").await);
            let stock = async |ticket_type: &TicketType| {
                let ticket_type = fresh(ticket_type).await;
                (ticket_type.held, ticket_type.sold)
            };

            // Two weekends are a hold of each ticket type, made together, each part priced at
            // its share of the bundle's price, by what it costs alone...
            let hold = weekend.hold(2).for_user(&taylor).await.unwrap();
            let parts = hold.parts().await.unwrap();
            let held: Vec<_> = parts
                .iter()
                .map(|part| (part.ticket_type_id, part.quantity, part.subtotal.amount))
                .collect();
            assert_eq!(
                held,
                [
                    (saturday.id, 2, 11_450),
                    (sunday.id, 2, 11_450),
                    (parking.id, 2, 2_900)
                ]
            );
            assert!(parts.iter().all(|part| part.bundle_id == Some(weekend.id)
                && part.bundle_quantity == Some(2)
                && part.bundle_hold_id == Some(hold.id)));
            assert_eq!(taylor.holds().await.unwrap().len(), 1, "listed once");
            assert_eq!(outbox("TicketsHeld").await, 3);

            // ...or none of them, refused as the one that ran out would be...
            assert_eq!(
                refused(weekend.hold(2).for_user(&abigail).await),
                Error::SoldOut {
                    ticket_type: "Parking".into(),
                    requested: 2,
                    available: 1
                }
            );
            for ticket_type in [&saturday, &sunday, &parking] {
                assert_eq!(stock(ticket_type).await, (2, 0));
            }
            let counted: Option<i64> = db::table("ticketing_event_purchases")
                .filter(col("user_id").eq(abigail.id))
                .value("quantity")
                .await
                .unwrap();
            assert_eq!(counted.unwrap_or(0), 0, "the refusal counted nothing");

            // Checkout charges the bundle's price, and each ticket costs its share...
            let (order, tickets, _) = bought(&cluster, &hold).await;
            assert_eq!(
                (order.quantity, order.bundle_id, order.total),
                (6, Some(weekend.id), usd(25_800))
            );
            let issued: Vec<_> = tickets
                .iter()
                .map(|ticket| {
                    (
                        ticket.ticket_type_id,
                        ticket.price.amount,
                        ticket.bundle_number,
                    )
                })
                .collect();
            assert_eq!(
                issued,
                [
                    (saturday.id, 5_725, Some(1)),
                    (saturday.id, 5_725, Some(2)),
                    (sunday.id, 5_725, Some(1)),
                    (sunday.id, 5_725, Some(2)),
                    (parking.id, 1_450, Some(1)),
                    (parking.id, 1_450, Some(2)),
                ]
            );
            for ticket_type in [&saturday, &sunday, &parking] {
                assert_eq!(stock(ticket_type).await, (0, 2));
            }

            // A ticket of a bundle is refunded with the rest of its bundle, at what it cost...
            let refund = tickets[4].refund().await.unwrap();
            assert_eq!((refund.amount, refund.quantity), (usd(12_900), 3));
            let voided: Vec<i64> = refund
                .tickets()
                .order_by(Ticket::number)
                .pluck(Ticket::number)
                .await
                .unwrap();
            assert_eq!(voided, [1, 3, 5]);
            for ticket_type in [&saturday, &sunday, &parking] {
                assert_eq!(stock(ticket_type).await, (0, 1));
            }
            assert_eq!(
                Order::find_or_fail(order.id).await.unwrap().status,
                OrderStatus::Paid
            );
            assert!(matches!(
                refused(order.refund().tickets(&tickets[..1]).await),
                Error::TicketVoid { .. }
            ));

            // ...and the last bundle refunds the order...
            let refund = order.refund().tickets(&tickets[1..2]).await.unwrap();
            assert_eq!((refund.amount, refund.quantity), (usd(12_900), 3));
            assert_eq!(
                Order::find_or_fail(order.id).await.unwrap().status,
                OrderStatus::Refunded
            );
            for ticket_type in [&saturday, &sunday, &parking] {
                assert_eq!(stock(ticket_type).await, (0, 0));
                assert_eq!(consistent(&fresh(ticket_type).await).await.unwrap(), Ok(()));
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_is_made_of_its_events_ticket_types_and_refused_when_it_cant_be_held() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, weekend, [saturday, _sunday, parking]) = common::weekend(10, 3).await;
            let invalid = |error: Error, says: &str| {
                matches!(&error, Error::InvalidBundle { bundle, message } if bundle == "Weekend" && message.contains(says))
                    || panic!("{error:?}")
            };

            // Putting a ticket type in again changes how many each bundle has...
            weekend.add(&parking).quantity(2).await.unwrap();
            let contents: Vec<_> = weekend
                .ticket_types()
                .joined()
                .get()
                .await
                .unwrap()
                .into_iter()
                .map(|ticket_type| (ticket_type.name.clone(), ticket_type.join.quantity))
                .collect();
            assert_eq!(
                contents,
                [
                    ("Saturday".to_owned(), 1),
                    ("Sunday".to_owned(), 1),
                    ("Parking".to_owned(), 2)
                ]
            );
            assert_eq!(
                refused(weekend.hold(2).await),
                Error::SoldOut {
                    ticket_type: "Parking".into(),
                    requested: 4,
                    available: 3
                }
            );

            let (_other, theirs) = common::concert(10).await;
            assert!(invalid(refused(weekend.add(&theirs).await), "another event's"));
            assert!(invalid(
                refused(weekend.add(&saturday).quantity(0).await),
                "at least one"
            ));
            let programme = concert
                .ticket_types()
                .create()
                .name("Programme")
                .capacity(10)
                .price(Money::of_minor(500, "EUR").unwrap())
                .await
                .unwrap();
            assert!(invalid(refused(weekend.add(&programme).await), "one currency"));
            let empty = concert
                .bundles()
                .create()
                .name("Weekend")
                .price(usd(100))
                .await
                .unwrap();
            assert!(invalid(
                refused(empty.hold(1).await),
                "no ticket types"
            ));
            assert_eq!(
                refused(weekend.hold(0).await),
                Error::InvalidQuantity { quantity: 0 }
            );
            let refusal = empty.hold(1).await.unwrap_err();
            assert!(refusal.is_invalid_bundle());
            assert_eq!(fresh(&saturday).await.held, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundles_parts_keep_every_limit_and_end_or_are_paid_together() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (mut concert, weekend, [saturday, mut sunday, parking]) =
                common::weekend(10, 1).await;
            let (taylor, abigail) = (user("Taylor").await, user("Abigail").await);
            update!(sunday {
                max_per_user: Some(1)
            })
            .await
            .unwrap();
            let counted = async |user: &common::User, table: &str| {
                db::table(table)
                    .filter(col("user_id").eq(user.id))
                    .sum::<i64>("quantity")
                    .await
                    .unwrap()
                    .unwrap_or(0)
            };

            // A part past its limit refuses the hold, and the others count nothing...
            assert_eq!(
                refused(weekend.hold(2).for_user(&taylor).await),
                Error::UserLimitExceeded {
                    ticket_type: "Sunday".into(),
                    max: 1,
                    already: 0
                }
            );
            assert_eq!(counted(&taylor, "ticketing_purchases").await, 0);
            assert_eq!(fresh(&saturday).await.held, 0);
            // ...and the event's limit counts every part...
            update!(concert {
                max_per_user: Some(2)
            })
            .await
            .unwrap();
            assert!(matches!(
                refused(weekend.hold(1).for_user(&taylor).await),
                Error::EventLimitExceeded {
                    max: 2,
                    already: 2,
                    ..
                }
            ));
            assert_eq!(counted(&taylor, "ticketing_event_purchases").await, 0);
            update!(concert {
                max_per_user: None::<i64>
            })
            .await
            .unwrap();

            // Released, every part's stock comes back, and its waitlist is offered it...
            let hold = weekend.hold(1).for_user(&taylor).await.unwrap();
            assert_eq!(counted(&taylor, "ticketing_event_purchases").await, 3);
            let entry = parking.waitlist().join(&abigail).await.unwrap();
            assert_eq!(entry.status, WaitlistStatus::Waiting);
            hold.release().await.unwrap();
            assert_eq!(outbox("HoldReleased").await, 3);
            assert_eq!(counted(&taylor, "ticketing_event_purchases").await, 0);
            let entry = entry.fresh().await.unwrap().unwrap();
            assert_eq!(entry.status, WaitlistStatus::Offered);
            assert_eq!(
                (fresh(&saturday).await.held, fresh(&sunday).await.held),
                (0, 0)
            );
            entry
                .hold()
                .await
                .unwrap()
                .unwrap()
                .release()
                .await
                .unwrap();

            // Run out, the sweeper ends every part, once, when the first's time is up...
            let hold = weekend.hold(1).for_user(&taylor).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            run_out(hold.parts().await.unwrap()[1].id).await;
            assert_eq!(Tickets::sweep().await.unwrap().expired_holds, 0);
            run_out(hold.id).await;
            assert_eq!(Tickets::sweep().await.unwrap().expired_holds, 1);
            assert_eq!(outbox("HoldExpired").await, 3);
            let parts = hold.parts().await.unwrap();
            assert!(parts.iter().all(|part| part.status == HoldStatus::Expired));
            assert!(Hold::find_active(parts[1].id).await.unwrap().is_none());

            // ...and a payment after takes every part's stock again while it's there...
            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(order.tickets().count().await.unwrap(), 3);
            for ticket_type in [&saturday, &sunday, &parking] {
                assert_eq!(fresh(ticket_type).await.sold, 1);
            }
            order.refund().await.unwrap();

            // ...or none of it, refunded, when one part's has gone since...
            let hold = weekend.hold(1).for_user(&taylor).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            run_out(hold.id).await;
            Tickets::sweep().await.unwrap();
            let _parked = parking.hold(1).await.unwrap();
            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Refunded);
            assert_eq!(
                (fresh(&saturday).await.sold, fresh(&sunday).await.sold),
                (0, 0),
                "the days it could have had stayed on sale"
            );
            for ticket_type in [&saturday, &sunday, &parking] {
                assert_eq!(consistent(&fresh(ticket_type).await).await.unwrap(), Ok(()));
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_with_seats_gets_the_best_side_by_side_and_behind_a_waiting_room_an_admission() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, reserved, _stalls) = common::seated(2, 10).await;
            let dinner = concert
                .ticket_types()
                .create()
                .name("Dinner")
                .capacity(20)
                .price(usd(3000))
                .await
                .unwrap();
            let night = concert
                .bundles()
                .create()
                .name("Dinner and a show")
                .price(usd(6900))
                .await
                .unwrap();
            night.add(&reserved).await.unwrap();
            night.add(&dinner).await.unwrap();
            let (taylor, abigail) = (user("Taylor").await, user("Abigail").await);

            // Its seats are the best left side by side, and cost its price, whatever their own...
            let hold = night.hold(2).for_user(&taylor).await.unwrap();
            assert_eq!(
                labels(&hold).await,
                ["Stalls, row A, seat 5", "Stalls, row A, seat 6"]
            );
            let (_order, tickets, _) = bought(&cluster, &hold).await;
            let issued: Vec<_> = tickets
                .iter()
                .map(|ticket| (ticket.seat_label.as_deref(), ticket.price.amount))
                .collect();
            assert_eq!(
                issued,
                [
                    (Some("Stalls, row A, seat 5"), 4_280),
                    (Some("Stalls, row A, seat 6"), 4_280),
                    (None, 2_620),
                    (None, 2_620),
                ]
            );

            // Behind a waiting room, a hold of it needs an admission, which counts all of it...
            concert
                .waiting_room()
                .create()
                .max_per_admission(4)
                .await
                .unwrap();
            assert!(matches!(
                refused(night.hold(1).for_user(&abigail).await),
                Error::AdmissionRequired { .. }
            ));
            concert.waiting_room().join(&abigail).await.unwrap();
            WaitingRoom::admit().await.unwrap();
            let token = common::token(&concert, &abigail).await;
            let hold = night
                .hold(2)
                .for_user(&abigail)
                .admission(&token)
                .await
                .unwrap();
            assert_eq!(
                refused(night.hold(1).for_user(&abigail).admission(&token).await),
                Error::AdmissionUsedUp {
                    quantity: 4,
                    used: 4
                }
            );
            assert_eq!(
                (fresh(&reserved).await.held, fresh(&dinner).await.held),
                (2, 2)
            );
            hold.release().await.unwrap();
            let used: Option<i64> = db::table("ticketing_waiting_room_entries")
                .filter(col("user_id").eq(abigail.id))
                .value("used")
                .await
                .unwrap();
            assert_eq!(used, Some(0));
            assert_eq!(consistent(&fresh(&reserved).await).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_room_catching_up_on_its_turns_takes_none_once_nobody_waits() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, _ga) = concert(10).await;
            concert
                .waiting_room()
                .create()
                .admit(2)
                .every(10.milliseconds())
                .await
                .unwrap();
            for name in ["Taylor", "Abigail", "Jess"] {
                concert
                    .waiting_room()
                    .join(&user(name).await)
                    .await
                    .unwrap();
            }
            // Half a second behind, it catches up on about 50 turns, but only two let anyone in...
            let behind = laravel::now().minus(500.milliseconds()).timestamp();
            let room = db::table("ticketing_waiting_rooms").filter(col("event_id").eq(concert.id));
            room.clone()
                .update(values! { next_batch_at: behind })
                .await
                .unwrap();
            assert_eq!(WaitingRoom::admit().await.unwrap(), 3);
            assert_eq!(room.value::<i64>("batches").await.unwrap(), Some(2));
        })
        .await;
}

/// The body signed as Stripe signs a webhook it sends now.
fn signed_now(body: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    sign_stripe_webhook(body.as_bytes(), WEBHOOK_SECRET, now)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_session_the_package_didnt_open_pays_and_releases_nothing() {
    let cluster = one().await;
    let app = cluster.app();
    let orders = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            // Stripe refused their sessions, as it refuses an address it doesn't take, so neither
            // order has one...
            cluster.gateway.fail(true);
            let mut orders = Vec::new();
            for _ in 0..2 {
                let hold = ga.hold(2).await.unwrap();
                assert!(hold.checkout().await.unwrap_err().is_gateway());
                orders.push(
                    Order::first_where(Order::hold_id.eq(hold.id))
                        .await
                        .unwrap()
                        .unwrap(),
                );
            }
            cluster.gateway.fail(false);
            orders
        })
        .await;
    // A Payment Link of the same Stripe account takes `client_reference_id` from its URL, so a
    // buyer pays $1 naming the first order, or lets such a session expire; an account connected
    // to the platform opens sessions with any metadata, naming the second...
    let session = |id: &str, order: i64, metadata: serde_json::Value| {
        json!({
            "id": id, "client_reference_id": order.to_string(), "payment_intent": format!("pi_{id}"),
            "payment_status": "paid", "amount_total": 100, "currency": "usd", "metadata": metadata,
        })
    };
    let events = [
        json!({
            "id": "evt_link_paid", "type": "checkout.session.completed",
            "data": { "object": session("cs_link_paid", orders[0].id, json!({})) },
        }),
        json!({
            "id": "evt_link_expired", "type": "checkout.session.expired",
            "data": { "object": session("cs_link_expired", orders[0].id, json!({})) },
        }),
        json!({
            "id": "evt_connected", "type": "checkout.session.completed", "account": "acct_mallory",
            "data": { "object": session(
                "cs_connected",
                orders[1].id,
                json!({ "ticketing_order_id": orders[1].id.to_string() }),
            ) },
        }),
        // ...and a refund of another integration's charge would wait for its order forever.
        json!({
            "id": "evt_their_refund", "type": "charge.refunded",
            "data": { "object": {
                "id": "ch_theirs", "payment_intent": "pi_theirs", "amount_refunded": 100,
                "currency": "usd", "metadata": {},
            } },
        }),
    ];
    for event in events {
        let body = event.to_string();
        app.post("/stripe/webhook")
            .header("content-type", "application/json")
            .header("stripe-signature", signed_now(&body))
            .body(body)
            .await
            .assert_ok()
            .assert_see("Ignored");
    }
    cluster
        .on(0, async || {
            for order in &orders {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(
                    (order.status, order.gateway_session_id.as_deref()),
                    (OrderStatus::Pending, None)
                );
                assert_eq!(order.tickets().count().await.unwrap(), 0);
                let hold = HoldRecord::find_or_fail(order.hold_id).await.unwrap();
                assert_eq!(hold.status, HoldStatus::Active);
            }
        })
        .await;
}

/// A form a request sent, by field.
fn form(request: &laravel::http::client::Request) -> std::collections::HashMap<String, String> {
    String::from_utf8_lossy(request.body())
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (decoded(key), decoded(value)))
        .collect()
}

/// `text` without its form encoding.
fn decoded(text: &str) -> String {
    let bytes = text.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok());
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(byte) if bytes[at] == b'%' => {
                out.push(byte);
                at += 3;
            }
            _ => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A Checkout Session form's line items: each one's name, quantity and unit amount.
fn items(form: &std::collections::HashMap<String, String>) -> Vec<(String, i64, i64)> {
    (0..)
        .map_while(|n| {
            let field = |key: &str| form.get(&format!("line_items[{n}]{key}"));
            Some((
                field("[price_data][product_data][name]")?.clone(),
                field("[quantity]")?.parse().ok()?,
                field("[price_data][unit_amount]")?.parse().ok()?,
            ))
        })
        .collect()
}

/// What a Checkout Session form's line items charge together.
fn charged(form: &std::collections::HashMap<String, String>) -> i64 {
    items(form)
        .iter()
        .map(|(_, quantity, unit)| quantity * unit)
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stripe_charges_exactly_the_orders_total_and_closes_the_session_with_its_hold() {
    let cluster = one().await;
    let stripe = with_stripe(&cluster, "testing");
    stripe
        .scope(async || {
            // A seat at $79 and one at $49.99, and a bundle of three at $100: neither total is a
            // whole number of cents per ticket...
            let (concert, reserved, stalls) = priced_hall().await;
            let (a3, b1) = (seat(&stalls, "A", "3").await, seat(&stalls, "B", "1").await);
            db::table("ticketing_event_seats")
                .filter(col("seat_id").eq(b1.id))
                .update(values! { price: 4999 })
                .await
                .unwrap();
            let seats = reserved.hold_seats([a3.id, b1.id]).await.unwrap();
            let mut days = Vec::new();
            for name in ["Saturday", "Sunday", "Parking"] {
                let day = concert
                    .ticket_types()
                    .create()
                    .name(name)
                    .capacity(10)
                    .price(usd(4000))
                    .await
                    .unwrap();
                days.push(day);
            }
            let weekend = concert
                .bundles()
                .create()
                .name("Weekend")
                .price(usd(10000))
                .await
                .unwrap();
            for day in &days {
                weekend.add(day).await.unwrap();
            }
            let bundle = weekend.hold(1).await.unwrap();
            // Yen have no smaller unit, so Stripe takes ¥5,000 as 5000...
            let yen = concert
                .ticket_types()
                .create()
                .name("Tokyo")
                .capacity(10)
                .price(Money::of_minor(5000, "JPY").unwrap())
                .await
                .unwrap();
            let tokyo = yen.hold(2).await.unwrap();
            // ...and krónur, whole by ISO 4217, in hundredths, 5,000 ISK as 500000...
            let krona = concert
                .ticket_types()
                .create()
                .name("Reykjavík")
                .capacity(10)
                .price(Money::of(5000, "ISK").unwrap())
                .await
                .unwrap();
            let reykjavik = krona.hold(2).await.unwrap();
            // ...while Iraqi dinars, in thousandths by ISO 4217, go in hundredths, so 5.125 IQD is
            // no unit price Stripe takes, and two are one line of 10.25...
            let dinar = concert
                .ticket_types()
                .create()
                .name("Baghdad")
                .capacity(10)
                .price(Money::of("5.125", "IQD").unwrap())
                .await
                .unwrap();
            let baghdad = dinar.hold(2).await.unwrap();
            // ...and a ticket at 5.125 KWD with a fee of 0.005 KWD, neither an amount Stripe
            // takes, though together they're one, go as one line of the total.
            let kuwait = Event::create().name("Kuwait").await.unwrap();
            let fils = (kuwait.ticket_types().create().name("Kuwait City"))
                .capacity(10)
                .price(Money::of("5.125", "KWD").unwrap())
                .await
                .unwrap();
            (kuwait.fees().create().name("Booking fee"))
                .amount(Money::of("0.005", "KWD").unwrap())
                .per_order(true)
                .await
                .unwrap();
            let kuwait_city = fils.hold(1).await.unwrap();

            let opened = std::sync::atomic::AtomicUsize::new(0);
            let http = client::fake().with(
                "api.stripe.com/v1/checkout/sessions",
                move |_: &client::Request| {
                    let n = opened.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    json!({ "id": format!("cs_{n}"), "url": format!("https://checkout.stripe.com/c/pay/cs_{n}") })
                },
            );
            let sent = || form(http.sent().last().unwrap());
            let mut forms = Vec::new();
            for (hold, total) in [
                (&seats, usd(12_899)),
                (&bundle, usd(10_000)),
                (&tokyo, Money::of_minor(10_000, "JPY").unwrap()),
                (&reykjavik, Money::of(10_000, "ISK").unwrap()),
                (&baghdad, Money::of("10.250", "IQD").unwrap()),
                (&kuwait_city, Money::of("5.130", "KWD").unwrap()),
            ] {
                let order = hold.checkout().await.unwrap().order;
                assert_eq!(order.total, total);
                let form = sent();
                forms.push(form.clone());
                let field = |name: &str| form[name].parse::<i64>().unwrap();
                assert_eq!(charged(&form), total.to_stripe_amount().unwrap(), "{form:?}");
                assert_eq!(
                    form["line_items[0][price_data][currency]"],
                    total.stripe_currency()
                );
                // A hold of ten minutes is shorter than Stripe allows, so its session closes 40
                // minutes after its order was made, leaving ten for a retry...
                assert_eq!(field("expires_at"), order.created_at.as_second() + 40 * 60);
            }
            let line = |form: &std::collections::HashMap<String, String>| {
                (
                    form["line_items[0][quantity]"].clone(),
                    form["line_items[0][price_data][unit_amount]"].clone(),
                )
            };
            // A seat a line, each at its price, and a bundle a line at the bundle's...
            assert_eq!(line(&forms[0]), ("1".to_owned(), "7900".to_owned()));
            assert_eq!(forms[0]["line_items[1][price_data][unit_amount]"], "4999");
            assert_eq!(line(&forms[1]), ("1".to_owned(), "10000".to_owned()));
            assert_eq!(forms[1]["line_items[0][price_data][product_data][name]"], "Weekend");
            assert_eq!(line(&forms[2]), ("2".to_owned(), "5000".to_owned()));
            assert_eq!(line(&forms[3]), ("2".to_owned(), "500000".to_owned()));
            assert_eq!(line(&forms[4]), ("1".to_owned(), "1025".to_owned()));
            assert_eq!(items(&forms[5]).len(), 1);
            assert_eq!(line(&forms[5]), ("1".to_owned(), "5130".to_owned()));

            // A hold of two hours closes its session with it. A server that dies before saving
            // the session leaves the next to ask Stripe again, with the same key and time...
            let long = yen.hold(1).expires_in(2.hours()).await.unwrap();
            let order = long.checkout().await.unwrap().order;
            let first = sent();
            assert_eq!(first["expires_at"], long.expires_at.as_second().to_string());
            db::table("ticketing_orders")
                .filter(col("id").eq(order.id))
                .update(values! { gateway_session_id: None::<String>, checkout_url: None::<String> })
                .await
                .unwrap();
            long.checkout().await.unwrap();
            let requests = http.sent();
            let [.., before, again] = requests.as_slice() else {
                panic!("Stripe was asked twice")
            };
            assert_eq!(form(again)["expires_at"], first["expires_at"]);
            assert_eq!(
                again.header("idempotency-key"),
                before.header("idempotency-key")
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_key_one_buyer_chose_blocks_no_other_buyers_checkout() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let (taylor, mallory) = (user("Taylor").await, user("Mallory").await);
            let theirs = ga.hold(1).for_user(&taylor).await.unwrap();
            let mine = ga.hold(1).for_user(&mallory).await.unwrap();
            // Mallory checks out with the key Taylor's checkout without one has, and with the key
            // Taylor's app will send...
            for key in [format!("hold-{}", theirs.id), "checkout-1".to_owned()] {
                mine.checkout().idempotency_key(key).await.unwrap();
            }
            let checkout = theirs.checkout().await.unwrap();
            assert_eq!(checkout.order.hold_id, theirs.id);
            let again = theirs
                .checkout()
                .idempotency_key("checkout-1")
                .await
                .unwrap();
            assert_eq!(again.order.id, checkout.order.id);
            // ...and a buyer's key with another of their holds is still refused.
            let another = ga.hold(1).for_user(&taylor).await.unwrap();
            assert_eq!(
                refused(another.checkout().idempotency_key("checkout-1").await),
                Error::IdempotencyKeyReused {
                    key: "checkout-1".into()
                }
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_refunded_or_cancelled_before_its_tickets_were_issued_issues_none() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            for cancel in [false, true] {
                // Paid at the box office, then refunded or cancelled before its tickets were
                // printed...
                let hold = ga.hold(2).await.unwrap();
                let paid = hold.pay(Payment::offline("cash")).await.unwrap();
                if cancel {
                    paid.order().cancel().await.unwrap();
                } else {
                    paid.order().refund().await.unwrap();
                }
                assert!(paid.issue().await.unwrap_err().is_order_not_paid());
                assert_eq!(Tickets::sweep().await.unwrap().reissued, 0);
            }
            assert_eq!(Ticket::query().count().await.unwrap(), 0);
            let ga = fresh(&ga).await;
            assert_eq!((ga.sold, ga.held), (0, 0));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_hmac_the_application_makes_with_its_app_key_is_no_admission_token() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            concert.waiting_room().create().await.unwrap();
            let (taylor, mallory) = (user("Taylor").await, user("Mallory").await);
            concert.waiting_room().join(&taylor).await.unwrap();
            WaitingRoom::admit().await.unwrap();
            let token = common::token(&concert, &taylor).await;
            // An application that signs what its users send with its APP_KEY, as many do, signs
            // Mallory a token for Taylor's admission...
            let entry = token.split('.').nth(1).unwrap();
            let body = format!("A1.{entry}.{}.{}", mallory.id, concert.id);
            let mut mac = Hmac::<Sha256>::new_from_slice(common::APP_KEY.as_bytes()).unwrap();
            mac.update(body.as_bytes());
            let forged = format!("{body}.{}", hex::encode(mac.finalize().into_bytes()));
            let refused = ga
                .hold(1)
                .for_user(&mallory)
                .admission(&forged)
                .await
                .unwrap_err();
            assert!(refused.is_invalid_admission(), "{refused}");
            let _hold = ga
                .hold(1)
                .for_user(&taylor)
                .admission(&token)
                .await
                .unwrap();
        })
        .await;
}

/// A Stripe `checkout.session.completed` of `session`, opened by the package for `order`, that
/// charged `amount` cents, signed as Stripe signs it now.
fn completed(event: &str, session: &str, order: i64, amount: i64) -> (String, String) {
    let body = json!({
        "id": event, "type": "checkout.session.completed",
        "data": { "object": {
            "id": session, "payment_intent": format!("pi_{session}"), "payment_status": "paid",
            "amount_total": amount, "currency": "usd",
            "metadata": { "ticketing_order_id": order.to_string() },
        } },
    })
    .to_string();
    (signed_now(&body), body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_payment_of_another_amount_than_its_orders_total_is_left_unsettled() {
    let cluster = one().await;
    let app = cluster.app();
    let (opened, unopened) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let opened = ga.hold(2).await.unwrap().checkout().await.unwrap();
            // ...and one whose session Stripe refused, which a payment may name...
            let hold = ga.hold(2).await.unwrap();
            cluster.gateway.fail(true);
            assert!(hold.checkout().await.unwrap_err().is_gateway());
            cluster.gateway.fail(false);
            let unopened = Order::first_where(Order::hold_id.eq(hold.id))
                .await
                .unwrap()
                .unwrap();
            (opened, unopened)
        })
        .await;
    let post = async |(signature, body): (String, String)| {
        app.post("/stripe/webhook")
            .header("content-type", "application/json")
            .header("stripe-signature", signature)
            .body(body)
            .await
            .assert_ok();
    };
    // $1 for $98, through the order's own session and through one naming the other order...
    post(completed(
        "evt_short",
        &opened.session_id,
        opened.order.id,
        100,
    ))
    .await;
    post(completed("evt_named", "cs_named", unopened.id, 100)).await;
    cluster
        .on(0, async || {
            for order in [&opened.order, &unopened] {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(order.status, OrderStatus::Pending);
                assert_eq!(order.tickets().count().await.unwrap(), 0);
            }
            let unopened = Order::find_or_fail(unopened.id).await.unwrap();
            assert_eq!(
                unopened.gateway_session_id, None,
                "its own session may come"
            );
        })
        .await;
    // ...and the total pays each.
    post(completed(
        "evt_paid",
        &opened.session_id,
        opened.order.id,
        9800,
    ))
    .await;
    post(completed("evt_own", "cs_own", unopened.id, 9800)).await;
    cluster
        .on(0, async || {
            for order in [&opened.order, &unopened] {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(order.status, OrderStatus::Paid);
                assert_eq!(order.tickets().count().await.unwrap(), 2);
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_that_failed_after_the_gateway_took_it_is_marked_failed_and_taken_off_the_order() {
    let cluster = one().await;
    let app = cluster.app();
    let (order, refund) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let (order, _tickets, _session) = bought(&cluster, &hold).await;
            let refund = order.refund().await.unwrap();
            assert_eq!(refund.status, RefundStatus::Refunded);
            (order, refund)
        })
        .await;
    let gateway_refund = cluster.gateway.refunds()[0].id.clone();
    // Stripe took the refund, then the card turned out closed; a refund made in the dashboard,
    // which names no order, is none of the package's business...
    let failed = |event: &str, refund: &str, metadata: serde_json::Value| {
        json!({
            "id": event, "type": "refund.failed",
            "data": { "object": {
                "id": refund, "object": "refund", "status": "failed",
                "failure_reason": "expired_or_canceled_card", "metadata": metadata,
            } },
        })
        .to_string()
    };
    let ours = json!({ "ticketing_order_id": order.id.to_string() });
    for (body, result) in [
        (
            failed("evt_failed", &gateway_refund, ours.clone()),
            "Handled",
        ),
        (failed("evt_failed_again", &gateway_refund, ours), "Handled"),
        (
            failed("evt_dashboard", "re_dashboard", json!({})),
            "Ignored",
        ),
    ] {
        app.post("/stripe/webhook")
            .header("content-type", "application/json")
            .header("stripe-signature", signed_now(&body))
            .body(body)
            .await
            .assert_ok()
            .assert_see(result);
    }
    cluster
        .on(0, async || {
            let refund = Refund::find_or_fail(refund.id).await.unwrap();
            assert_eq!(refund.status, RefundStatus::Failed);
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(order.refunded, usd(0));
            assert_eq!(
                outbox("RefundFailed").await,
                1,
                "once, however often Stripe says"
            );
            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<RefundFailed>(|failed| {
                failed.refund_id == refund.id && failed.amount == usd(9800)
            });
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_payment_that_would_pass_a_limit_is_refunded_as_if_its_stock_had_sold_out() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            // A ticket type with a limit of 2 a buyer, and two more of an event with a limit of
            // 3, and a sale behind a waiting room whose admissions allow 2...
            let limited = Event::create()
                .name("Limited")
                .max_per_user(3)
                .await
                .unwrap();
            let mut ticket_types = Vec::new();
            for (name, max) in [("Per type", Some(2)), ("Per event", None), ("Other", None)] {
                let ticket_type = limited
                    .ticket_types()
                    .create()
                    .name(name)
                    .capacity(10)
                    .price(usd(4900));
                let ticket_type = match max {
                    Some(max) => ticket_type.max_per_user(max).await,
                    None => ticket_type.await,
                };
                ticket_types.push(ticket_type.unwrap());
            }
            let (queued, ga) = concert(10).await;
            queued
                .waiting_room()
                .create()
                .max_per_admission(2)
                .await
                .unwrap();
            let (taylor, abigail, jess) = (
                user("Taylor").await,
                user("Abigail").await,
                user("Jess").await,
            );
            queued.waiting_room().join(&jess).await.unwrap();
            WaitingRoom::admit().await.unwrap();
            let token = common::token(&queued, &jess).await;
            // Each pays for 2 whose hold runs out, holds 2 again and buys them, then the first
            // payment lands, past the type's limit, the event's, or the admission's...
            let cases = [
                (&taylor, &ticket_types[0], &ticket_types[0], None),
                (&abigail, &ticket_types[1], &ticket_types[2], None),
                (&jess, &ga, &ga, Some(token)),
            ];
            for (buyer, late_type, again_type, token) in cases {
                let hold = |ticket_type| {
                    let ticket_type: &TicketType = ticket_type;
                    let hold = ticket_type.hold(2).for_user(buyer);
                    match &token {
                        Some(token) => hold.admission(token),
                        None => hold,
                    }
                };
                let late = hold(late_type).await.unwrap();
                let checkout = late.checkout().await.unwrap();
                run_out(late.id).await;
                Tickets::sweep().await.unwrap();
                let again = hold(again_type).await.unwrap();
                buy(&cluster, &again).await;
                cluster.gateway.pay(&checkout.session_id).await.unwrap();

                let order = Order::find_or_fail(checkout.order.id).await.unwrap();
                assert_eq!(
                    (order.status, order.refund_reason.as_deref()),
                    (OrderStatus::Refunded, Some("payment_after_expiry")),
                    "{}",
                    late_type.name
                );
                assert_eq!(order.tickets().count().await.unwrap(), 0);
                assert_eq!(buyer.tickets().get().await.unwrap().len(), 2);
                assert_eq!(fresh(again_type).await.sold, 2, "{}", late_type.name);
                if late_type.id != again_type.id {
                    assert_eq!(fresh(late_type).await.sold, 0, "{}", late_type.name);
                }
            }
            assert_eq!(cluster.gateway.refunds().len(), 3);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_retried_long_after_a_crash_asks_stripe_what_its_first_try_asked() {
    let cluster = one().await;
    let stripe = with_stripe(&cluster, "testing");
    let api = FakeStripe::default();
    stripe
        .scope(async || {
            let _http = api.install();
            let (_concert, ga) = concert(10).await;
            // A server asks Stripe for the session and dies before saving it. The buyer's retry
            // comes 15 minutes later, when 31 minutes from now is past the 40 minutes after the
            // order that the first try asked for...
            let hold = ga.hold(2).await.unwrap();
            let first = hold.checkout().await.unwrap();
            forget_session(first.order.id).await;
            stripe.travel(15.minutes());
            let again = hold.checkout().await.unwrap();
            assert_eq!(again.session_id, first.session_id);
            assert_eq!(api.opened(), 1);

            // A first try that never reached Stripe, for a hold of an hour, is retried 40 minutes
            // on, when its time is too soon for a new session: Stripe refuses it, so the retry
            // asks with a new time, which the next retry asks again...
            let long = ga.hold(1).expires_in(1.hours()).await.unwrap();
            api.unreachable(1);
            assert!(long.checkout().await.is_err());
            stripe.travel(40.minutes());
            let opened = long.checkout().await.unwrap();
            forget_session(opened.order.id).await;
            let again = long.checkout().await.unwrap();
            assert_eq!(again.session_id, opened.session_id);
            assert_eq!(api.opened(), 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_box_office_payment_closes_the_buyers_checkout_session_first() {
    let cluster = cluster(2).await;
    let (hold, session) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let session = hold.checkout().await.unwrap().session_id;
            (hold, session)
        })
        .await;
    // The buyer opened checkout on one server and pays at the till, on another...
    cluster
        .on(1, async || {
            // While the gateway can't close their session, they could still pay there too, so
            // nothing is taken...
            cluster.gateway.fail(true);
            let refused = hold
                .clone()
                .pay(Payment::offline("cash"))
                .await
                .unwrap_err();
            assert!(refused.is_gateway(), "{refused}");
            cluster.gateway.fail(false);
            let order = Order::first_where(Order::hold_id.eq(hold.id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(order.status, OrderStatus::Pending);
            assert!(cluster.gateway.expired().is_empty());

            let paid = hold.pay(Payment::offline("cash")).await.unwrap();
            assert_eq!(cluster.gateway.expired(), std::slice::from_ref(&session));
            assert_eq!(paid.order().status, OrderStatus::Paid);
            assert_eq!(paid.issue().await.unwrap().len(), 2);
        })
        .await;

    // Stripe that fails to answer closes nothing, so the till waits; one that says the session
    // can't be closed, as it expired already, lets it take the money...
    let stripe = with_stripe(&cluster, "testing");
    stripe
        .scope(async || {
            let http = client::fake()
                .with(
                    "/expire",
                    client::sequence()
                        .push(500)
                        .push(client::response().status(400).json(
                            json!({ "error": { "message": "This Checkout Session is expired." } }),
                        )),
                )
                .with(
                    "api.stripe.com/v1/checkout/sessions/cs_till",
                    json!({ "id": "cs_till", "status": "expired" }),
                )
                .with(
                    "api.stripe.com/v1/checkout/sessions",
                    json!({ "id": "cs_till", "url": "https://checkout.stripe.com/c/pay/cs_till" }),
                );
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(1).await.unwrap();
            let order = hold.checkout().await.unwrap().order;
            assert!(
                hold.clone()
                    .pay(Payment::offline("cash"))
                    .await
                    .unwrap_err()
                    .is_gateway()
            );
            let paid = hold.pay(Payment::offline("cash")).await.unwrap();
            assert_eq!(paid.order().status, OrderStatus::Paid);
            let key = format!("ticketing-order-{}-expire", order.id);
            let expired = http.sent().into_iter().filter(|request| {
                request.url() == "https://api.stripe.com/v1/checkout/sessions/cs_till/expire"
                    && request.header("idempotency-key") == Some(key.as_str())
            });
            assert_eq!(expired.count(), 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_box_office_payment_for_an_order_paid_at_its_checkout_session_is_refused() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            // The buyer paid at their session, and its webhook comes after the till asks...
            let late = ga.hold(2).await.unwrap();
            let session = late.checkout().await.unwrap().session_id;
            let webhook = cluster.gateway.paid(&session);
            let refused = late.pay(Payment::offline("cash")).await.unwrap_err();
            assert!(refused.is_paid_elsewhere(), "{refused}");
            Webhooks::receive(webhook).await.unwrap();
            let order = Order::first_where(Order::gateway_session_id.eq(&session))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(order.gateway_payment_id, Some(format!("pi_fake_{session}")));
            assert_eq!(order.tickets().count().await.unwrap(), 2);

            // ...or before it...
            let early = ga.hold(2).await.unwrap();
            let (order, _tickets, _session) = bought(&cluster, &early).await;
            let refused = early.pay(Payment::offline("cash")).await.unwrap_err();
            assert!(refused.is_paid_elsewhere(), "{refused}");
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(order.gateway, "fake");

            // ...while the till's own payment, told again, is the one it took.
            let till = ga.hold(1).await.unwrap();
            let paid = till.clone().pay(Payment::offline("cash")).await.unwrap();
            let again = till.pay(Payment::offline("cash")).await.unwrap();
            assert_eq!(again.order().id, paid.order().id);
        })
        .await;

    // Stripe says it can't close a session that's complete, and the webhook settles it...
    let not_open = "Only Checkout Sessions with a status in [\"open\"] can be expired.";
    let stripe = with_stripe(&cluster, "testing");
    let order = stripe
        .scope(async || {
            let _http = client::fake()
                .with(
                    "/expire",
                    client::response()
                        .status(400)
                        .json(json!({ "error": { "message": not_open } })),
                )
                .with(
                    "api.stripe.com/v1/checkout/sessions/cs_paid",
                    json!({ "id": "cs_paid", "status": "complete" }),
                )
                .with(
                    "api.stripe.com/v1/checkout/sessions",
                    json!({ "id": "cs_paid", "url": "https://checkout.stripe.com/c/pay/cs_paid" }),
                );
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(1).await.unwrap();
            let order = hold.checkout().await.unwrap().order;
            let refused = hold.pay(Payment::offline("cash")).await.unwrap_err();
            assert!(refused.is_paid_elsewhere(), "{refused}");
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.gateway.as_str()),
                (OrderStatus::Pending, "stripe")
            );
            order.id
        })
        .await;
    let (signature, body) = completed("evt_paid", "cs_paid", order, 4900);
    stripe
        .post("/stripe/webhook")
        .header("content-type", "application/json")
        .header("stripe-signature", signature)
        .body(body)
        .await
        .assert_ok();
    stripe
        .scope(async || {
            let order = Order::find_or_fail(order).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(order.gateway_payment_id.as_deref(), Some("pi_cs_paid"));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_gateways_webhooks_with_one_id_are_each_stored_and_handled_once() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let mut sessions = Vec::new();
            for _ in 0..2 {
                let hold = ga.hold(2).await.unwrap();
                sessions.push(hold.checkout().await.unwrap().session_id);
            }
            // The fake and another gateway send events with the same id, for the two orders:
            // each a refund that comes before its payment, so it waits...
            let refunded = |gateway: &str, session: &str| Webhook {
                id: "evt_1".into(),
                gateway: gateway.into(),
                kind: "charge.refunded".into(),
                event: cluster.gateway.refunded_webhook(session).event,
            };
            let webhooks = [
                refunded("fake", &sessions[0]),
                refunded("paddle", &sessions[1]),
            ];
            for webhook in &webhooks {
                assert!(matches!(
                    Webhooks::receive(webhook.clone()).await.unwrap(),
                    Received::Deferred(_)
                ));
                assert_eq!(
                    Webhooks::receive(webhook.clone()).await.unwrap(),
                    Received::Duplicate
                );
            }
            for session in &sessions {
                cluster.gateway.pay(session).await.unwrap();
            }
            // ...and the sweeper handles each once, its own gateway's...
            db::table("ticketing_webhook_events")
                .update(values! { locked_until: None::<Timestamp> })
                .await
                .unwrap();
            assert_eq!(Tickets::sweep().await.unwrap().webhooks, 2);
            assert_eq!(Tickets::sweep().await.unwrap().webhooks, 0);
            for order in Order::query().get().await.unwrap() {
                assert_eq!(order.status, OrderStatus::Refunded, "order {}", order.id);
            }
            assert_eq!(fresh(&ga).await.sold, 0);
        })
        .await;
}

/// A Stripe `checkout.session.completed` of `session` for `order`, paid in full, tagged with an
/// application's `prefix`, if any, as the package tags its sessions.
fn tagged(event: &str, session: &str, order: &Order, prefix: Option<&str>) -> (String, String) {
    let (_, body) = completed(event, session, order.id, order.total.amount);
    let mut body: serde_json::Value = serde_json::from_str(&body).unwrap();
    if let Some(prefix) = prefix {
        body["data"]["object"]["metadata"]["ticketing_prefix"] = json!(prefix);
    }
    let body = body.to_string();
    (signed_now(&body), body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applications_sharing_a_stripe_account_each_settle_only_their_own_events() {
    let cluster = one().await;
    let shop = with_stripe_envs(
        &cluster,
        &[("APP_ENV", "testing"), ("STRIPE_PREFIX", "shop")],
    );
    let (ours, failed, older) = shop
        .scope(async || {
            // Stripe opens the first session, and refuses the second, whose order is left without
            // one, as another application's orders may have its ids and totals...
            let http = client::fake().with(
                "api.stripe.com/v1/checkout/sessions",
                client::sequence()
                    .push(json!({ "id": "cs_ours", "url": "https://checkout.stripe.com/c/pay/cs_ours" }))
                    .push(500)
                    .push(json!({ "id": "cs_older", "url": "https://checkout.stripe.com/c/pay/cs_older" })),
            );
            let (_concert, ga) = concert(10).await;
            let ours = ga.hold(2).await.unwrap().checkout().await.unwrap().order;
            let hold = ga.hold(2).await.unwrap();
            assert!(hold.checkout().await.unwrap_err().is_gateway());
            let failed = Order::first_where(Order::hold_id.eq(hold.id))
                .await
                .unwrap()
                .unwrap();
            let older = ga.hold(2).await.unwrap().checkout().await.unwrap().order;
            // Its keys start with its prefix, and its session and payment carry it...
            let sent = http.sent();
            let opened = form(&sent[0]);
            assert_eq!(
                sent[0].header("idempotency-key"),
                Some(format!("shop-ticketing-order-{}-checkout", ours.id).as_str())
            );
            assert_eq!(opened["metadata[ticketing_prefix]"], "shop");
            assert_eq!(
                opened["payment_intent_data[metadata][ticketing_prefix]"],
                "shop"
            );
            (ours, failed, older)
        })
        .await;
    let events = [
        // Another application's session, tagged with its own prefix, that names an order of this
        // one's with its total...
        (
            tagged("evt_theirs", "cs_theirs", &failed, Some("box-office")),
            "Ignored",
        ),
        // ...one opened before this application set its prefix...
        (tagged("evt_older", "cs_older", &older, None), "Handled"),
        // ...and its own.
        (
            tagged("evt_ours", "cs_ours", &ours, Some("shop")),
            "Handled",
        ),
    ];
    for ((signature, body), result) in events {
        shop.post("/stripe/webhook")
            .header("content-type", "application/json")
            .header("stripe-signature", signature)
            .body(body)
            .await
            .assert_ok()
            .assert_see(result);
    }
    // An application without a prefix leaves a tagged event to the application that tagged it...
    let (signature, body) = tagged("evt_unprefixed", "cs_theirs", &failed, Some("shop"));
    with_stripe(&cluster, "testing")
        .post("/stripe/webhook")
        .header("content-type", "application/json")
        .header("stripe-signature", signature)
        .body(body)
        .await
        .assert_ok()
        .assert_see("Ignored");
    shop.scope(async || {
        for (order, status) in [
            (&failed, OrderStatus::Pending),
            (&older, OrderStatus::Paid),
            (&ours, OrderStatus::Paid),
        ] {
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(order.status, status, "order {}", order.id);
        }
        // ...and its refunds carry its prefix too.
        let http = client::fake().with("api.stripe.com/v1/refunds", json!({ "id": "re_1" }));
        let refund = Order::find_or_fail(ours.id)
            .await
            .unwrap()
            .refund()
            .await
            .unwrap();
        assert_eq!(refund.status, RefundStatus::Refunded);
        let sent = http.sent();
        assert_eq!(
            sent[0].header("idempotency-key"),
            Some(format!("shop-ticketing-refund-{}", refund.id).as_str())
        );
        assert_eq!(form(&sent[0])["metadata[ticketing_prefix]"], "shop");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_of_a_ticket_type_loaded_before_its_pool_or_limits_changed_takes_none() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            let venue = concert
                .pools()
                .create()
                .name("Venue")
                .capacity(2)
                .await
                .unwrap();
            let row = db::table("ticketing_ticket_types").filter(col("id").eq(ga.id));
            // Moved into a pool of two after it was loaded, it would hold three outside it...
            row.update(values! { pool_id: venue.id }).await.unwrap();
            let stale = ga.hold(3).await.unwrap_err();
            assert!(stale.to_string().contains("load it again"), "{stale}");
            assert_eq!(fresh(&ga).await.held, 0);
            let ga = fresh(&ga).await;
            assert!(matches!(
                refused(ga.hold(3).await),
                Error::SoldOut { available: 2, .. }
            ));
            // ...and with its limits lowered after it was loaded, it would pass them.
            row.update(values! { max_per_order: 1 }).await.unwrap();
            assert!(
                ga.hold(2)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("load it again")
            );
            let ga = fresh(&ga).await;
            assert!(matches!(
                refused(ga.hold(2).await),
                Error::OrderLimitExceeded { max: 1, .. }
            ));
            let taylor = user("Taylor").await;
            let _held = ga.hold(1).for_user(&taylor).await.unwrap();
            row.update(values! { max_per_user: 1 }).await.unwrap();
            let stale = ga.hold(1).for_user(&taylor).await.unwrap_err();
            assert!(stale.to_string().contains("load it again"), "{stale}");
            assert!(matches!(
                refused(fresh(&ga).await.hold(1).for_user(&taylor).await),
                Error::UserLimitExceeded {
                    max: 1,
                    already: 1,
                    ..
                }
            ));
            let ga = fresh(&ga).await;
            assert_eq!(ga.held, 1);
            assert_eq!(Pool::find_or_fail(venue.id).await.unwrap().held, 1);
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_types_pool_and_seats_stay_while_it_has_tickets_held_or_sold() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let pool = async |name: &str| {
                let pools = concert.pools();
                pools.create().name(name).capacity(10).await.unwrap()
            };
            let (hall, lawn) = (pool("Hall").await, pool("Lawn").await);
            let make = async |name: &str, pool: &Pool| {
                (concert.ticket_types().create().name(name))
                    .capacity(10)
                    .price(usd(4900))
                    .pool(pool)
                    .await
                    .unwrap()
            };
            let ga = make("GA", &hall).await;
            let (picnic, blanket) = (make("Picnic", &lawn).await, make("Blanket", &lawn).await);
            let held = ga.hold(4).await.unwrap();
            let _picnic = picnic.hold(4).await.unwrap();
            // Moved to the lawn with its hold live, the hold would give its four back there, and
            // the hall would keep them held for ever...
            let in_use = refused(fresh(&ga).await.update().pool_id(lawn.id).await);
            assert_eq!(
                in_use,
                Error::TicketTypeInUse {
                    ticket_type: "GA".into(),
                    change: "pool"
                }
            );
            assert_eq!(
                in_use.message(),
                "GA has tickets held or sold, so its pool can't change."
            );
            assert!(matches!(
                refused(fresh(&ga).await.update().seated(true).await),
                Error::TicketTypeInUse {
                    change: "seats",
                    ..
                }
            ));
            assert_eq!(fresh(&ga).await.pool_id, Some(hall.id));
            held.release().await.unwrap();
            let pools = async || {
                let held = async |pool: &Pool| Pool::find_or_fail(pool.id).await.unwrap().held;
                (held(&hall).await, held(&lawn).await)
            };
            assert_eq!(pools().await, (0, 4));
            assert!(matches!(
                refused(blanket.hold(7).await),
                Error::SoldOut { available: 6, .. }
            ));
            // ...as a sale would give back a refund's.
            let sold = fresh(&ga).await.hold(1).await.unwrap();
            let _paid = sold.pay(Payment::offline("cash")).await.unwrap();
            assert!(
                fresh(&ga)
                    .await
                    .update()
                    .pool_id(lawn.id)
                    .await
                    .unwrap_err()
                    .is_ticket_type_in_use()
            );
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
            // With none held or sold, it moves, and a copy loaded before moves it there again.
            let mut empty = make("Standing", &hall).await;
            fresh(&empty).await.update().pool_id(lawn.id).await.unwrap();
            assert_eq!(fresh(&empty).await.pool_id, Some(lawn.id));
            empty.update().pool_id(lawn.id).await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_or_a_ticket_type_with_orders_isnt_deleted() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (festival, weekend, parts) = common::weekend(10, 1).await;
            let held = weekend.hold(1).await.unwrap();
            let _paid = held.pay(Payment::offline("cash")).await.unwrap();
            // Each part has the order, though it's the first part's...
            for part in &parts {
                assert_eq!(
                    refused(fresh(part).await.delete().await),
                    Error::NotDeletable {
                        name: part.name.clone()
                    }
                );
            }
            let refusal = refused(festival.delete().await);
            assert_eq!(
                refusal.message(),
                "Rust Fest has orders, so it can't be deleted."
            );
            assert_eq!(Order::query().count().await.unwrap(), 1);
            // ...while one with holds and no orders is deleted, with them.
            let (concert, ga) = concert(10).await;
            let _held = ga.hold(2).await.unwrap();
            let unsold = (concert.ticket_types().create().name("Unsold"))
                .capacity(10)
                .price(usd(4900))
                .await
                .unwrap();
            let _unsold = unsold.hold(1).await.unwrap();
            fresh(&unsold).await.delete().await.unwrap();
            // ...by its hook, so `destroy` counts none.
            let id = concert.id;
            assert_eq!(Event::destroy([id]).await.unwrap(), 0);
            assert!(Event::find(id).await.unwrap().is_none());
            assert!(ga.fresh().await.unwrap().is_none());
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_type_deleted_with_holds_gives_their_stock_back_first() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (festival, weekend, [saturday, sunday, parking]) = common::weekend(10, 5).await;
            let grounds = (festival.pools().create().name("Grounds"))
                .capacity(4)
                .await
                .unwrap();
            let mut days = [saturday, sunday];
            for day in &mut days {
                day.update().pool_id(grounds.id).await.unwrap();
            }
            let [saturday, sunday] = days;
            let taylor = user("Taylor").await;
            let _alone = saturday.hold(1).for_user(&taylor).await.unwrap();
            let bundled = weekend.hold(1).for_user(&taylor).await.unwrap();
            assert_eq!(
                bundled.parts().await.unwrap()[0].ticket_type_id,
                saturday.id
            );
            // The pool's last is offered to the first in Saturday's line, and the next waits...
            for name in ["Abigail", "Jordan"] {
                saturday.waitlist().join(&user(name).await).await.unwrap();
            }
            assert_eq!(outbox("WaitlistOffered").await, 1);
            assert_eq!(grounds.fresh().await.unwrap().unwrap().held, 4);

            // Deleting Saturday releases its holds, the weekend whole, as their first part is
            // Saturday's: the pool, Sunday, Parking and Taylor's limits get their stock back...
            fresh(&saturday).await.delete().await.unwrap();
            assert_eq!(grounds.fresh().await.unwrap().unwrap().held, 0);
            for kept in [&sunday, &parking] {
                assert_eq!(fresh(kept).await.held, 0);
                assert_eq!(consistent(kept).await.unwrap(), Ok(()));
            }
            let active = HoldRecord::query()
                .filter(HoldRecord::status.eq(HoldStatus::Active))
                .count()
                .await
                .unwrap();
            assert_eq!(active, 0);
            let counted: Option<i64> = db::table("ticketing_event_purchases")
                .filter(col("user_id").eq(taylor.id))
                .sum("quantity")
                .await
                .unwrap();
            assert_eq!(counted.unwrap_or(0), 0);
            assert_eq!(outbox("HoldReleased").await, 5);
            // ...without offering Saturday's to the one waiting, as its line goes with it.
            assert_eq!(outbox("WaitlistOffered").await, 1);
            let _sunday = sunday.hold(4).await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn amounts_in_ariary_dinars_and_krona_are_ones_stripe_takes() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            concert
                .promo_codes()
                .create()
                .code("EARLY")
                .percent_off(15)
                .await
                .unwrap();
            // Stripe takes MGA in whole ariary, which ISO 4217 counts in hundredths, KWD in fils
            // whose last digit is 0, IQD in hundredths of the dinar, which ISO 4217 counts in
            // thousandths, and ISK in whole krónur: three tickets each, 15% off, then refunded a
            // ticket at a time...
            for price in [
                Money::of("999.00", "MGA").unwrap(),
                Money::of("5.120", "KWD").unwrap(),
                Money::of("333.330", "IQD").unwrap(),
                Money::of(999, "ISK").unwrap(),
            ] {
                let ticket_type = concert
                    .ticket_types()
                    .create()
                    .name(price.currency.code())
                    .capacity(10)
                    .price(price)
                    .await
                    .unwrap();
                let hold = ticket_type.hold(3).await.unwrap();
                let checkout = hold.checkout().with_promo("EARLY").await.unwrap();
                let order = checkout.order;
                assert!(order.discount.amount > 0);
                assert!(
                    order.discount.to_stripe_amount().is_ok(),
                    "{}",
                    order.discount
                );
                assert!(order.total.to_stripe_amount().is_ok(), "{}", order.total);
                cluster.gateway.pay(&checkout.session_id).await.unwrap();
                let mut refunded = 0;
                for ticket in order
                    .tickets()
                    .order_by(Ticket::number)
                    .get()
                    .await
                    .unwrap()
                {
                    let refund = ticket.refund().await.unwrap();
                    assert!(
                        refund.amount.to_stripe_amount().is_ok(),
                        "{}",
                        refund.amount
                    );
                    refunded += refund.amount.amount;
                }
                assert_eq!(refunded, order.total.amount);
            }
            let sent = cluster.gateway.refunds();
            assert_eq!(sent.len(), 12);
            for refund in sent {
                assert!(
                    refund.amount.to_stripe_amount().is_ok(),
                    "{}",
                    refund.amount
                );
            }
            // A fixed amount off is rounded down to whole ariary too...
            let mga = |amount| Money::of(amount, "MGA").unwrap();
            let flat = Event::create()
                .name("Antananarivo")
                .await
                .unwrap()
                .promo_codes()
                .create()
                .code("FLAT")
                .amount_off(mga("10.50"))
                .await
                .unwrap();
            assert_eq!(flat.discount(&mga("999.00")), mga("10.00"));
            assert_eq!(flat.discount(&usd(99_900)), usd(0), "it's in ariary");
            assert_eq!(flat.discount(&mga("9.50")), mga("9.50"));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_checkout_page_sends_each_buyer_back_to_their_own_checkouts_urls() {
    let cluster = cluster(2).await;
    let pages = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let mut pages = Vec::new();
            for own in [true, true, false] {
                let hold = ga.hold(1).await.unwrap();
                let checkout = if own {
                    hold.checkout()
                        .success_url("https://shop.test/thanks")
                        .cancel_url("https://shop.test/cart")
                        .await
                } else {
                    hold.checkout().await
                };
                pages.push(checkout.unwrap().url.replace("http://tickets.test", ""));
            }
            pages
        })
        .await;
    // Another server shows the pages, from what the orders keep...
    let app = &cluster.apps[1];
    app.post(format!("{}/pay", pages[0]))
        .await
        .assert_redirect_to("https://shop.test/thanks");
    app.post(format!("{}/cancel", pages[1]))
        .await
        .assert_redirect_to("https://shop.test/cart");
    app.post(format!("{}/pay", pages[2]))
        .await
        .assert_redirect_to("/tickets");
}

/// The order's lines, as (kind, description, quantity, amount, percent, inclusive).
async fn lines_of(order: &Order) -> Vec<(LineKind, String, i64, i64, Option<String>, bool)> {
    (order.lines().get().await.unwrap().into_iter())
        .map(|line| {
            (
                line.kind,
                line.description,
                line.quantity,
                line.amount.amount,
                line.percent.is_some().then(|| line.percent.to_string()),
                line.inclusive,
            )
        })
        .collect()
}

/// The order's subtotal, discount, tax, fees and total, in cents.
fn totals(order: &Order) -> [i64; 5] {
    [
        order.subtotal.amount,
        order.discount.amount,
        order.tax.amount,
        order.fees.amount,
        order.total.amount,
    ]
}

/// A ticket type of `concert` for `cents`, plenty of them.
async fn priced(concert: &Event, name: &str, cents: i64) -> TicketType {
    (concert.ticket_types().create())
        .name(name)
        .capacity(100)
        .price(usd(cents))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_events_tax_rates_price_its_tickets_unless_a_ticket_type_has_its_own() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let mut vat = (concert.tax_rates().create())
                .name("VAT")
                .percent("20")
                .await
                .unwrap();
            assert!(
                vat.inclusive,
                "a rate is in the prices unless it says otherwise"
            );
            (concert.promo_codes().create())
                .code("EARLY")
                .percent_off(10)
                .await
                .unwrap();
            let ga = priced(&concert, "General admission", 4900).await;
            let child = priced(&concert, "Child", 2000).await;
            (child.tax_rates().create())
                .name("VAT zero-rated")
                .percent("0")
                .await
                .unwrap();
            let day = priced(&concert, "Day pass", 10_000).await;
            for (name, percent) in [("State tax", "6.25"), ("City tax", "2.5")] {
                (day.tax_rates().create())
                    .name(name)
                    .percent(percent)
                    .inclusive(false)
                    .await
                    .unwrap();
            }

            // The event's VAT is in the price, and the code comes off the price with it in...
            let order = (ga.hold(2).await.unwrap().checkout())
                .with_promo("EARLY")
                .await
                .unwrap()
                .order;
            assert_eq!(totals(&order), [9800, 980, 1470, 0, 8820]);
            assert_eq!(
                lines_of(&order).await,
                [
                    (
                        LineKind::Ticket,
                        "General admission".into(),
                        2,
                        9800,
                        None,
                        false
                    ),
                    (LineKind::Discount, "EARLY".into(), 1, -980, None, false),
                    (
                        LineKind::Tax,
                        "VAT".into(),
                        1,
                        1470,
                        Some("20".into()),
                        true
                    ),
                ]
            );
            // ...a zero-rated ticket type's own rate replaces it...
            let order = child.hold(1).await.unwrap().checkout().await.unwrap().order;
            assert_eq!(totals(&order), [2000, 0, 0, 0, 2000]);
            assert_eq!(
                lines_of(&order).await[1],
                (
                    LineKind::Tax,
                    "VAT zero-rated".into(),
                    1,
                    0,
                    Some("0".into()),
                    true
                )
            );
            // ...and taxes added at checkout come off the price before them, each a percentage of
            // the same price.
            let order = (day.hold(1).await.unwrap().checkout())
                .with_promo("EARLY")
                .await
                .unwrap()
                .order;
            assert_eq!(totals(&order), [10_000, 1000, 563 + 225, 0, 9788]);
            let lines: Vec<(String, i64, bool)> = (lines_of(&order).await.into_iter())
                .filter(|line| line.0 == LineKind::Tax)
                .map(|line| (line.1, line.3, line.5))
                .collect();
            assert_eq!(
                lines,
                [
                    ("State tax".into(), 563, false),
                    ("City tax".into(), 225, false)
                ]
            );

            for (name, percent) in [
                ("VAT", "120"),
                ("VAT", "twenty"),
                ("VAT", "-1"),
                (" ", "20"),
            ] {
                let refused = (concert.tax_rates().create())
                    .name(name)
                    .percent(percent)
                    .await
                    .unwrap_err();
                assert!(refused.is_invalid_tax_rate(), "{refused}");
            }
            let refused = vat.update().percent("abc").await.unwrap_err();
            assert!(refused.is_invalid_tax_rate(), "{refused}");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn booking_fees_are_charged_per_ticket_per_order_or_as_a_percentage_and_shown_apart() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = priced(&concert, "General admission", 4900).await;
            (concert.tax_rates().create())
                .name("Sales tax")
                .percent("10")
                .inclusive(false)
                .await
                .unwrap();
            let fees = concert.fees();
            let booking = (fees.create())
                .name("Booking fee")
                .amount(usd(150))
                .await
                .unwrap();
            assert_eq!(
                (
                    booking.amount.money(),
                    booking.percent.is_some(),
                    booking.refundable
                ),
                (Some(usd(150)), false, true)
            );
            (fees.create())
                .name("Service fee")
                .amount(usd(200))
                .per_order(true)
                .taxed(true)
                .await
                .unwrap();
            let card = (fees.create())
                .name("Card fee")
                .percent("2.5")
                .await
                .unwrap();
            assert_eq!(card.amount.money(), None);
            (fees.create())
                .name("Platform fee")
                .amount(usd(50))
                .absorbed(true)
                .await
                .unwrap();
            (concert.promo_codes().create())
                .code("FREE")
                .percent_off(100)
                .await
                .unwrap();

            // 2 × $49, $9.80 of tax, $3.00 + $2.00 with $0.20 of tax on it + 2.5% of $98, and
            // the organiser's $1.00 not charged...
            let order = ga.hold(2).await.unwrap().checkout().await.unwrap().order;
            assert_eq!(totals(&order), [9800, 0, 980 + 20, 300 + 200 + 245, 11_545]);
            let fee_lines: Vec<(String, i64, i64)> = (order.lines().get().await.unwrap())
                .into_iter()
                .filter(|line| line.kind == LineKind::Fee)
                .map(|line| (line.description, line.quantity, line.amount.amount))
                .collect();
            assert_eq!(
                fee_lines,
                [
                    ("Booking fee".into(), 2, 300),
                    ("Service fee".into(), 1, 200),
                    ("Card fee".into(), 1, 245),
                    ("Platform fee".into(), 2, 100),
                ]
            );
            let absorbed = (order.lines().filter(OrderLine::absorbed.eq(true)))
                .get()
                .await
                .unwrap();
            assert!(absorbed.len() == 1 && !absorbed[0].counts());
            // Tickets that cost nothing are free with no fee, and paid at checkout...
            let free = (ga.hold(2).await.unwrap().checkout())
                .with_promo("FREE")
                .await
                .unwrap()
                .order;
            assert_eq!(totals(&free), [9800, 9800, 0, 0, 0]);
            assert_eq!(free.status, OrderStatus::Paid);

            let euros = Money::of("1.50", "EUR").unwrap();
            for refused in [
                fees.create()
                    .name("Both")
                    .amount(usd(100))
                    .percent("1")
                    .await,
                fees.create().name("Neither").await,
                fees.create().name("Euros").amount(euros).await,
                fees.create().name("Odd").percent("1").per_order(true).await,
                fees.create().name("Wordy").percent("one").await,
            ] {
                let refused = refused.unwrap_err();
                assert!(refused.is_invalid_fee(), "{refused}");
            }
            let refused = (concert.promo_codes().create())
                .code("EUROS")
                .amount_off(euros)
                .await
                .unwrap_err();
            assert!(refused.is_invalid_promo_code(), "{refused}");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_order_keeps_the_rates_and_fees_it_was_priced_with() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = priced(&concert, "General admission", 4900).await;
            let mut vat = (concert.tax_rates().create())
                .name("VAT")
                .percent("20")
                .await
                .unwrap();
            let mut fee = (concert.fees().create())
                .name("Booking fee")
                .amount(usd(150))
                .await
                .unwrap();
            let hold = ga.hold(2).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            let before = lines_of(&checkout.order).await;
            assert_eq!(totals(&checkout.order), [9800, 0, 1633, 300, 10_100]);

            // Staff change the rate and the fee, and delete them...
            vat.update().percent("25").await.unwrap();
            fee.update().amount(usd(300)).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(
                (lines_of(&order).await, totals(&order)),
                (before.clone(), totals(&checkout.order))
            );
            TaxRate::find_or_fail(vat.id)
                .await
                .unwrap()
                .delete()
                .await
                .unwrap();
            Fee::find_or_fail(fee.id)
                .await
                .unwrap()
                .delete()
                .await
                .unwrap();

            // ...the order is paid and refunded as it was priced...
            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let tickets = order
                .tickets()
                .order_by(Ticket::number)
                .get()
                .await
                .unwrap();
            let refund = tickets[0].refund().await.unwrap();
            assert_eq!(
                (refund.amount, refund.tax, refund.fees),
                (usd(5050), usd(817), usd(150))
            );
            assert_eq!(lines_of(&order).await, before);
            // ...its lines can't be changed or deleted...
            let mut line = order.lines().first().await.unwrap().unwrap();
            assert!(line.update().amount(usd(1)).await.is_err());
            assert!(line.delete().await.is_err());
            assert_eq!(lines_of(&order).await, before);
            // ...while a new one has none.
            let order = ga.hold(1).await.unwrap().checkout().await.unwrap().order;
            assert_eq!(totals(&order), [4900, 0, 0, 0, 4900]);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refund_gives_back_its_tickets_share_of_the_tax_and_fees_but_fees_that_arent_refundable()
{
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = priced(&concert, "General admission", 5000).await;
            (concert.tax_rates().create())
                .name("Sales tax")
                .percent("10")
                .inclusive(false)
                .await
                .unwrap();
            (concert.fees().create())
                .name("Booking fee")
                .amount(usd(200))
                .await
                .unwrap();
            (concert.fees().create())
                .name("Service fee")
                .amount(usd(300))
                .per_order(true)
                .taxed(true)
                .refundable(false)
                .await
                .unwrap();
            let hold = ga.hold(3).await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;
            assert_eq!(totals(&order), [15_000, 0, 1530, 900, 17_430]);

            // A ticket's $50, its $5 of tax and its $2 fee...
            let refund = tickets[0].refund().await.unwrap();
            assert_eq!(
                (refund.amount, refund.tax, refund.fees),
                (usd(5700), usd(500), usd(200))
            );
            // ...then the rest, but the service fee and its tax...
            let rest = order.refund().tickets(&tickets[1..]).await.unwrap();
            assert_eq!(
                (rest.amount, rest.tax, rest.fees),
                (usd(11_400), usd(1000), usd(400))
            );
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refunded),
                (OrderStatus::Refunded, usd(17_100))
            );
            // ...which staff may still give back as money.
            let fee = order.refund().amount(usd(330)).await.unwrap();
            assert_eq!(fee.status, RefundStatus::Refunded);
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(order.refunded, order.total);
            assert!(
                order
                    .refund()
                    .amount(usd(1))
                    .await
                    .unwrap_err()
                    .is_refund_too_large()
            );

            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<OrderPaid>(|paid| {
                (
                    paid.subtotal,
                    paid.discount,
                    paid.tax,
                    paid.fees,
                    paid.total,
                ) == (usd(15_000), usd(0), usd(1530), usd(900), usd(17_430))
            });
            events.assert_dispatched_where::<RefundIssued>(|issued| {
                issued.refund_id == rest.id && (issued.tax, issued.fees) == (usd(1000), usd(400))
            });

            // Everything left of an order is all but its fees that aren't refundable too...
            let hold = ga.hold(1).await.unwrap();
            let (order, _, _) = bought(&cluster, &hold).await;
            let all = order.refund().await.unwrap();
            assert_eq!(all.amount, order.total.subtract(usd(330)).unwrap());
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundles_refund_gives_back_the_tax_of_each_ticket_type_in_it() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, weekend, [saturday, _sunday, parking]) = common::weekend(10, 10).await;
            (concert.tax_rates().create())
                .name("VAT")
                .percent("20")
                .inclusive(false)
                .await
                .unwrap();
            (parking.tax_rates().create())
                .name("VAT reduced")
                .percent("5")
                .inclusive(false)
                .await
                .unwrap();
            let hold = weekend.hold(2).await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;
            let lines = order.lines().get().await.unwrap();
            let taxed: Vec<(Option<i64>, String)> = (lines.iter())
                .filter(|line| line.kind == LineKind::Tax)
                .map(|line| (line.ticket_type_id, line.description.clone()))
                .collect();
            assert_eq!(taxed.len(), 3);
            assert!(taxed.contains(&(Some(parking.id), "VAT reduced".into())));
            assert!(taxed.contains(&(Some(saturday.id), "VAT".into())));
            assert_eq!(lines[0].kind, LineKind::Bundle);
            assert_eq!(
                order.total,
                order.subtotal.add(order.tax).unwrap(),
                "taxes added to the bundle's price"
            );

            // A bundle's tickets are refunded together, at their share of the price and tax...
            let first = tickets[0].refund().await.unwrap();
            let last = tickets.last().unwrap();
            assert_ne!(last.bundle_number, tickets[0].bundle_number);
            let second = last.refund().await.unwrap();
            assert_eq!(
                first.quantity + second.quantity,
                i64::try_from(tickets.len()).unwrap()
            );
            assert_eq!(first.amount.add(second.amount).unwrap(), order.total);
            assert_eq!(first.tax.add(second.tax).unwrap(), order.tax);
            assert!((first.amount.amount - second.amount.amount).abs() <= 2);
        })
        .await;
}

/// Lines, as (kind, description, quantity, amount, percent), and their totals.
type Priced = (Vec<(LineKind, String, i64, i64, String)>, [i64; 5]);

/// A quote's lines and totals.
fn quoted(quote: &Quote) -> Priced {
    let lines = (quote.lines.iter())
        .map(|line| {
            (
                line.kind,
                line.description.clone(),
                line.quantity,
                line.amount.amount,
                line.percent.to_string(),
            )
        })
        .collect();
    let totals = [
        quote.subtotal.amount,
        quote.discount.amount,
        quote.tax.amount,
        quote.fees.amount,
        quote.total.amount,
    ];
    (lines, totals)
}

/// An order's lines and totals, as [`quoted`] gives a quote's.
async fn priced_as(order: &Order) -> Priced {
    let lines = (order.lines().get().await.unwrap().into_iter())
        .map(|line| {
            (
                line.kind,
                line.description,
                line.quantity,
                line.amount.amount,
                line.percent.to_string(),
            )
        })
        .collect();
    (lines, totals(order))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quote_is_what_a_checkout_would_charge_and_holds_nothing() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let hall = Venue::create().name("Town Hall").await.unwrap();
            let stalls = hall.sections().create().name("Stalls").await.unwrap();
            stalls.add_row("A", 1..=4).await.unwrap();
            stalls.add_row("B", 1..=4).await.unwrap();
            let concert = Event::create()
                .name("Rust Fest")
                .venue(&hall)
                .await
                .unwrap();
            let ga = (concert.ticket_types().create())
                .name("General admission")
                .capacity(3)
                .max_per_order(2)
                .price(usd(4900))
                .await
                .unwrap();
            let child = priced(&concert, "Child", 2000).await;
            let reserved = (concert.ticket_types().create())
                .name("Reserved")
                .capacity(0)
                .price(usd(4900))
                .await
                .unwrap();
            (reserved.add_seats(&stalls).rows(["A"]))
                .price(usd(7900))
                .await
                .unwrap();
            reserved.add_seats(&stalls).await.unwrap();
            let reserved = fresh(&reserved).await;
            let weekend = (concert.bundles().create())
                .name("Weekend")
                .price(usd(6000))
                .await
                .unwrap();
            weekend.add(&ga).await.unwrap();
            weekend.add(&child).await.unwrap();
            (concert.tax_rates().create())
                .name("VAT")
                .percent(20)
                .await
                .unwrap();
            (child.tax_rates().create())
                .name("VAT zero-rated")
                .percent(0)
                .await
                .unwrap();
            let fees = concert.fees();
            (fees.create().name("Booking fee").amount(usd(150)))
                .taxed(true)
                .await
                .unwrap();
            fees.create().name("Card fee").percent(3).await.unwrap();
            (concert.promo_codes().create().code("EARLY"))
                .percent_off("12.5")
                .await
                .unwrap();
            (concert.promo_codes().create().code("ONCE"))
                .percent_off(10)
                .max_uses(1)
                .await
                .unwrap();

            // Two tickets, a code, the event's VAT, a fee a ticket and a percentage, as checkout
            // prices them, and nothing held or used...
            let quote = ga.quote(2).with_promo("early").await.unwrap();
            assert_eq!(quoted(&quote).1, [9800, 1225, 1429 + 50, 300 + 257, 9132]);
            let uses: i64 = (PromoCode::query().get().await.unwrap().iter())
                .map(|code| code.uses)
                .sum();
            assert_eq!((fresh(&ga).await.held, uses), (0, 0));
            let checkout = (ga.hold(2).await.unwrap().checkout())
                .with_promo("EARLY")
                .await
                .unwrap();
            assert_eq!(quoted(&quote), priced_as(&checkout.order).await);
            let json = serde_json::to_value(&quote).unwrap();
            assert_eq!(json["total"], json!({"amount": 9132, "currency": "USD"}));
            assert_eq!(json["lines"][2]["percent"], json!("20"));

            // ...the best seats a hold would take, each at its own price, and seats chosen...
            let quote = reserved.quote(2).await.unwrap();
            let checkout = reserved.hold(2).await.unwrap().checkout().await.unwrap();
            assert_eq!(quoted(&quote), priced_as(&checkout.order).await);
            assert_eq!(quote.subtotal, usd(15_800));
            let chosen = [
                seat(&stalls, "B", "1").await.id,
                seat(&stalls, "A", "1").await.id,
            ];
            let quote = reserved.quote_seats(chosen).await.unwrap();
            let checkout = (reserved.hold_seats(chosen).await.unwrap().checkout())
                .await
                .unwrap();
            assert_eq!(quoted(&quote), priced_as(&checkout.order).await);
            assert_eq!(quote.subtotal, usd(7900 + 4900));

            // ...a bundle split across its ticket types, each taxed at its own rates...
            let quote = weekend.quote(1).await.unwrap();
            let checkout = weekend.hold(1).await.unwrap().checkout().await.unwrap();
            assert_eq!(quoted(&quote), priced_as(&checkout.order).await);

            // ...and with no stock checked nor limits, so the hold can still refuse.
            let sold_out = ga.quote(3).await.unwrap();
            assert_eq!(sold_out.subtotal, usd(14_700));
            assert!(ga.hold(1).await.unwrap_err().is_sold_out());
            let used = (child.hold(1).await.unwrap().checkout())
                .with_promo("ONCE")
                .await
                .unwrap();
            assert_eq!(used.order.discount, usd(200));
            for (refusal, check) in [
                (refused(ga.quote(0).await), "invalid_quantity"),
                (
                    refused(ga.quote(1).with_promo("LATE").await),
                    "promo_code_not_found",
                ),
                (
                    refused(child.quote(1).with_promo("ONCE").await),
                    "promo_code_used_up",
                ),
                (
                    refused(ga.quote_seats([chosen[0]]).await),
                    "seat_not_for_sale",
                ),
            ] {
                assert_eq!(refusal.code(), check, "{refusal}");
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_types_tax_rates_are_its_own_or_its_events_and_its_fees_its_events() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            let child = priced(&concert, "Child", 2000).await;
            let names = |rates: Vec<TaxRate>| -> Vec<String> {
                rates.into_iter().map(|rate| rate.name).collect()
            };
            assert!(ga.applicable_tax_rates().get().await.unwrap().is_empty());
            (concert.tax_rates().create().name("VAT"))
                .percent(20)
                .await
                .unwrap();
            (child.tax_rates().create().name("VAT zero-rated"))
                .percent(0)
                .await
                .unwrap();
            (child.tax_rates().create().name("Levy"))
                .percent("2.5")
                .inclusive(false)
                .await
                .unwrap();
            assert_eq!(
                names(ga.applicable_tax_rates().get().await.unwrap()),
                ["VAT"]
            );
            assert_eq!(
                names(child.applicable_tax_rates().get().await.unwrap()),
                ["VAT zero-rated", "Levy"]
            );
            (concert.fees().create().name("Booking fee"))
                .amount(usd(150))
                .await
                .unwrap();
            let fees: Vec<String> = (child.fees().get().await.unwrap().into_iter())
                .map(|fee| fee.name)
                .collect();
            assert_eq!(fees, ["Booking fee"]);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fees_and_promo_codes_take_percents_as_text_or_integers_and_show_their_money_in_json() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            let fees = concert.fees();
            let booking = fees
                .create()
                .name("Booking fee")
                .amount(usd(150))
                .await
                .unwrap();
            let card = fees.create().name("Card fee").percent(3).await.unwrap();
            let codes = concert.promo_codes();
            let friends = (codes.create().code("FRIENDS"))
                .amount_off(usd(1000))
                .await
                .unwrap();
            let early = (codes.create().code("EARLY"))
                .percent_off("12.5")
                .await
                .unwrap();

            let booking = serde_json::to_value(&booking).unwrap();
            assert_eq!(
                (&booking["amount"], &booking["percent"]),
                (&json!({"amount": 150, "currency": "USD"}), &json!(null))
            );
            let card = serde_json::to_value(&card).unwrap();
            assert_eq!(
                (&card["amount"], &card["percent"]),
                (&json!(null), &json!("3"))
            );
            let friends = serde_json::to_value(&friends).unwrap();
            assert_eq!(
                (&friends["amount_off"], &friends["percent_off"]),
                (&json!({"amount": 1000, "currency": "USD"}), &json!(null))
            );
            assert_eq!(
                serde_json::to_value(&early).unwrap()["percent_off"],
                json!("12.5")
            );

            // 12.5% of 98.00, exactly, rounded down...
            assert_eq!(early.discount(&usd(9800)), usd(1225));
            let order = (ga.hold(2).await.unwrap().checkout())
                .with_promo("EARLY")
                .await
                .unwrap()
                .order;
            assert_eq!(totals(&order), [9800, 1225, 0, 300 + 257, 9132]);
            // ...and a percentage off past 100, or that isn't a number, refused, as a fee's or a
            // rate's is.
            for percent in ["150", "half"] {
                let refused = (codes.create().code("FREE"))
                    .percent_off(percent)
                    .await
                    .unwrap_err();
                assert!(refused.is_invalid_promo_code(), "{refused}");
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_of_another_currency_says_what_to_do_next() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (concert, mut lawn) = concert(10).await;
            let euros = Money::of("1.50", "EUR").unwrap();
            assert_eq!(
                refused(
                    (concert.fees().create().name("Euro fee"))
                        .amount(euros)
                        .await
                )
                .message(),
                "The fee Euro fee can't be charged like that: it's in EUR, and the event's tickets are in USD, so charge it in USD or make it a percentage."
            );
            assert_eq!(
                refused(
                    (concert.promo_codes().create().code("EUROS"))
                        .amount_off(euros)
                        .await
                )
                .message(),
                "The promo code EUROS can't be used like that: its amount off is in EUR, and the event's tickets are in USD, so take it off in USD or make it a percentage off."
            );
            (concert.fees().create().name("Booking fee"))
                .amount(usd(150))
                .await
                .unwrap();
            assert_eq!(
                refused(lawn.update().price(euros).await).message(),
                "The fee Booking fee can't be charged like that: it's in USD, and the ticket type General admission would be in EUR, so price General admission in USD, or make the fee a percentage or delete it first."
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_gateway_keeps_the_lines_it_was_given_and_its_page_shows_them() {
    let cluster = one().await;
    let page = cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            (concert.tax_rates().create().name("Sales tax"))
                .percent("8.875")
                .inclusive(false)
                .await
                .unwrap();
            (concert.fees().create().name("Booking fee"))
                .amount(usd(250))
                .await
                .unwrap();
            (concert.promo_codes().create().code("EARLY"))
                .amount_off(usd(1000))
                .await
                .unwrap();
            let checkout = (ga.hold(2).await.unwrap().checkout())
                .with_promo("EARLY")
                .await
                .unwrap();
            let session = cluster.gateway.sessions().pop().unwrap();
            let lines: Vec<(String, i64)> = (session.lines.iter())
                .map(|line| (line.description.clone(), line.amount.amount))
                .collect();
            assert_eq!(
                lines,
                [
                    ("General admission".into(), 9800),
                    ("EARLY".into(), -1000),
                    ("Sales tax".into(), 781),
                    ("Booking fee".into(), 500),
                ]
            );
            assert_eq!(session.amount, checkout.order.total);
            checkout.url.replace("http://tickets.test", "")
        })
        .await;
    cluster
        .app()
        .get(&page)
        .await
        .assert_ok()
        .assert_see("2 × General admission")
        .assert_see("-10.00 USD")
        .assert_see("Sales tax 8.875%")
        .assert_see("2 × Booking fee")
        .assert_see("Pay 100.81 USD");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fees_and_amounts_off_stay_in_their_events_currency_whatever_is_changed() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = priced(&concert, "General admission", 4900).await;
            let mut booking = (concert.fees().create())
                .name("Booking fee")
                .amount(usd(150))
                .await
                .unwrap();
            let mut card = (concert.fees().create())
                .name("Card fee")
                .percent("2.5")
                .await
                .unwrap();
            let mut friends = (concert.promo_codes().create())
                .code("FRIENDS")
                .amount_off(usd(1000))
                .await
                .unwrap();
            let euros = Currency::of("EUR").unwrap();

            // A change is refused for what creating would refuse...
            for refused in [
                booking
                    .update()
                    .amount(Money::of_minor(150, euros).unwrap())
                    .await,
                booking.update().amount(usd(-500)).await,
                booking.update().percent("1").await,
                booking.update().name(" ").await,
                card.update().percent("250").await,
                card.update().per_order(true).await,
            ] {
                let refused = refused.unwrap_err();
                assert!(refused.is_invalid_fee(), "{refused}");
            }
            for refused in [
                friends
                    .update()
                    .amount_off(Money::of_minor(1000, euros).unwrap())
                    .await,
                friends.update().amount_off(usd(-1000)).await,
            ] {
                let refused = refused.unwrap_err();
                assert!(refused.is_invalid_promo_code(), "{refused}");
            }
            let refused = (concert.promo_codes().create())
                .code("BACKWARDS")
                .amount_off(usd(-1000))
                .await
                .unwrap_err();
            assert!(refused.is_invalid_promo_code(), "{refused}");
            // ...a code changed is kept in capitals, as a new one is...
            friends.update().code("pals").await.unwrap();
            assert_eq!(
                PromoCode::find_or_fail(friends.id).await.unwrap().code,
                "PALS"
            );

            // ...and a ticket type in another currency than the fee or the code is refused, made
            // or changed, while an event without either may mix currencies...
            let mut ga = ga;
            for refused in [
                ga.update()
                    .price(Money::of("49.00", "EUR").unwrap())
                    .await
                    .map(drop),
                (concert.ticket_types().create())
                    .name("Abroad")
                    .capacity(10)
                    .price(Money::of("49.00", "EUR").unwrap())
                    .await
                    .map(drop),
            ] {
                let refused = refused.unwrap_err();
                assert!(refused.is_invalid_fee(), "{refused}");
                assert!(refused.to_string().contains("in USD"), "{refused}");
            }
            Fee::find_or_fail(card.id)
                .await
                .unwrap()
                .delete()
                .await
                .unwrap();
            let fee = Fee::find_or_fail(booking.id).await.unwrap();
            fee.delete().await.unwrap();
            let refused = ga.update().price(Money::of("49.00", "EUR").unwrap()).await;
            assert!(refused.unwrap_err().is_invalid_promo_code());
            let abroad = Event::create().name("Rust Fest Berlin").await.unwrap();
            (abroad.fees().create())
                .name("Card fee")
                .percent("2.5")
                .await
                .unwrap();
            priced(&abroad, "General admission", 4900).await;
            (abroad.ticket_types().create())
                .name("Abroad")
                .capacity(10)
                .price(Money::of("49.00", "EUR").unwrap())
                .await
                .unwrap();
            let booking = (concert.fees().create())
                .name("Booking fee")
                .amount(usd(150))
                .await
                .unwrap();

            let order = (ga.hold(2).await.unwrap().checkout())
                .with_promo("pals")
                .await
                .unwrap()
                .order;
            assert_eq!(totals(&order), [9800, 1000, 0, 300, 9100]);
            // ...and a fee written past the model is refused at checkout, not charged.
            db::table("ticketing_fees")
                .filter(col("id").eq(booking.id))
                .update(values! { amount: -500 })
                .await
                .unwrap();
            let refused = ga.hold(1).await.unwrap().checkout().await.unwrap_err();
            assert!(refused.is_invalid_fee(), "{refused}");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refunds_of_any_kind_give_back_no_more_tax_or_fees_than_the_order_charged() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = priced(&concert, "General admission", 5000).await;
            (concert.tax_rates().create())
                .name("Sales tax")
                .percent("10")
                .inclusive(false)
                .await
                .unwrap();
            (concert.fees().create())
                .name("Service fee")
                .amount(usd(3000))
                .per_order(true)
                .refundable(false)
                .await
                .unwrap();
            // What an order's refunds gave back, but those the gateway couldn't pay...
            let given = async |order: &Order| {
                let refunds = (order.refunds())
                    .filter(Refund::status.ne(RefundStatus::Failed))
                    .get()
                    .await
                    .unwrap();
                let sum = |part: fn(&Refund) -> i64| refunds.iter().map(part).sum::<i64>();
                [
                    sum(|refund| refund.amount.amount),
                    sum(|refund| refund.tax.amount),
                    sum(|refund| refund.fees.amount),
                ]
            };

            // The tickets, then the fee they kept, as money...
            let (order, _, _) = bought(&cluster, &ga.hold(3).await.unwrap()).await;
            assert_eq!(totals(&order), [15_000, 0, 1500, 3000, 19_500]);
            let tickets = order.refund().await.unwrap();
            assert_eq!((tickets.tax, tickets.fees), (usd(1500), usd(0)));
            let fee = order.refund().amount(usd(3000)).await.unwrap();
            assert_eq!((fee.tax, fee.fees), (usd(0), usd(3000)));
            assert_eq!(given(&order).await, [19_500, 1500, 3000]);

            // ...a ticket, then the rest refunded in the gateway's dashboard...
            let (order, tickets, session) = bought(&cluster, &ga.hold(3).await.unwrap()).await;
            tickets[0].refund().await.unwrap();
            Webhooks::receive(cluster.gateway.refunded_webhook(&session))
                .await
                .unwrap();
            assert_eq!(given(&order).await, [19_500, 1500, 3000]);

            // ...money a little at a time, then a lot, a ticket for an amount, the rest of the
            // tickets, and what's left...
            let (order, tickets, _) = bought(&cluster, &ga.hold(3).await.unwrap()).await;
            for _ in 0..3 {
                order.refund().amount(usd(1)).await.unwrap();
            }
            order.refund().amount(usd(10_000)).await.unwrap();
            tickets[0].refund().amount(usd(1000)).await.unwrap();
            order.refund().await.unwrap();
            let rest = Order::find_or_fail(order.id).await.unwrap();
            let rest = rest.total.subtract(rest.refunded).unwrap();
            order.refund().amount(rest).await.unwrap();
            assert_eq!(given(&order).await, [19_500, 1500, 3000]);

            // ...and a ticket's refund the gateway couldn't pay, then the rest and the fee.
            let (order, tickets, _) = bought(&cluster, &ga.hold(3).await.unwrap()).await;
            tickets[0].refund().await.unwrap();
            let refund_id = cluster.gateway.refunds().last().unwrap().id.clone();
            Webhooks::receive(Webhook {
                id: "evt_refund_failed".into(),
                gateway: "fake".into(),
                kind: "refund.failed".into(),
                event: Some(PaymentEvent::RefundFailed { refund_id }),
            })
            .await
            .unwrap();
            order.refund().await.unwrap();
            order.refund().amount(usd(3000)).await.unwrap();
            assert_eq!(given(&order).await, [19_500, 1500, 3000]);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stripe_gets_a_line_for_each_ticket_fee_and_tax_and_charges_the_total() {
    let cluster = one().await;
    let stripe = with_stripe(&cluster, "testing");
    let (order, form) = stripe
        .scope(async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = priced(&concert, "General admission", 4900).await;
            (concert.tax_rates().create())
                .name("Sales tax")
                .percent("8.875")
                .inclusive(false)
                .await
                .unwrap();
            (concert.fees().create())
                .name("Booking fee")
                .amount(usd(150))
                .await
                .unwrap();
            (concert.promo_codes().create())
                .code("EARLY")
                .percent_off(10)
                .await
                .unwrap();
            let http = client::fake().with(
                "api.stripe.com/v1/checkout/sessions",
                json!({ "id": "cs_taxed", "url": "https://checkout.stripe.com/c/pay/cs_taxed" }),
            );
            let hold = ga.hold(2).await.unwrap();
            let order = hold.checkout().with_promo("EARLY").await.unwrap().order;
            (order, form(http.sent().last().unwrap()))
        })
        .await;
    // $98 less 10%, 2 × $1.50, and 8.875% of $88.20...
    assert_eq!(totals(&order), [9800, 980, 783, 300, 9903]);
    assert_eq!(
        items(&form),
        [
            ("2 × General admission".into(), 1, 8820),
            ("Booking fee".into(), 2, 150),
            ("Sales tax 8.875%".into(), 1, 783),
        ]
    );
    assert_eq!(charged(&form), order.total.to_stripe_amount().unwrap());

    // A payment of the tickets alone, without their tax and fees, pays nothing; the total does.
    let post = async |(signature, body): (String, String)| {
        stripe
            .post("/stripe/webhook")
            .header("content-type", "application/json")
            .header("stripe-signature", signature)
            .body(body)
            .await
            .assert_ok();
    };
    post(completed("evt_short", "cs_taxed", order.id, 8820)).await;
    let status = async || {
        stripe
            .scope(async || Order::find_or_fail(order.id).await.unwrap().status)
            .await
    };
    assert_eq!(status().await, OrderStatus::Pending);
    post(completed("evt_paid", "cs_taxed", order.id, 9903)).await;
    assert_eq!(status().await, OrderStatus::Paid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_package_looks_up_has_an_index() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            // A paid order without tickets, a buyer's orders newest first, a refund by the
            // gateway's id, a ticket type's check-ins and newest holds, an event's tickets by
            // status, and the foreign keys deleting an event goes through...
            let lookups: [(&str, &[&str]); 20] = [
                ("ticketing_orders", &["status", "issued_at", "id"]),
                ("ticketing_orders", &["user_id", "id"]),
                ("ticketing_orders", &["event_id"]),
                ("ticketing_orders", &["ticket_type_id"]),
                ("ticketing_refunds", &["gateway_refund_id"]),
                ("ticketing_refunds", &["order_id"]),
                ("ticketing_tickets", &["ticket_type_id", "checked_in_at"]),
                ("ticketing_tickets", &["event_id", "status"]),
                ("ticketing_tickets", &["refund_id"]),
                ("ticketing_holds", &["ticket_type_id", "id"]),
                ("ticketing_holds", &["event_id"]),
                ("ticketing_idempotency_keys", &["order_id"]),
                ("ticketing_pools", &["event_id"]),
                ("ticketing_ticket_types", &["event_id"]),
                ("ticketing_price_tiers", &["ticket_type_id"]),
                ("ticketing_bundles", &["event_id"]),
                ("ticketing_bundle_items", &["ticket_type_id"]),
                ("ticketing_tax_rates", &["event_id"]),
                ("ticketing_tax_rates", &["ticket_type_id"]),
                ("ticketing_fees", &["event_id"]),
            ];
            let connection = db::default_connection().unwrap();
            let mut missing = Vec::new();
            for (table, columns) in lookups {
                let indexes = connection.schema().indexes(table).await.unwrap();
                // ...each by an index that starts with its columns.
                if !indexes.iter().any(|index| {
                    index.columns.len() >= columns.len()
                        && index.columns.iter().zip(columns).all(|(a, b)| a == b)
                }) {
                    missing.push((table, columns));
                }
            }
            assert!(missing.is_empty(), "no index for {missing:?}");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_item_the_sweeper_cant_handle_doesnt_stop_the_rest() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let stuck = ga.hold(1).await.unwrap();
            run_out(stuck.id).await;
            let paid = ga.hold(2).await.unwrap().pay(Payment::offline("cash"));
            let paid = paid.await.unwrap();
            // Ending the hold offers its stock to the waitlist, which fails until it's fixed...
            let broken = Arc::new(AtomicBool::new(true));
            let failing = Arc::clone(&broken);
            db::manager().before_executing(move |query| {
                if failing.load(Ordering::SeqCst)
                    && query.sql.contains("ticketing_waitlist_entries")
                {
                    Err(laravel::Error::msg("the waitlist is broken"))
                } else {
                    Ok(())
                }
            });

            // ...and the sweeper goes on to the order the hold doesn't touch...
            let sweep = Tickets::sweep().await.unwrap();
            assert_eq!(
                (sweep.expired_holds, sweep.failed, sweep.reissued),
                (0, 1, 1)
            );
            assert_eq!(paid.order().tickets().count().await.unwrap(), 2);
            assert_eq!(
                stuck.fresh().await.unwrap().unwrap().status,
                HoldStatus::Active
            );
            // ...and ends the hold once it can.
            broken.store(false, Ordering::SeqCst);
            let sweep = Tickets::sweep().await.unwrap();
            assert_eq!((sweep.expired_holds, sweep.failed), (1, 0));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_waitlist_offers_by_the_ticket_type_as_it_is_not_as_its_caller_loaded_it() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let kai = user("Kai").await;
            let (_concert, ga) = concert(10).await;
            fresh(&ga).await.update().max_per_order(4).await.unwrap();

            // `ga` was loaded before staff changed it, as a hold's end or a refund may have
            // loaded it before their transaction waited for the change...
            let entry = ga.waitlist().join(&kai).quantity(2).await.unwrap();
            assert_eq!(entry.status, WaitlistStatus::Offered);
            assert_eq!(entry.hold().await.unwrap().unwrap().quantity, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waitlist_offer_keeps_to_a_max_per_order_lowered_after_its_entry_joined() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (taylor, jess, sam) = (user("Taylor").await, user("Jess").await, user("Sam").await);
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(10).for_user(&taylor).await.unwrap();
            let jess_entry = ga.waitlist().join(&jess).quantity(6).await.unwrap();
            let sam_entry = ga.waitlist().join(&sam).quantity(2).await.unwrap();
            fresh(&ga).await.update().max_per_order(4).await.unwrap();

            run_out(hold.id).await;
            Tickets::sweep().await.unwrap();
            assert_eq!(
                jess_entry.fresh().await.unwrap().unwrap().status,
                WaitlistStatus::Expired,
                "6 is more than one order may have now"
            );
            let offered = sam_entry.fresh().await.unwrap().unwrap();
            assert_eq!(offered.status, WaitlistStatus::Offered);
            assert_eq!(offered.hold().await.unwrap().unwrap().quantity, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_that_ended_unpaid_isnt_checked_out_again_and_a_paid_one_gives_its_order() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let expired = ga.hold(1).await.unwrap();
            expired.checkout().await.unwrap();
            run_out(expired.id).await;
            Tickets::sweep().await.unwrap();
            assert_eq!(
                refused(expired.checkout().await),
                Error::HoldClosed {
                    hold: expired.id,
                    status: "expired".into()
                },
                "its checkout session is dead"
            );

            let released = ga.hold(1).await.unwrap();
            released.checkout().await.unwrap();
            released.clone().release().await.unwrap();
            assert_eq!(
                refused(released.checkout().await),
                Error::HoldClosed {
                    hold: released.id,
                    status: "released".into()
                }
            );

            // A paid one's checkout is the repeat it was, cancelled since or not...
            let paid = ga.hold(1).await.unwrap();
            let bought = buy(&cluster, &paid).await;
            let again = paid.checkout().await.unwrap();
            assert_eq!(
                (again.order.id, again.session_id, again.order.status),
                (bought.order.id, bought.session_id, OrderStatus::Paid)
            );
            again.order.cancel().await.unwrap();
            assert_eq!(
                paid.checkout().await.unwrap().order.status,
                OrderStatus::Cancelled
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seats_past_the_best_read_first_are_read_a_page_at_a_time_not_all_at_once() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, reserved, stalls) = common::seated(10, 10).await;
            let mut back = seat(&stalls, "J", "5").await;
            update!(back { accessible: true }).await.unwrap();
            // The best 16 have no accessible seat, so the hold reads on, under the ticket
            // type's row lock, where it read every seat on sale...
            let unbounded = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&unbounded);
            db::manager().listen(move |query| {
                let sql = query.sql.to_lowercase().replace(['`', '"'], "");
                if sql.contains("from ticketing_event_seats as es")
                    && sql.contains("order by es.rank")
                    && !sql.contains(" limit ")
                {
                    seen.store(true, Ordering::SeqCst);
                }
            });

            let hold = reserved.hold(2).accessible().await.unwrap();
            assert_eq!(
                labels(&hold).await,
                ["Stalls, row J, seat 5", "Stalls, row J, seat 6"]
            );
            assert!(
                !unbounded.load(Ordering::SeqCst),
                "the hold read every seat on sale"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stats_count_an_events_ticket_types_together_not_one_by_one() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let kai = user("Kai").await;
            let (concert, ga) = concert(3).await;
            for name in ["VIP", "Balcony", "Lawn"] {
                (concert.ticket_types().create().name(name))
                    .capacity(10)
                    .price(usd(4900))
                    .await
                    .unwrap();
            }
            let paid = ga.hold(2).await.unwrap().pay(Payment::offline("cash"));
            let tickets = paid.await.unwrap().issue().await.unwrap();
            concert
                .check_in(&tickets[0].qr_code().unwrap())
                .await
                .unwrap();
            let _held = ga.hold(1).await.unwrap();
            ga.waitlist().join(&kai).await.unwrap();
            let counting = Arc::new(AtomicBool::new(false));
            let counts = Arc::new(AtomicU64::new(0));
            let (on, seen) = (Arc::clone(&counting), Arc::clone(&counts));
            db::manager().listen(move |query| {
                if on.load(Ordering::SeqCst) && query.sql.to_lowercase().contains("count(") {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            });

            counting.store(true, Ordering::SeqCst);
            let stats = Tickets::stats(&concert).await.unwrap();
            counting.store(false, Ordering::SeqCst);
            let of = |stats: &Stats| (stats.checked_in, stats.active_holds, stats.waiting);
            assert_eq!(
                stats.iter().map(of).collect::<Vec<_>>(),
                [(1, 1, 1), (0, 0, 0), (0, 0, 0), (0, 0, 0)]
            );
            assert_eq!(
                counts.load(Ordering::SeqCst),
                3,
                "a count of each for all four, not of each for each"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundles_parts_and_an_orders_tickets_are_read_and_written_together_not_one_by_one() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            ga.price_tiers()
                .create()
                .name("Early bird")
                .price(usd(3900))
                .ends_at(hours(2))
                .await
                .unwrap();
            let (_, weekend, _) = common::weekend(10, 10).await;
            let recording = Arc::new(AtomicBool::new(false));
            let statements = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (on, seen) = (Arc::clone(&recording), Arc::clone(&statements));
            db::manager().listen(move |query| {
                if on.load(Ordering::SeqCst) {
                    let sql = query.sql.to_lowercase().replace(['`', '"'], "");
                    seen.lock().unwrap().push(sql);
                }
            });
            // Recording on clears what was recorded, and off gives it back...
            let record = |on: bool| {
                recording.store(on, Ordering::SeqCst);
                std::mem::take(&mut *statements.lock().unwrap())
            };
            let count = |statements: &[String], matching: &dyn Fn(&str) -> bool| {
                statements.iter().filter(|sql| matching(sql)).count()
            };

            record(true);
            assert_eq!(ga.hold(2).await.unwrap().subtotal, usd(7800));
            let tiered = record(false);
            assert_eq!(
                count(&tiered, &|sql| sql.contains("ticketing_price_tiers")),
                1,
                "a tiered price is read in one statement"
            );

            let paid = weekend.hold(2).await.unwrap().pay(Payment::offline("cash"));
            let paid = paid.await.unwrap();
            record(true);
            let tickets = paid.issue().await.unwrap();
            let issue = record(false);
            assert_eq!(tickets.len(), 6);
            let inserts = |table: &str| {
                let into = format!(" into {table} ");
                count(&issue, &|sql| sql.starts_with("insert") && sql.contains(&into))
            };
            assert_eq!(
                (inserts("ticketing_tickets"), inserts("ticketing_outbox")),
                (1, 1),
                "six tickets and their events are inserted in one statement each"
            );

            let order = Order::find_or_fail(tickets[0].order_id).await.unwrap();
            record(true);
            order.refund().tickets(&tickets[..1]).await.unwrap();
            let refund = record(false);
            let returned = count(&refund, &|sql| {
                sql.contains("count(") && sql.contains("from ticketing_tickets")
            });
            let restocked = (refund.iter())
                .position(|sql| sql.contains("set sold = sold -"))
                .unwrap();
            let read = count(&refund[..restocked], &|sql| {
                sql.starts_with("select") && sql.contains("from ticketing_ticket_types")
            });
            assert_eq!(
                (returned, read),
                (1, 1),
                "the three parts' returned tickets are counted, and their ticket types read, in one statement"
            );
        })
        .await;
}
