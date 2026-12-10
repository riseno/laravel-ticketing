//! Each feature's happy path, and every refusal, on one instance.

mod common;

use common::{
    Cluster, WEBHOOK_SECRET, buy, cluster, cluster_with, concert, configure, fresh, outbox,
    refused, run_out, user,
};
use laravel::db::{self, col, values};
use laravel::event;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_ticketing::prelude::*;
use laravel_ticketing::{
    FakeGateway, HoldStatus, Inbox, OrderPaid, OrderRefunded, OrderStatus, Outbox, Payment,
    PaymentGateway, Received, RefundIssued, RefundStatus, Stripe, TicketCheckedIn, TicketIssued,
    TicketStatus, TicketsHeld, WaitlistOffered, WaitlistStatus, Webhooks, sign_stripe_webhook,
};
use serde_json::json;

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

            let hold = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            assert_eq!((hold.quantity, hold.status), (2, HoldStatus::Active));
            assert_eq!(hold.unit_price, Money::usd(4900));
            assert_eq!((fresh(&ga).await.held, fresh(&ga).await.sold), (2, 0));
            assert_eq!(taylor.holds().await.unwrap().len(), 1);

            let checkout = hold.checkout().await.unwrap();
            assert!(
                checkout
                    .url
                    .starts_with("http://tickets.test/ticketing/fake-checkout/cs_fake_")
            );
            assert_eq!(checkout.order.total, Money::usd(9800));
            assert_eq!(cluster.gateway.sessions().len(), 1);

            assert_eq!(
                cluster.gateway.pay(&checkout.session_id).await.unwrap(),
                Received::Handled
            );
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert!(order.paid_at.is_some());
            let tickets = taylor.tickets().await.unwrap();
            assert_eq!(tickets.len(), 2);
            assert!(
                tickets
                    .iter()
                    .all(|ticket| ticket.status == TicketStatus::Valid)
            );
            assert_eq!((fresh(&ga).await.held, fresh(&ga).await.sold), (0, 2));
            assert!(taylor.holds().await.unwrap().is_empty());
            assert_eq!(taylor.orders().await.unwrap()[0].id, order.id);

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
async fn a_hold_for_more_than_is_left_is_sold_out() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(3).await;
            let _first = Tickets::hold(&ga, 2).await.unwrap();

            let error = refused(Tickets::hold(&ga, 2).await);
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
                refused(Tickets::hold(&ga, 0).await),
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
                    .price(Money::usd(4900))
                    .pool(&venue)
                    .await
                    .unwrap()
            };
            let (ga, vip) = (make("GA").await, make("VIP").await);

            let _ga = Tickets::hold(&ga, 2).await.unwrap();
            assert_eq!(
                refused(Tickets::hold(&vip, 2).await),
                Error::SoldOut {
                    ticket_type: "VIP".into(),
                    requested: 2,
                    available: 1
                }
            );
            let _vip = Tickets::hold(&vip, 1).await.unwrap();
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
                    .price(Money::usd(1500))
                    .slot_starts_at(hours(starts))
                    .slot_ends_at(hours(starts + 1))
                    .await
                    .unwrap()
            };
            let (ten, eleven) = (slot(10, 1).await, slot(11, 5).await);

            let _ten = Tickets::hold(&ten, 1).await.unwrap();
            assert!(matches!(
                refused(Tickets::hold(&ten, 1).await),
                Error::SoldOut { .. }
            ));
            let _eleven = Tickets::hold(&eleven, 1).await.unwrap();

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
                .price(Money::usd(3900))
                .ends_at(hours(2))
                .await
                .unwrap();
            ga.price_tiers()
                .create()
                .name("Regular")
                .price(Money::usd(4900))
                .starts_at(hours(2))
                .await
                .unwrap();
            assert_eq!(ga.current_price().await.unwrap(), Some(Money::usd(3900)));
            let hold = Tickets::hold(&ga, 2).await.unwrap();
            assert_eq!(hold.subtotal(), Money::usd(7800));

            let later = concert
                .ticket_types()
                .create()
                .name("Door")
                .capacity(10)
                .price(Money::usd(5900))
                .await
                .unwrap();
            later
                .price_tiers()
                .create()
                .name("At the door")
                .price(Money::usd(5900))
                .starts_at(hours(5))
                .await
                .unwrap();
            assert_eq!(
                refused(Tickets::hold(&later, 1).await),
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
                .price(Money::usd(4900))
                .max_per_user(2)
                .await
                .unwrap();
            let vip = concert
                .ticket_types()
                .create()
                .name("VIP")
                .capacity(10)
                .price(Money::usd(14900))
                .await
                .unwrap();

            let hold = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            assert_eq!((hold.user_id, hold.quantity), (Some(taylor.id), 2));
            assert_eq!(hold.unit_price, Money::usd(4900));
            assert!(hold.expires_at > laravel::now().plus(9.minutes()).timestamp());
            assert_eq!(
                refused(Tickets::hold(&ga, 1).for_user(&taylor).await),
                Error::UserLimitExceeded {
                    ticket_type: "GA".into(),
                    max: 2,
                    already: 2
                }
            );
            assert_eq!(
                refused(Tickets::hold(&vip, 2).for_user(&taylor).await),
                Error::EventLimitExceeded {
                    event: "Rust Fest".into(),
                    max: 3,
                    already: 2
                }
            );
            assert_eq!(
                refused(Tickets::hold(&ga, 3).for_user(&abigail).await),
                Error::SoldOut {
                    ticket_type: "GA".into(),
                    requested: 3,
                    available: 2
                }
            );
            vip.price_tiers()
                .create()
                .name("Later")
                .price(Money::usd(9900))
                .starts_at(hours(5))
                .await
                .unwrap();
            assert!(Tickets::hold(&vip, 1).await.unwrap_err().is_not_on_sale());

            // A refusal took nothing, though the batch it was in was committed...
            assert_eq!((fresh(&ga).await.held, fresh(&vip).await.held), (2, 0));
            let counted: Vec<i64> = db::table("ticketing_purchases")
                .filter(col("user_id").eq(taylor.id))
                .order_by("ticket_type_id")
                .pluck("quantity")
                .await
                .unwrap();
            assert_eq!(counted, [2, 0]);
            assert_eq!(outbox("TicketsHeld").await, 1);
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
                        .price(Money::usd(4900))
                        .pool(&venue)
                        .await
                        .unwrap(),
                );
            }
            let late = Tickets::hold(&types[0], 2).await.unwrap();
            let checkout = late.checkout().await.unwrap();
            run_out(late.id).await;
            Tickets::sweep().await.unwrap();
            let _someone_else = Tickets::hold(&types[1], 2).await.unwrap();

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
                .amount_off(500)
                .expires_at(hours(-1))
                .await
                .unwrap();

            let first = Tickets::hold(&ga, 2).await.unwrap();
            let checkout = first.checkout().with_promo("Early").await.unwrap();
            assert_eq!(checkout.order.discount, Money::usd(1960));
            assert_eq!(checkout.order.total, Money::usd(7840));

            let second = Tickets::hold(&ga, 1).await.unwrap();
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
            assert_eq!(plain.order.total, Money::usd(4900));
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
            let hold = Tickets::hold(&ga, 1).await.unwrap();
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

            let next = Tickets::hold(&ga, 1).await.unwrap();
            assert_eq!(
                next.checkout()
                    .with_promo("ONE")
                    .await
                    .unwrap()
                    .order
                    .discount,
                Money::usd(2450)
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
                .price(Money::usd(4900))
                .max_per_order(4)
                .max_per_user(3)
                .await
                .unwrap();

            assert_eq!(
                refused(Tickets::hold(&ga, 5).for_user(&taylor).await),
                Error::OrderLimitExceeded {
                    ticket_type: "GA".into(),
                    max: 4
                }
            );
            let first = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            assert_eq!(
                refused(Tickets::hold(&ga, 2).for_user(&taylor).await),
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
            let _again = Tickets::hold(&ga, 3).for_user(&taylor).await.unwrap();
            let _anyone = Tickets::hold(&ga, 4).await.unwrap();
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn holds_end_by_the_sweeper_or_by_release_and_give_their_stock_back() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let short = Tickets::hold(&ga, 2).expires_in(1.hour()).await.unwrap();
            let released = Tickets::hold(&ga, 3).await.unwrap();
            let kept = Tickets::hold(&ga, 1).await.unwrap();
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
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

            let another = Tickets::hold(&ga, 1).await.unwrap();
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            let paid = cluster.gateway.paid(&checkout.session_id);
            assert_eq!(
                Webhooks::receive(paid.clone()).await.unwrap(),
                Received::Handled
            );
            assert_eq!(Webhooks::receive(paid).await.unwrap(), Received::Duplicate);
            assert_eq!(checkout.order.tickets().count().await.unwrap(), 2);
            assert_eq!(outbox("OrderPaid").await, 1);

            let abandoned = Tickets::hold(&ga, 3).await.unwrap();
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
            let hold = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            let checkout = hold.checkout().await.unwrap();
            run_out(hold.id).await;
            Tickets::sweep().await.unwrap();
            assert_eq!(fresh(&ga).await.held, 0);

            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(taylor.tickets().await.unwrap().len(), 2);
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
            let late = Tickets::hold(&ga, 2).await.unwrap();
            let checkout = late.checkout().await.unwrap();
            run_out(late.id).await;
            Tickets::sweep().await.unwrap();
            let _someone_else = Tickets::hold(&ga, 2).await.unwrap();

            cluster.gateway.pay(&checkout.session_id).await.unwrap();
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Refunded);
            assert_eq!(order.refund_reason.as_deref(), Some("payment_after_expiry"));
            assert!(order.refunded_at.is_some());
            assert_eq!(order.tickets().count().await.unwrap(), 0);
            let refunds = cluster.gateway.refunds();
            assert_eq!(refunds.len(), 1);
            assert_eq!(refunds[0].amount, Money::usd(9800));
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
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
            let hold = Tickets::hold(&ga, 1).for_user(&taylor).await.unwrap();
            buy(&cluster, &hold).await;
            let ticket = &taylor.tickets().await.unwrap()[0];
            let payload = ticket.qr_code().unwrap();
            assert!(payload.starts_with(&format!("T1.{}.", ticket.id)));

            let mut forged = payload.clone();
            let last = forged.pop().unwrap();
            forged.push(if last == '0' { '1' } else { '0' });
            assert_eq!(
                refused(Tickets::check_in(&forged).await),
                Error::InvalidTicket
            );
            assert_eq!(
                refused(Tickets::check_in("hello").await),
                Error::InvalidTicket
            );
            let elsewhere = Event::create().name("Other").await.unwrap();
            assert_eq!(
                refused(Tickets::check_in(&payload).for_event(&elsewhere).await),
                Error::WrongEvent { ticket: ticket.id }
            );

            let admitted = Tickets::check_in(&payload)
                .at_gate("A")
                .for_event(&concert)
                .await
                .unwrap();
            assert_eq!(admitted.checked_in_gate.as_deref(), Some("A"));
            let at = admitted.checked_in_at.unwrap();
            assert_eq!(
                refused(Tickets::check_in(&payload).at_gate("B").await),
                Error::AlreadyCheckedIn {
                    at,
                    gate: Some("A".into())
                }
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
            let (_concert, ga) = concert(10).await;
            let hold = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            buy(&cluster, &hold).await;
            let tickets = taylor.tickets().await.unwrap();
            let old = tickets[0].qr_code().unwrap();

            let moved = tickets[0].transfer_to(&jess).await.unwrap();
            assert_eq!(moved.user_id, Some(jess.id));
            assert_eq!(jess.tickets().await.unwrap().len(), 1);
            assert_eq!(taylor.tickets().await.unwrap().len(), 1);
            assert_eq!(refused(Tickets::check_in(&old).await), Error::InvalidTicket);
            assert_eq!(
                refused(tickets[0].transfer_to(&taylor).await),
                Error::NotTheHolder { ticket: moved.id },
                "the stale copy says Taylor holds it"
            );
            Tickets::check_in(&moved.qr_code().unwrap()).await.unwrap();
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
            let (_concert, ga) = concert(10).await;
            let hold = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            let checkout = buy(&cluster, &hold).await;
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();

            let refund = order.refund().await.unwrap();
            assert_eq!(
                (refund.status, refund.amount, refund.quantity),
                (RefundStatus::Refunded, Money::usd(9800), 2)
            );
            let refunded = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (refunded.status, refunded.refund_reason.as_deref()),
                (OrderStatus::Refunded, Some("requested"))
            );
            assert_eq!(refunded.refunded, Money::usd(9800));
            assert!(taylor.tickets().await.unwrap().is_empty());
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

            let used = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            let used = Order::find_or_fail(buy(&cluster, &used).await.order.id)
                .await
                .unwrap();
            let ticket = used.tickets().first().await.unwrap().unwrap();
            Tickets::check_in(&ticket.qr_code().unwrap()).await.unwrap();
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
            let hold = Tickets::hold(&ga, 1).await.unwrap();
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
async fn cancelling_voids_the_tickets_without_a_refund_and_a_box_office_sale_issues_them() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = Tickets::hold(&ga, 2).await.unwrap();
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
                refused(Tickets::check_in(&ticket.qr_code().unwrap()).await),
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
            let hold = Tickets::hold(&ga, 2).for_user(&taylor).await.unwrap();
            assert!(matches!(
                refused(Tickets::hold(&ga, 1).await),
                Error::SoldOut { .. }
            ));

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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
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
            let (_concert, ga) = concert(2).await;
            let late = Tickets::hold(&ga, 2).await.unwrap();
            run_out(late.id).await;
            Tickets::sweep().await.unwrap();
            let _resold = Tickets::hold(&ga, 2).await.unwrap();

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
            assert!(
                cluster.gateway.refunds().is_empty(),
                "cash goes back at the till"
            );
            assert_eq!((fresh(&ga).await.sold, fresh(&ga).await.held), (0, 2));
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
            let (_concert, ga) = concert(1).await;
            let sold_out = Tickets::hold(&ga, 2).await.unwrap_err();
            assert!(sold_out.is_sold_out());
            assert!(!sold_out.is_user_limit_exceeded() && !sold_out.is_invalid_quantity());
            assert!(
                Tickets::hold(&ga, 0)
                    .await
                    .unwrap_err()
                    .is_invalid_quantity()
            );
            assert!(
                Tickets::check_in("T1.1.x.00")
                    .await
                    .unwrap_err()
                    .is_invalid_ticket()
            );
            let hold = Tickets::hold(&ga, 1).await.unwrap();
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
                    .price(Money::usd(4900))
            };
            let ga = create("GA").max_per_user(3).await.unwrap();
            let vip = create("VIP").await.unwrap();

            let three = Tickets::hold(&ga, 3).for_user(&taylor).await.unwrap();
            assert_eq!(
                refused(Tickets::hold(&ga, 1).for_user(&taylor).await),
                Error::UserLimitExceeded {
                    ticket_type: "GA".into(),
                    max: 3,
                    already: 3
                },
                "the type's limit still holds"
            );
            let one_vip = Tickets::hold(&vip, 1).for_user(&taylor).await.unwrap();
            let over = Tickets::hold(&vip, 1).for_user(&taylor).await.unwrap_err();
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
            let _jess = Tickets::hold(&vip, 4).for_user(&jess).await.unwrap();
            let _anyone = Tickets::hold(&vip, 10).await.unwrap();

            three.release().await.unwrap();
            let bought_vip = Tickets::hold(&vip, 3).for_user(&taylor).await.unwrap();
            let (_order, tickets, _session) = bought(&cluster, &bought_vip).await;
            tickets[0].refund().await.unwrap();
            let _again = Tickets::hold(&ga, 1).for_user(&taylor).await.unwrap();
            assert!(
                Tickets::hold(&ga, 1)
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
                .amount_off(100)
                .await
                .unwrap();
            let hold = Tickets::hold(&ga, 3).for_user(&taylor).await.unwrap();
            hold.checkout().with_promo("ODD").await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;
            assert_eq!(order.total, Money::usd(14600));
            ga.waitlist().join(&jess).await.unwrap();

            let refund = tickets[0].refund().await.unwrap();
            assert_eq!(
                (refund.status, refund.amount.clone(), refund.quantity),
                (RefundStatus::Refunded, Money::usd(4866), 1)
            );
            let sent = cluster.gateway.refunds();
            assert_eq!(sent.len(), 1);
            assert_eq!(
                (sent[0].amount.clone(), sent[0].idempotency_key.clone()),
                (Money::usd(4866), format!("ticketing-refund-{}", refund.id))
            );
            let ticket = tickets[0].fresh().await.unwrap().unwrap();
            assert_eq!(
                (ticket.status, ticket.refund_id),
                (TicketStatus::Refunded, Some(refund.id))
            );
            assert_eq!(taylor.tickets().await.unwrap().len(), 2);
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refunded.clone()),
                (OrderStatus::Paid, Money::usd(4866))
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
            assert_eq!((rest.amount.clone(), rest.quantity), (Money::usd(9734), 2));
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (order.status, order.refunded.clone()),
                (OrderStatus::Refunded, Money::usd(14600)),
                "the shares add up to the total"
            );
            assert_eq!(order.refunds().count().await.unwrap(), 2);

            let events = event::fake();
            Outbox::publish().await.unwrap();
            events.assert_dispatched_where::<RefundIssued>(|issued| {
                issued.ticket_ids == [tickets[0].id] && issued.amount == Money::usd(4866)
            });
            events.assert_dispatched_where::<RefundIssued>(|issued| {
                issued.ticket_ids == [tickets[1].id, tickets[2].id]
            });
            events.assert_dispatched_where::<OrderRefunded>(|refunded| {
                refunded.amount == Money::usd(14600) && refunded.reason == "requested"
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;

            let goodwill = order.refund().amount(Money::usd(1000)).await.unwrap();
            assert_eq!(
                (goodwill.status, goodwill.quantity),
                (RefundStatus::Refunded, 0)
            );
            assert!(goodwill.tickets().get().await.unwrap().is_empty());
            assert_eq!(fresh(&ga).await.sold, 2, "the tickets stay sold");
            assert_eq!(
                refused(order.refund().amount(Money::usd(9000)).await),
                Error::RefundTooLarge {
                    order: order.id,
                    requested: Money::usd(9000),
                    refundable: Money::usd(8800)
                }
            );
            for wrong in [
                order.refund().amount(Money::eur(100)),
                order.refund().amount(Money::usd(0)),
                order.refund().tickets(&[]),
            ] {
                assert!(matches!(refused(wrong.await), Error::InvalidRefund { .. }));
            }
            let other = Tickets::hold(&ga, 1).await.unwrap();
            let (_other, others, _session) = bought(&cluster, &other).await;
            assert!(matches!(
                refused(order.refund().tickets(&others).await),
                Error::InvalidRefund { .. }
            ));

            let first = tickets[0].refund().await.unwrap();
            assert_eq!(first.amount, Money::usd(4900));
            let second = tickets[1].refund().await.unwrap();
            assert_eq!(second.amount, Money::usd(3900), "capped at what was left");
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

            let fee = others[0].refund().amount(Money::usd(4400)).await.unwrap();
            assert_eq!((fee.amount, fee.quantity), (Money::usd(4400), 1));
            assert_eq!(fresh(&ga).await.sold, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ticket_used_at_the_door_stays_and_its_order_refunds_the_rest() {
    let cluster = one().await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = Tickets::hold(&ga, 2).await.unwrap();
            let (order, tickets, _session) = bought(&cluster, &hold).await;
            Tickets::check_in(&tickets[0].qr_code().unwrap())
                .await
                .unwrap();
            let used = Error::TicketsUsed {
                order: order.id,
                action: "refunded",
            };
            assert_eq!(refused(tickets[0].refund().await), used);
            assert_eq!(refused(order.refund().await), used);
            let refund = order.refund().tickets(&tickets[1..]).await.unwrap();
            assert_eq!(refund.amount, Money::usd(4900));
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
            let (order, tickets, session) = bought(&cluster, &hold).await;
            let gateway = &cluster.gateway;
            tickets[0].refund().await.unwrap();

            // The gateway's word for the package's own refund adds nothing...
            Webhooks::receive(gateway.partly_refunded_webhook(&session, Money::usd(4900)))
                .await
                .unwrap();
            assert_eq!(order.refunds().count().await.unwrap(), 1);

            Webhooks::receive(gateway.partly_refunded_webhook(&session, Money::usd(6900)))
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
                (Money::usd(2000), 0, RefundStatus::Refunded)
            );
            assert_eq!(
                tickets[1].fresh().await.unwrap().unwrap().status,
                TicketStatus::Valid,
                "a partial refund in the dashboard is of money"
            );
            // An older total arriving late adds nothing either...
            Webhooks::receive(gateway.partly_refunded_webhook(&session, Money::usd(4900)))
                .await
                .unwrap();
            assert_eq!(order.refunds().count().await.unwrap(), 2);

            Webhooks::receive(gateway.refunded_webhook(&session))
                .await
                .unwrap();
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(
                (
                    order.status,
                    order.refunded.clone(),
                    order.refund_reason.as_deref()
                ),
                (OrderStatus::Refunded, Money::usd(9800), Some("gateway"))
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
            let hold = Tickets::hold(&ga, 2).await.unwrap();
            let (order, _tickets, _session) = bought(&cluster, &hold).await;
            let http = client::fake().with("api.stripe.com/v1/refunds", json!({ "id": "re_1" }));
            let stripe = Stripe::new("sk_test_123");
            let id = stripe
                .refund(&order, &Money::usd(1500), "ticketing-refund-7")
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
        })
        .await;
}
