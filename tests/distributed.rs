//! Races between servers: several `Application`s in one process, each with its own pool, clock
//! and batcher, sharing one database and nothing else.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{
    Cluster, FakeStripe, User, cluster, cluster_with, concert, forget_session, fresh, outbox,
    run_out, usd, user, with_stripe,
};
use laravel::db::{self, col, values};
use laravel::event::Event as Dispatched;
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_ticketing::prelude::*;
use laravel_ticketing::{
    EventSeat, HoldRecord, HoldStatus, Inbox, OrderStatus, Outbox, Payment, Received, RefundStatus,
    TicketIssued, TicketsHeld, WaitingRoom, Webhook, Webhooks, consistent,
};

/// Every result of `work`, run once for each of `n` buyers, spread over the cluster's servers,
/// all at once.
async fn race<T: Send + 'static>(
    cluster: &Cluster,
    n: usize,
    work: impl Fn(usize) -> std::pin::Pin<Box<dyn Future<Output = T> + Send>>,
) -> Vec<T> {
    let tasks: Vec<_> = (0..n)
        .map(|i| {
            let app = cluster.apps[i % cluster.apps.len()].clone();
            let job = work(i);
            tokio::spawn(async move { app.scope(async || job.await).await })
        })
        .collect();
    let mut results = Vec::with_capacity(n);
    for task in tasks {
        results.push(task.await.expect("a buyer panicked"));
    }
    results
}

/// Hundreds of buyers on three servers for the last `capacity` tickets.
async fn rush(batching: [bool; 3]) {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", batching[i].to_string())
    })
    .await;
    let (_concert, ga) = cluster.on(0, async || concert(25).await).await;
    let ga = Arc::new(ga);

    let results = race(&cluster, 300, |_| {
        let ga = Arc::clone(&ga);
        Box::pin(async move { ga.hold(1).await.map(|hold| hold.id) })
    })
    .await;

    let held = results.iter().filter(|result| result.is_ok()).count();
    let sold_out = results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .filter(|error| matches!(Error::from_laravel(error), Some(Error::SoldOut { .. })))
        .count();
    let other: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .filter(|error| !matches!(Error::from_laravel(error), Some(Error::SoldOut { .. })))
        .map(ToString::to_string)
        .collect();
    assert!(other.is_empty(), "unexpected failures: {other:?}");
    assert_eq!((held, sold_out), (25, 275));
    cluster
        .on(1, async || {
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
            assert_eq!(fresh(&ga).await.held, 25);
            assert_eq!(outbox("TicketsHeld").await, 25);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hundreds_of_buyers_on_three_servers_get_exactly_the_last_tickets() {
    rush([false, false, false]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_rush_with_every_server_batching_its_holds() {
    rush([true, true, true]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_rush_with_some_servers_batching_and_some_not() {
    rush([true, false, true]).await;
}

const TYPES: &str = "ticketing_ticket_types";

/// Lock the rows of `table` that `rows` picks on server 1 for `held_for`, as a long transaction
/// there would, so holds made meanwhile queue up behind them; returns once they're locked.
async fn lock_on_server_1(
    cluster: &Cluster,
    table: &'static str,
    rows: db::Condition,
    held_for: Duration,
) -> tokio::task::JoinHandle<laravel::Result<()>> {
    let locked = Arc::new(tokio::sync::Notify::new());
    let blocker = {
        let (app, locked) = (cluster.apps[1].clone(), Arc::clone(&locked));
        tokio::spawn(async move {
            app.scope(async || {
                db::transaction(async |_| {
                    db::table(table)
                        .filter(rows)
                        .update(values! { id: col("id") })
                        .await?;
                    locked.notify_one();
                    tokio::time::sleep(held_for).await;
                    Ok(())
                })
                .await
            })
            .await
        })
    };
    locked.notified().await;
    blocker
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_that_runs_out_shares_what_is_left_in_the_order_its_holds_came() {
    let cluster = cluster_with(2, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i == 0).to_string())
    })
    .await;
    let (ga, buyers) = cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let ga = concert
                .ticket_types()
                .create()
                .name("GA")
                .capacity(5)
                .price(usd(4900))
                .max_per_user(2)
                .await
                .unwrap();
            let mut buyers = Vec::new();
            for name in ["Taylor", "Abigail", "Jess"] {
                buyers.push(user(name).await);
            }
            (ga, buyers)
        })
        .await;
    let (ga, buyers) = (Arc::new(ga), Arc::new(buyers));

    // Server 1 keeps the ticket type's row locked while server 0's holds queue up behind it...
    let blocker =
        lock_on_server_1(&cluster, TYPES, col("id").eq(ga.id), Duration::from_secs(1)).await;
    // Who holds, how many, for how many minutes: Taylor, Abigail, Taylor again, Jess, two guests.
    let asks = [
        (Some(0), 2, 10),
        (Some(1), 4, 10),
        (Some(0), 1, 10),
        (Some(2), 2, 10),
        (None, 1, 1),
        (None, 1, 10),
    ];
    let mut holds = Vec::new();
    for (buyer, quantity, minutes) in asks {
        let (app, ga, buyers) = (
            cluster.apps[0].clone(),
            Arc::clone(&ga),
            Arc::clone(&buyers),
        );
        holds.push(tokio::spawn(async move {
            app.scope(async || {
                let hold = ga.hold(quantity).expires_in(minutes.minutes());
                match buyer {
                    Some(buyer) => hold.for_user(&buyers[buyer]).await,
                    None => hold.await,
                }
            })
            .await
        }));
        // So they reach the writer in this order, with room for a slow runner...
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for hold in holds {
        results.push(hold.await.unwrap());
    }

    let held: Vec<_> = results
        .iter()
        .map(|result| {
            result
                .as_ref()
                .map(|hold| (hold.user_id, hold.quantity))
                .ok()
        })
        .collect();
    let (taylor, jess) = (buyers[0].id, buyers[2].id);
    assert_eq!(
        held,
        [
            Some((Some(taylor), 2)),
            None,
            None,
            Some((Some(jess), 2)),
            Some((None, 1)),
            None
        ]
    );
    let refusals: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().err().map(common::error))
        .collect();
    assert!(
        matches!(
            refusals.as_slice(),
            [
                Error::SoldOut {
                    requested: 4,
                    available: 3,
                    ..
                },
                Error::UserLimitExceeded {
                    max: 2,
                    already: 2,
                    ..
                },
                Error::SoldOut {
                    requested: 1,
                    available: 0,
                    ..
                },
            ]
        ),
        "{refusals:?}"
    );
    let (soon, later) = (
        &results[4].as_ref().unwrap().expires_at,
        &results[3].as_ref().unwrap().expires_at,
    );
    assert!(
        soon < later,
        "each hold keeps its own length: {soon} {later}"
    );
    cluster
        .on(1, async || {
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
            assert_eq!(fresh(&ga).await.held, 5);
            assert_eq!(outbox("TicketsHeld").await, 3);
            for (buyer, counted) in [(0, 2), (1, 0), (2, 2)] {
                let quantity: Option<i64> = db::table("ticketing_purchases")
                    .filter(col("user_id").eq(buyers[buyer].id))
                    .value("quantity")
                    .await
                    .unwrap();
                assert_eq!(quantity.unwrap_or(0), counted);
            }
        })
        .await;
}

/// How many statements server `i` runs from now on that name one of `tables`.
async fn statements(
    cluster: &Cluster,
    i: usize,
    tables: &'static [&'static str],
) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    cluster
        .on(i, async move || {
            db::listen(move |query| {
                if tables.iter().any(|table| query.sql.contains(table)) {
                    counted.fetch_add(1, Ordering::Relaxed);
                }
            });
        })
        .await;
    count
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_of_signed_in_holds_counts_their_limits_and_admissions_once_and_shares_them_out_in_order()
 {
    let cluster = cluster_with(2, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i == 0).to_string())
    })
    .await;
    let (ga, buyers, tokens) = cluster
        .on(1, async || {
            let concert = Event::create()
                .name("Rust Fest")
                .max_per_user(5)
                .await
                .unwrap();
            let ga = concert
                .ticket_types()
                .create()
                .name("GA")
                .capacity(100)
                .price(usd(4900))
                .max_per_user(3)
                .await
                .unwrap();
            let vip = concert
                .ticket_types()
                .create()
                .name("VIP")
                .capacity(100)
                .price(usd(14900))
                .await
                .unwrap();
            let mut buyers = Vec::new();
            for name in ["Taylor", "Nuno", "Jess", "Abigail"] {
                buyers.push(user(name).await);
            }
            // Jess holds three VIPs before the sale has a waiting room, which count against the
            // event's limit but no admission...
            let _jess = vip.hold(3).for_user(&buyers[2]).await.unwrap();
            concert
                .waiting_room()
                .create()
                .max_per_admission(4)
                .await
                .unwrap();
            for buyer in &buyers {
                concert.waiting_room().join(buyer).await.unwrap();
            }
            assert_eq!(WaitingRoom::admit().await.unwrap(), 4);
            let mut tokens = Vec::new();
            for buyer in &buyers {
                tokens.push(common::token(&concert, buyer).await);
            }
            // ...and Nuno and Abigail hold three and two with their admissions...
            for (buyer, quantity) in [(1, 3), (3, 2)] {
                let _vip = vip
                    .hold(quantity)
                    .for_user(&buyers[buyer])
                    .admission(&tokens[buyer])
                    .await
                    .unwrap();
            }
            (ga, buyers, tokens)
        })
        .await;
    let (ga, buyers, tokens) = (Arc::new(ga), Arc::new(buyers), Arc::new(tokens));
    let counts = statements(
        &cluster,
        0,
        &[
            "ticketing_purchases",
            "ticketing_event_purchases",
            "ticketing_waiting_room_entries",
        ],
    )
    .await;

    // Server 1 keeps GA's row locked while server 0's holds queue up behind it: the first is a
    // batch of its own, and the others one batch...
    let asks = [
        (0, 2),
        (0, 2),
        (1, 1),
        (1, 1),
        (2, 3),
        (2, 2),
        (3, 2),
        (3, 1),
        (0, 1),
    ];
    let blocker = lock_on_server_1(
        &cluster,
        TYPES,
        col("id").eq(ga.id),
        Duration::from_millis(1500),
    )
    .await;
    let mut holds = Vec::new();
    for (buyer, quantity) in asks {
        let (app, ga, buyers, tokens) = (
            cluster.apps[0].clone(),
            Arc::clone(&ga),
            Arc::clone(&buyers),
            Arc::clone(&tokens),
        );
        holds.push(tokio::spawn(async move {
            app.scope(async || {
                ga.hold(quantity)
                    .for_user(&buyers[buyer])
                    .admission(&tokens[buyer])
                    .await
            })
            .await
        }));
        // So they reach the writer in this order, with room for a slow runner...
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for hold in holds {
        results.push(hold.await.unwrap());
    }

    // Each hold is counted as it would be alone, one after another: Taylor's second passes GA's
    // limit, Nuno's second his admission, Jess's three the event's limit, and Abigail's last her
    // admission, and none stops the next...
    let held: Vec<Option<i64>> = results
        .iter()
        .map(|result| result.as_ref().ok().map(|hold| hold.quantity))
        .collect();
    assert_eq!(
        held,
        [
            Some(2),
            None,
            Some(1),
            None,
            None,
            Some(2),
            Some(2),
            None,
            Some(1)
        ]
    );
    let refusals: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().err().map(common::error))
        .collect();
    assert!(
        matches!(
            refusals.as_slice(),
            [
                Error::UserLimitExceeded {
                    max: 3,
                    already: 2,
                    ..
                },
                Error::AdmissionUsedUp {
                    quantity: 4,
                    used: 4
                },
                Error::EventLimitExceeded {
                    max: 5,
                    already: 3,
                    ..
                },
                Error::AdmissionUsedUp {
                    quantity: 4,
                    used: 4
                },
            ]
        ),
        "{refusals:?}"
    );
    // ...in seven statements a batch, whatever its number of holds...
    assert!(
        counts.load(Ordering::Relaxed) <= 2 * 7,
        "{} statements counted",
        counts.load(Ordering::Relaxed)
    );
    cluster
        .on(1, async || {
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
            assert_eq!(fresh(&ga).await.held, 8);
            for (buyer, of_ga, of_event, used) in
                [(0, 3, 3, 3), (1, 1, 4, 4), (2, 2, 5, 2), (3, 2, 4, 4)]
            {
                let mine = col("user_id").eq(buyers[buyer].id);
                let counted: Option<i64> = db::table("ticketing_purchases")
                    .filter(mine.clone() & col("ticket_type_id").eq(ga.id))
                    .value("quantity")
                    .await
                    .unwrap();
                assert_eq!(counted, Some(of_ga));
                let counted: Option<i64> = db::table("ticketing_event_purchases")
                    .filter(mine.clone())
                    .value("quantity")
                    .await
                    .unwrap();
                assert_eq!(counted, Some(of_event));
                let counted: Option<i64> = db::table("ticketing_waiting_room_entries")
                    .filter(mine)
                    .value("used")
                    .await
                    .unwrap();
                assert_eq!(counted, Some(used));
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_buyers_holds_of_two_ticket_types_on_two_servers_at_once_count_against_the_events_limit_in_turn()
 {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i == 0).to_string())
    })
    .await;
    let (types, taylor) = cluster
        .on(1, async || {
            let concert = Event::create()
                .name("Rust Fest")
                .max_per_user(5)
                .await
                .unwrap();
            let mut types = Vec::new();
            for name in ["GA", "VIP"] {
                types.push(
                    concert
                        .ticket_types()
                        .create()
                        .name(name)
                        .capacity(10)
                        .price(usd(4900))
                        .await
                        .unwrap(),
                );
            }
            let taylor = user("Taylor").await;
            let _three = types[0].hold(3).for_user(&taylor).await.unwrap();
            (types, taylor)
        })
        .await;
    let (types, taylor) = (Arc::new(types), Arc::new(taylor));

    // Server 1 keeps Taylor's count of the event locked while server 0, batching, holds two GA
    // for them and server 2 two VIP: each reads the count only once it has the lock...
    let blocker = lock_on_server_1(
        &cluster,
        "ticketing_event_purchases",
        col("user_id").eq(taylor.id),
        Duration::from_secs(1),
    )
    .await;
    let mut holds = Vec::new();
    for (server, ticket_type) in [(0, 0), (2, 1)] {
        let (app, types, taylor) = (
            cluster.apps[server].clone(),
            Arc::clone(&types),
            Arc::clone(&taylor),
        );
        holds.push(tokio::spawn(async move {
            app.scope(async || types[ticket_type].hold(2).for_user(&*taylor).await)
                .await
        }));
    }
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for hold in holds {
        results.push(hold.await.unwrap());
    }

    // ...so the first to count gets its two, and the other is refused, the event's five reached...
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    let refusals: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().err().map(common::error))
        .collect();
    assert!(
        matches!(
            refusals.as_slice(),
            [Error::EventLimitExceeded {
                max: 5,
                already: 5,
                ..
            }]
        ),
        "{refusals:?}"
    );
    cluster
        .on(1, async || {
            let counted: Option<i64> = db::table("ticketing_event_purchases")
                .filter(col("user_id").eq(taylor.id))
                .value("quantity")
                .await
                .unwrap();
            assert_eq!(counted, Some(5));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signed_in_buyers_holding_again_and_again_on_three_servers_keep_every_limit_and_admission()
{
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (types, buyers) = cluster
        .on(0, async || {
            let concert = Event::create()
                .name("Rust Fest")
                .max_per_user(5)
                .await
                .unwrap();
            let mut types = Vec::new();
            for name in ["GA", "VIP"] {
                types.push(
                    concert
                        .ticket_types()
                        .create()
                        .name(name)
                        .capacity(100)
                        .price(usd(4900))
                        .max_per_user(3)
                        .await
                        .unwrap(),
                );
            }
            let mut buyers = Vec::new();
            for i in 0..10 {
                buyers.push(user(&format!("Buyer{i}")).await);
            }
            // Half the buyers hold two VIPs before the sale has a waiting room, so the event's
            // limit stops them before their admissions do...
            for buyer in &buyers[..5] {
                let _vip = types[1].hold(2).for_user(buyer).await.unwrap();
            }
            concert
                .waiting_room()
                .create()
                .max_per_admission(4)
                .await
                .unwrap();
            for buyer in &buyers {
                concert.waiting_room().join(buyer).await.unwrap();
            }
            assert_eq!(WaitingRoom::admit().await.unwrap(), 10);
            let mut admitted = Vec::new();
            for buyer in buyers {
                let token = common::token(&concert, &buyer).await;
                admitted.push((buyer, token));
            }
            (types, admitted)
        })
        .await;
    let (types, buyers) = (Arc::new(types), Arc::new(buyers));
    let hold = |i: usize| {
        let (types, buyers) = (Arc::clone(&types), Arc::clone(&buyers));
        Box::pin(async move {
            let (buyer, token) = &buyers[i % buyers.len()];
            types[i / 10 % 2]
                .hold(1 + (i / 20 % 2) as i64)
                .for_user(buyer)
                .admission(token)
                .await
        }) as std::pin::Pin<Box<dyn Future<Output = laravel::Result<Hold>> + Send>>
    };
    let refused = |error: &laravel::Error| {
        assert!(
            error.is_user_limit_exceeded()
                || error.is_event_limit_exceeded()
                || error.is_admission_used_up(),
            "{error}"
        );
    };

    // Each buyer's holds of either type, on servers batching or not, at once...
    let mut held = Vec::new();
    for result in race(&cluster, 240, hold).await {
        match result {
            Ok(hold) => held.push(hold),
            Err(error) => refused(&error),
        }
    }
    // ...then a third of what was held released, as more are tried...
    let released = Arc::new(Mutex::new(held.split_off(held.len() * 2 / 3)));
    let gone = released.lock().unwrap().len();
    let more = race(&cluster, gone + 120, |i| {
        let (hold, released) = (hold(i), Arc::clone(&released));
        Box::pin(async move {
            if i < gone {
                let gone = released.lock().unwrap().pop().unwrap();
                gone.release().await.map(|()| None)
            } else {
                hold.await.map(Some)
            }
        }) as std::pin::Pin<Box<dyn Future<Output = laravel::Result<Option<Hold>>> + Send>>
    })
    .await;
    for result in more {
        if let Err(error) = result {
            refused(&error);
        }
    }

    // Every count is what each buyer's active holds have, within every limit...
    cluster
        .on(2, async || {
            for (buyer, _) in buyers.iter() {
                let active = col("user_id").eq(buyer.id) & col("status").eq(HoldStatus::Active);
                let mut all = 0;
                for ticket_type in types.iter() {
                    let holding: i64 = db::table("ticketing_holds")
                        .filter(active.clone() & col("ticket_type_id").eq(ticket_type.id))
                        .sum("quantity")
                        .await
                        .unwrap()
                        .unwrap_or(0);
                    let counted: Option<i64> = db::table("ticketing_purchases")
                        .filter(col("user_id").eq(buyer.id))
                        .filter(col("ticket_type_id").eq(ticket_type.id))
                        .value("quantity")
                        .await
                        .unwrap();
                    assert_eq!(counted.unwrap_or(0), holding, "{}", buyer.name);
                    assert!(holding <= 3);
                    all += holding;
                }
                let counted: Option<i64> = db::table("ticketing_event_purchases")
                    .filter(col("user_id").eq(buyer.id))
                    .value("quantity")
                    .await
                    .unwrap();
                assert_eq!(counted.unwrap_or(0), all, "{}", buyer.name);
                assert!(all <= 5);
                let admitted: i64 = db::table("ticketing_holds")
                    .filter(active.clone() & col("admission_id").is_not_null())
                    .sum("quantity")
                    .await
                    .unwrap()
                    .unwrap_or(0);
                let used: Option<i64> = db::table("ticketing_waiting_room_entries")
                    .filter(col("user_id").eq(buyer.id))
                    .value("used")
                    .await
                    .unwrap();
                assert_eq!(used, Some(admitted), "{}", buyer.name);
                assert!(admitted <= 4);
            }
            for ticket_type in types.iter() {
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn servers_batching_and_not_share_a_pool_fairly_and_keep_every_limit() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (types, venue, buyers) = cluster
        .on(0, async || {
            let concert = Event::create()
                .name("Rust Fest")
                .max_per_user(5)
                .await
                .unwrap();
            let venue = concert
                .pools()
                .create()
                .name("Venue")
                .capacity(60)
                .await
                .unwrap();
            let mut types = Vec::new();
            for name in ["GA", "VIP"] {
                types.push(
                    concert
                        .ticket_types()
                        .create()
                        .name(name)
                        .capacity(40)
                        .price(usd(4900))
                        .pool(&venue)
                        .max_per_user(3)
                        .await
                        .unwrap(),
                );
            }
            let mut buyers = Vec::new();
            for i in 0..20 {
                buyers.push(user(&format!("Buyer{i}")).await);
            }
            (types, venue, buyers)
        })
        .await;
    let (types, buyers) = (Arc::new(types), Arc::new(buyers));
    // Holds of 1 to 3, of either type, mostly by one of 20 buyers and some by guests...
    let ask = |i: usize| {
        (
            i % 2,
            1 + (i % 3) as i64,
            (!i.is_multiple_of(7)).then_some(i % 20),
        )
    };
    let results = race(&cluster, 300, |i| {
        let (types, buyers) = (Arc::clone(&types), Arc::clone(&buyers));
        let (ticket_type, quantity, buyer) = ask(i);
        Box::pin(async move {
            let hold = types[ticket_type].hold(quantity);
            match buyer {
                Some(buyer) => hold.for_user(&buyers[buyer]).await,
                None => hold.await,
            }
            .map(|hold| (hold.ticket_type_id, hold.user_id, hold.quantity))
        })
    })
    .await;

    let mut sold_out = Vec::new();
    for (i, result) in results.iter().enumerate() {
        let (ticket_type, quantity, buyer) = ask(i);
        match result {
            Ok(hold) => assert_eq!(
                *hold,
                (
                    types[ticket_type].id,
                    buyer.map(|buyer| buyers[buyer].id),
                    quantity
                ),
                "each buyer gets their own hold"
            ),
            Err(error) => match common::error(error) {
                Error::SoldOut {
                    requested,
                    available,
                    ..
                } => {
                    assert!(available < requested);
                    sold_out.push((ticket_type, requested));
                }
                Error::UserLimitExceeded { .. } | Error::EventLimitExceeded { .. } => {}
                other => panic!("unexpected refusal: {other:?}"),
            },
        }
    }
    assert!(!sold_out.is_empty());
    cluster
        .on(1, async || {
            let venue = venue.fresh().await.unwrap().unwrap();
            let mut held = 0;
            let mut left = Vec::new();
            for ticket_type in types.iter() {
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
                let fresh = fresh(ticket_type).await;
                held += fresh.held;
                left.push(fresh.available().min(venue.available()));
            }
            assert_eq!(venue.held, held);
            assert!(held <= 60);
            // Stock only went down in the rush, so a hold refused had more than was left at the
            // end: none was refused while there was room for it...
            for (ticket_type, requested) in sold_out {
                assert!(requested > left[ticket_type], "{requested} > {left:?}");
            }
            // Each buyer's counts are what they hold, within the type's and the event's limits...
            for buyer in buyers.iter() {
                let mut all = 0;
                for ticket_type in types.iter() {
                    let mine =
                        col("ticket_type_id").eq(ticket_type.id) & col("user_id").eq(buyer.id);
                    let holding: i64 = db::table("ticketing_holds")
                        .filter(mine.clone() & col("status").eq(HoldStatus::Active))
                        .sum("quantity")
                        .await
                        .unwrap()
                        .unwrap_or(0);
                    let counted: Option<i64> = db::table("ticketing_purchases")
                        .filter(mine)
                        .value("quantity")
                        .await
                        .unwrap();
                    assert_eq!(counted.unwrap_or(0), holding);
                    assert!(holding <= 3);
                    all += holding;
                }
                let counted: Option<i64> = db::table("ticketing_event_purchases")
                    .filter(col("user_id").eq(buyer.id))
                    .value("quantity")
                    .await
                    .unwrap();
                assert_eq!(counted.unwrap_or(0), all);
                assert!(all <= 5);
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_buyers_on_two_servers_race_for_a_promo_codes_last_use() {
    let cluster = cluster(2).await;
    for round in 0..10 {
        let (holds, ga) = cluster
            .on(0, async || {
                let (concert, ga) = concert(10).await;
                concert
                    .promo_codes()
                    .create()
                    .code("LAST")
                    .percent_off(50)
                    .max_uses(1)
                    .await
                    .unwrap();
                let first = ga.hold(1).await.unwrap();
                let second = ga.hold(1).await.unwrap();
                (Arc::new(vec![first, second]), ga)
            })
            .await;
        let results = race(&cluster, 2, |i| {
            let holds = Arc::clone(&holds);
            Box::pin(async move {
                holds[i]
                    .checkout()
                    .with_promo("LAST")
                    .await
                    .map(|checkout| checkout.order.discount)
            })
        })
        .await;
        let discounted = results.iter().filter(|result| result.is_ok()).count();
        assert_eq!(discounted, 1, "round {round}: {results:?}");
        let refusal = results.into_iter().find_map(Result::err).unwrap();
        assert!(
            matches!(
                Error::from_laravel(&refusal),
                Some(Error::PromoCodeUsedUp { max_uses: 1, .. })
            ),
            "{refusal:?}"
        );
        cluster
            .on(1, async || {
                let code = PromoCode::first_where(PromoCode::event_id.eq(ga.event_id))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(code.uses, 1);
            })
            .await;
    }
}

/// A hold checked out on one server, whose time is up.
async fn checked_out_and_run_out(cluster: &Cluster, capacity: i64) -> (TicketType, Hold, String) {
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(capacity).await;
            let hold = ga.hold(2).await.unwrap();
            let session = hold.checkout().await.unwrap().session_id;
            run_out(hold.id).await;
            (ga, hold, session)
        })
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_payment_landing_as_its_hold_expires_ends_paid_whichever_side_wins() {
    let cluster = cluster(2).await;
    for _ in 0..10 {
        let (ga, hold, session) = checked_out_and_run_out(&cluster, 2).await;
        let gateway = cluster.gateway.clone();
        let (swept, paid) = tokio::join!(
            cluster.on(0, async || Tickets::sweep().await.unwrap()),
            cluster.on(1, async || gateway.pay(&session).await.unwrap()),
        );
        assert_eq!(paid, Received::Handled);
        assert!(swept.expired_holds <= 1);
        cluster
            .on(0, async || {
                let order = Order::first_where(Order::hold_id.eq(hold.id))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    order.status,
                    OrderStatus::Paid,
                    "the stock was there, so the payment kept it"
                );
                assert_eq!(order.tickets().count().await.unwrap(), 2);
                assert_eq!((fresh(&ga).await.sold, fresh(&ga).await.held), (2, 0));
                assert_eq!(
                    hold.fresh().await.unwrap().unwrap().status,
                    HoldStatus::Paid
                );
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_payment_racing_its_expiry_and_another_buyer_sells_the_stock_once() {
    let cluster = cluster(3).await;
    for _ in 0..10 {
        let (ga, hold, session) = checked_out_and_run_out(&cluster, 2).await;
        let gateway = cluster.gateway.clone();
        let (_swept, paid, other) = tokio::join!(
            cluster.on(0, async || Tickets::sweep().await.unwrap()),
            cluster.on(1, async || gateway.pay(&session).await.unwrap()),
            cluster.on(2, async || {
                // Another buyer tries until the expired hold's stock is back or sold...
                for _ in 0..50 {
                    match ga.hold(2).await {
                        Ok(hold) => return Some(hold),
                        Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
                    }
                }
                None
            }),
        );
        assert_eq!(paid, Received::Handled);
        cluster
            .on(0, async || {
                let order = Order::first_where(Order::hold_id.eq(hold.id))
                    .await
                    .unwrap()
                    .unwrap();
                let fresh = fresh(&ga).await;
                match other {
                    Some(_) => {
                        assert_eq!(
                            order.status,
                            OrderStatus::Refunded,
                            "the other buyer got the stock first"
                        );
                        assert_eq!(order.refund_reason.as_deref(), Some("payment_after_expiry"));
                        assert_eq!((fresh.sold, fresh.held), (0, 2));
                    }
                    None => {
                        assert_eq!(order.status, OrderStatus::Paid);
                        assert_eq!((fresh.sold, fresh.held), (2, 0));
                    }
                }
                assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_payment_handled_before_the_sweep_leaves_the_sweeper_nothing() {
    let cluster = cluster(2).await;
    let (ga, hold, session) = checked_out_and_run_out(&cluster, 2).await;
    cluster
        .on(1, async || cluster.gateway.pay(&session).await.unwrap())
        .await;
    let swept = cluster
        .on(0, async || Tickets::sweep().await.unwrap())
        .await;
    assert_eq!(swept.expired_holds, 0);
    cluster
        .on(0, async || {
            assert_eq!(
                hold.fresh().await.unwrap().unwrap().status,
                HoldStatus::Paid
            );
            assert_eq!(fresh(&ga).await.sold, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_webhook_delivered_to_three_servers_at_once_is_handled_once() {
    let cluster = cluster(3).await;
    let (ga, hold) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            (ga, hold)
        })
        .await;
    let session = cluster
        .on(0, async || hold.checkout().await.unwrap().session_id)
        .await;
    let webhook = cluster.gateway.paid(&session);
    let results = race(&cluster, 3, |_| {
        let webhook = webhook.clone();
        Box::pin(async move { Webhooks::receive(webhook).await.unwrap() })
    })
    .await;
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == Received::Handled)
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == Received::Duplicate)
            .count(),
        2
    );
    cluster
        .on(2, async || {
            assert_eq!(fresh(&ga).await.sold, 2);
            assert_eq!(outbox("OrderPaid").await, 1);
            assert_eq!(outbox("TicketIssued").await, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_session_and_its_payment_arriving_together_end_paid() {
    let cluster = cluster(2).await;
    for _ in 0..10 {
        let (ga, hold) = cluster
            .on(0, async || {
                let (_concert, ga) = concert(10).await;
                (ga.clone(), ga.hold(2).await.unwrap())
            })
            .await;
        let session = cluster
            .on(0, async || hold.checkout().await.unwrap().session_id)
            .await;
        let (paid, expired) = (
            cluster.gateway.paid(&session),
            cluster.gateway.expired_webhook(&session),
        );
        let (first, second) = tokio::join!(
            cluster.on(0, async || Webhooks::receive(expired).await.unwrap()),
            cluster.on(1, async || Webhooks::receive(paid).await.unwrap()),
        );
        assert_eq!((first, second), (Received::Handled, Received::Handled));
        cluster
            .on(1, async || {
                let order = Order::first_where(Order::hold_id.eq(hold.id))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(order.status, OrderStatus::Paid);
                assert_eq!(order.tickets().count().await.unwrap(), 2);
                assert_eq!((fresh(&ga).await.sold, fresh(&ga).await.held), (2, 0));
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_gates_on_two_servers_scanning_one_ticket_admit_it_once() {
    let cluster = cluster(2).await;
    for _ in 0..10 {
        let scan = cluster
            .on(0, async || {
                let (concert, ga) = concert(10).await;
                let hold = ga.hold(1).await.unwrap();
                let order = common::buy(&cluster, &hold).await.order;
                let ticket = order.tickets().first().await.unwrap().unwrap();
                Arc::new((concert, ticket.qr_code().unwrap()))
            })
            .await;
        let results = race(&cluster, 2, |i| {
            let scan = Arc::clone(&scan);
            let gate = ["North", "South"][i];
            Box::pin(async move { scan.0.check_in(&scan.1).at_gate(gate).await })
        })
        .await;
        let admitted: Vec<_> = results
            .iter()
            .filter_map(|result| result.as_ref().ok())
            .collect();
        assert_eq!(admitted.len(), 1);
        let refusal = results
            .iter()
            .find_map(|result| result.as_ref().err())
            .unwrap();
        assert_eq!(
            Error::from_laravel(refusal),
            Some(Error::AlreadyCheckedIn {
                at: admitted[0].checked_in_at.unwrap(),
                gate: admitted[0].checked_in_gate.clone(),
            })
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweeper_running_on_every_server_at_once_expires_each_hold_once() {
    let cluster = cluster(3).await;
    let ga = cluster
        .on(0, async || {
            let (_concert, ga) = concert(100).await;
            for _ in 0..60 {
                let hold = ga.hold(1).await.unwrap();
                run_out(hold.id).await;
            }
            ga
        })
        .await;
    let sweeps = race(&cluster, 6, |_| {
        Box::pin(async { Tickets::sweep().await.unwrap() })
    })
    .await;
    assert_eq!(
        sweeps.iter().map(|sweep| sweep.expired_holds).sum::<u64>(),
        60
    );
    cluster
        .on(1, async || {
            assert_eq!(fresh(&ga).await.held, 0);
            assert_eq!(outbox("HoldExpired").await, 60);
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_dropped_mid_checkout_leaves_another_to_finish_it() {
    let mut cluster = cluster(2).await;
    let (ga, hold) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            (ga.clone(), ga.hold(2).await.unwrap())
        })
        .await;

    // Server 0 commits the order, then the gateway call fails as the server goes down...
    cluster.gateway.fail(true);
    cluster
        .on(0, async || assert!(hold.checkout().await.is_err()))
        .await;
    cluster.gateway.fail(false);
    drop(cluster.apps.remove(0));

    // The buyer's retry lands on the other server, which finds the order and opens one session...
    let checkout = cluster.on(0, async || hold.checkout().await.unwrap()).await;
    let again = cluster.on(0, async || hold.checkout().await.unwrap()).await;
    assert_eq!(
        (checkout.order.id, &checkout.session_id),
        (again.order.id, &again.session_id)
    );
    assert_eq!(cluster.gateway.sessions().len(), 1);
    cluster
        .on(0, async || {
            cluster.gateway.pay(&checkout.session_id).await.unwrap()
        })
        .await;
    cluster
        .on(0, async || {
            assert_eq!(checkout.order.tickets().count().await.unwrap(), 2);
            assert_eq!(fresh(&ga).await.sold, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_opened_by_a_server_that_died_before_saving_it_is_still_paid() {
    let cluster = cluster(2).await;
    let (ga, hold) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            (ga.clone(), ga.hold(2).await.unwrap())
        })
        .await;
    let checkout = cluster.on(0, async || hold.checkout().await.unwrap()).await;
    // As if the session's id never reached the database...
    cluster
        .on(1, async || {
            db::table("ticketing_orders")
                .filter(col("id").eq(checkout.order.id))
                .update(
                    values! { gateway_session_id: None::<String>, checkout_url: None::<String> },
                )
                .await
                .unwrap();
        })
        .await;
    // Stripe's webhook names the order in `client_reference_id`, so any server finds it...
    assert_eq!(
        cluster
            .on(1, async || cluster
                .gateway
                .pay(&checkout.session_id)
                .await
                .unwrap())
            .await,
        Received::Handled
    );
    cluster
        .on(1, async || {
            let order = Order::find_or_fail(checkout.order.id).await.unwrap();
            assert_eq!(order.status, OrderStatus::Paid);
            assert_eq!(
                order.gateway_session_id.as_deref(),
                Some(checkout.session_id.as_str())
            );
            assert_eq!(fresh(&ga).await.sold, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sweeper_issuing_an_order_another_server_is_refunding_issues_no_tickets() {
    let cluster = cluster(2).await;
    let (ga, order) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            // Paid at the box office, its tickets not issued yet...
            let hold = ga.hold(2).await.unwrap();
            let paid = hold.pay(Payment::offline("cash")).await.unwrap();
            (ga, paid.order().clone())
        })
        .await;
    // Server 0 refunds it, and before that commits, server 1's sweeper finds it paid without
    // tickets and waits for its row...
    let refunded = Arc::new(tokio::sync::Notify::new());
    let refunding = {
        let (app, refunded, order) = (
            cluster.apps[0].clone(),
            Arc::clone(&refunded),
            order.clone(),
        );
        tokio::spawn(async move {
            app.scope(async || {
                db::transaction(async |_| {
                    order.refund().await?;
                    refunded.notify_one();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    Ok(())
                })
                .await
            })
            .await
        })
    };
    refunded.notified().await;
    let sweep = cluster
        .on(1, async || Tickets::sweep().await.unwrap())
        .await;
    refunding.await.unwrap().unwrap();
    assert_eq!(sweep.reissued, 0);
    cluster
        .on(1, async || {
            assert_eq!(order.tickets().count().await.unwrap(), 0);
            assert_eq!(fresh(&ga).await.sold, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn servers_whose_clocks_disagree_expire_holds_by_the_databases_clock() {
    let cluster = cluster(3).await;
    cluster.apps[1].travel(3.hours());
    cluster.apps[2].travel(-(3.hours()));
    let (ga, ahead_hold) = cluster
        .on(1, async || {
            let (_concert, ga) = concert(10).await;
            (
                ga.clone(),
                ga.hold(1).expires_in(10.minutes()).await.unwrap(),
            )
        })
        .await;
    let behind_hold = cluster
        .on(2, async || {
            ga.hold(1).expires_in(10.minutes()).await.unwrap()
        })
        .await;
    let gap = (ahead_hold.expires_at.as_second() - behind_hold.expires_at.as_second()).abs();
    assert!(gap < 60, "both ends were set by the database, {gap}s apart");

    assert_eq!(
        cluster
            .on(1, async || Tickets::sweep().await.unwrap())
            .await
            .expired_holds,
        0
    );
    assert_eq!(
        cluster
            .on(2, async || Tickets::sweep().await.unwrap())
            .await
            .expired_holds,
        0
    );

    let quick = cluster
        .on(2, async || ga.hold(1).expires_in(1.second()).await.unwrap())
        .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        cluster
            .on(2, async || Tickets::sweep().await.unwrap())
            .await
            .expired_holds,
        1
    );
    cluster
        .on(0, async || {
            assert_eq!(
                quick.fresh().await.unwrap().unwrap().status,
                HoldStatus::Expired
            );
            assert_eq!(fresh(&ga).await.held, 2);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_outlive_a_crash_between_commit_and_publish_and_reach_consumers_once() {
    // Each server's listener records the deliveries it saw and the work it did...
    let deliveries = Arc::new(Mutex::new(Vec::<String>::new()));
    let work = Arc::new(Mutex::new(Vec::<i64>::new()));
    let crash = Arc::new(Mutex::new(true));
    let cluster = cluster_with(3, |builder, i| {
        let (deliveries, work, crash) = (
            Arc::clone(&deliveries),
            Arc::clone(&work),
            Arc::clone(&crash),
        );
        builder.with_events(move |events, _| {
            events.listen(move |issued: Dispatched<TicketIssued>| {
                let (deliveries, work, crash) = (
                    Arc::clone(&deliveries),
                    Arc::clone(&work),
                    Arc::clone(&crash),
                );
                async move {
                    deliveries.lock().unwrap().push(issued.id.clone());
                    Inbox::once("email-ticket", &issued.id, async || {
                        work.lock().unwrap().push(issued.ticket_id);
                        Ok(())
                    })
                    .await?;
                    // Server 0 goes down after its consumer's work, before the row is marked...
                    if i == 0 && *crash.lock().unwrap() {
                        return Err(laravel::Error::msg("the server went down"));
                    }
                    Ok(())
                }
            });
        })
    })
    .await;

    let (ga, hold) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            (ga.clone(), ga.hold(3).await.unwrap())
        })
        .await;
    cluster
        .on(0, async || common::buy(&cluster, &hold).await)
        .await;
    assert_eq!(
        cluster
            .on(0, async || Outbox::pending().await.unwrap())
            .await,
        5
    );

    // Server 0 delivers and goes down; its leases run out...
    assert_eq!(
        cluster
            .on(0, async || Outbox::publish().await.unwrap())
            .await,
        2
    );
    *crash.lock().unwrap() = false;
    cluster
        .on(1, async || {
            db::table("ticketing_outbox")
                .update(values! { locked_until: None::<Timestamp> })
                .await
                .unwrap();
        })
        .await;
    // Every server publishes at once, and the rest go out once...
    let published = race(&cluster, 3, |_| {
        Box::pin(async { Outbox::publish().await.unwrap() })
    })
    .await;
    assert_eq!(published.iter().sum::<usize>(), 3);
    assert_eq!(
        cluster
            .on(2, async || Outbox::pending().await.unwrap())
            .await,
        0
    );

    let deliveries = deliveries.lock().unwrap().clone();
    assert_eq!(
        deliveries.len(),
        6,
        "each of 3 tickets delivered twice: before and after the crash"
    );
    let mut work = work.lock().unwrap().clone();
    work.sort_unstable();
    work.dedup();
    assert_eq!(work.len(), 3, "the consumer did each ticket's work once");
    assert_eq!(cluster.on(1, async || fresh(&ga).await.sold).await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_outbox_publishes_each_event_once_with_every_server_publishing() {
    let dispatched = Arc::new(Mutex::new(Vec::<String>::new()));
    let cluster = cluster_with(3, |builder, _| {
        let dispatched = Arc::clone(&dispatched);
        builder.with_events(move |events, _| {
            events.listen(move |held: Dispatched<TicketsHeld>| {
                let dispatched = Arc::clone(&dispatched);
                async move { dispatched.lock().unwrap().push(held.id.clone()) }
            });
        })
    })
    .await;
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(100).await;
            for _ in 0..40 {
                let _hold = ga.hold(1).await.unwrap();
            }
        })
        .await;
    let published = race(&cluster, 6, |_| {
        Box::pin(async { Outbox::publish().await.unwrap() })
    })
    .await;
    assert_eq!(published.iter().sum::<usize>(), 40);
    let mut ids = dispatched.lock().unwrap().clone();
    assert_eq!(ids.len(), 40);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 40);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_waitlist_is_offered_once_when_servers_release_stock_at_once() {
    let cluster = cluster(3).await;
    let (ga, holds, waiting) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(5).await;
            let mut holds = Vec::new();
            for _ in 0..5 {
                let hold = ga.hold(1).await.unwrap();
                run_out(hold.id).await;
                holds.push(hold);
            }
            let mut waiting = Vec::new();
            for i in 0..8 {
                let person = user(&format!("Waiting{i}")).await;
                waiting.push(ga.waitlist().join(&person).await.unwrap());
            }
            (ga, holds, waiting)
        })
        .await;
    assert_eq!(holds.len(), 5);
    race(&cluster, 3, |_| {
        Box::pin(async { Tickets::sweep().await.unwrap() })
    })
    .await;
    cluster
        .on(1, async || {
            let mut statuses = Vec::new();
            for entry in &waiting {
                statuses.push(entry.fresh().await.unwrap().unwrap().status);
            }
            use laravel_ticketing::WaitlistStatus::{Offered, Waiting};
            assert_eq!(
                statuses,
                [
                    Offered, Offered, Offered, Offered, Offered, Waiting, Waiting, Waiting
                ]
            );
            assert_eq!(fresh(&ga).await.held, 5);
            assert_eq!(outbox("WaitlistOffered").await, 5);
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hold_refused_on_one_server_takes_nothing_from_another() {
    let cluster = cluster(2).await;
    let taylor = cluster.on(0, async || user("Taylor").await).await;
    let ga = cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            concert
                .ticket_types()
                .create()
                .name("GA")
                .capacity(100)
                .price(usd(4900))
                .max_per_user(2)
                .await
                .unwrap()
        })
        .await;
    let (ga, taylor) = (Arc::new(ga), Arc::new(taylor));
    let results = race(&cluster, 10, |_| {
        let (ga, taylor) = (Arc::clone(&ga), Arc::clone(&taylor));
        Box::pin(async move { ga.hold(1).for_user(&*taylor).await.map(|hold| hold.id) })
    })
    .await;
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 2);
    let refusal = results.into_iter().find_map(Result::err).unwrap();
    assert!(matches!(
        Error::from_laravel(&refusal),
        Some(Error::UserLimitExceeded { max: 2, .. })
    ));
    cluster
        .on(1, async || assert_eq!(fresh(&ga).await.held, 2))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_users_event_limit_holds_across_ticket_types_and_servers() {
    let cluster = cluster(3).await;
    let taylor = cluster.on(0, async || user("Taylor").await).await;
    let types = cluster
        .on(0, async || {
            let concert = Event::create()
                .name("Rust Fest")
                .max_per_user(3)
                .await
                .unwrap();
            let mut types = Vec::new();
            for name in ["GA", "VIP", "Balcony"] {
                types.push(
                    concert
                        .ticket_types()
                        .create()
                        .name(name)
                        .capacity(100)
                        .price(usd(4900))
                        .await
                        .unwrap(),
                );
            }
            types
        })
        .await;
    let (types, taylor) = (Arc::new(types), Arc::new(taylor));
    let results = race(&cluster, 15, |i| {
        let (types, taylor) = (Arc::clone(&types), Arc::clone(&taylor));
        Box::pin(async move {
            (types[i % 3])
                .hold(1)
                .for_user(&*taylor)
                .await
                .map(|hold| hold.id)
        })
    })
    .await;
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 3);
    assert!(
        results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .all(TicketingError::is_event_limit_exceeded),
        "{results:?}"
    );
    cluster
        .on(1, async || {
            let mut held = 0;
            for ticket_type in types.iter() {
                held += fresh(ticket_type).await.held;
            }
            assert_eq!(held, 3);
            let counted: Option<i64> = db::table("ticketing_event_purchases")
                .filter(col("user_id").eq(taylor.id))
                .value("quantity")
                .await
                .unwrap();
            assert_eq!(counted, Some(3));
        })
        .await;
}

/// A paid order of `quantity` of a new type of `capacity`, and its tickets in order.
async fn paid_order(
    cluster: &Cluster,
    capacity: i64,
    quantity: i64,
) -> (TicketType, Order, Vec<Ticket>) {
    cluster
        .on(0, async || {
            let (_concert, ga) = concert(capacity).await;
            let hold = ga.hold(quantity).await.unwrap();
            let order = common::buy(cluster, &hold).await.order;
            let tickets = order
                .tickets()
                .order_by(Ticket::number)
                .get()
                .await
                .unwrap();
            (ga, order, tickets)
        })
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_refunding_one_ticket_refund_it_once() {
    let cluster = cluster(2).await;
    for _ in 0..10 {
        let (ga, order, tickets) = paid_order(&cluster, 10, 2).await;
        let ticket = Arc::new(tickets[0].clone());
        let results = race(&cluster, 2, |_| {
            let ticket = Arc::clone(&ticket);
            Box::pin(async move { ticket.refund().await.map(|refund| refund.amount) })
        })
        .await;
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let refusal = results.into_iter().find_map(Result::err).unwrap();
        assert!(refusal.is_ticket_void(), "{refusal:?}");
        cluster
            .on(1, async || {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(order.refunded, usd(4900));
                assert_eq!(fresh(&ga).await.sold, 1, "its stock came back once");
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_ticket_of_an_order_refunded_on_different_servers_refunds_the_order_once() {
    let cluster = cluster(3).await;
    for _ in 0..5 {
        let (ga, order, tickets) = paid_order(&cluster, 10, 3).await;
        let tickets = Arc::new(tickets);
        let results = race(&cluster, 3, |i| {
            let tickets = Arc::clone(&tickets);
            Box::pin(async move { tickets[i].refund().await.map(|refund| refund.amount) })
        })
        .await;
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        cluster
            .on(2, async || {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(
                    (order.status, order.refunded),
                    (OrderStatus::Refunded, usd(14700))
                );
                assert_eq!(fresh(&ga).await.sold, 0);
                let finished = db::table("ticketing_outbox")
                    .filter(col("name").eq("OrderRefunded"))
                    .filter(col("payload").like(format!("%\"order_id\":{},%", order.id)))
                    .count()
                    .await
                    .unwrap();
                assert_eq!(finished, 1);
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_refunds_racing_on_servers_never_refund_more_than_was_paid() {
    let cluster = cluster(3).await;
    let (_ga, order, _tickets) = paid_order(&cluster, 10, 2).await;
    let order = Arc::new(order);
    let results = race(&cluster, 6, |_| {
        let order = Arc::clone(&order);
        Box::pin(async move {
            order
                .refund()
                .amount(usd(2000))
                .await
                .map(|refund| refund.amount)
        })
    })
    .await;
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 4);
    assert!(
        results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .all(TicketingError::is_refund_too_large),
        "{results:?}"
    );
    cluster
        .on(1, async || {
            let order = Order::find_or_fail(order.id).await.unwrap();
            assert_eq!(order.refunded, usd(8000));
            let sent: i64 = cluster
                .gateway
                .refunds()
                .iter()
                .filter(|refund| refund.order_id == order.id)
                .map(|refund| refund.amount.amount)
                .sum();
            assert_eq!(sent, 8000);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ticket_refunded_and_scanned_at_once_is_one_or_the_other() {
    let cluster = cluster(2).await;
    for _ in 0..10 {
        let (ga, _order, tickets) = paid_order(&cluster, 10, 1).await;
        let ticket = tickets[0].clone();
        let (concert, payload) = cluster
            .on(0, async || {
                let concert = Event::find_or_fail(ticket.event_id).await.unwrap();
                (concert, ticket.qr_code().unwrap())
            })
            .await;
        let (refunded, scanned) = tokio::join!(
            cluster.on(0, async || ticket.refund().await),
            cluster.on(1, async || concert.check_in(&payload).await),
        );
        match (&refunded, &scanned) {
            (Ok(_), Err(error)) => assert!(error.is_ticket_void(), "{error:?}"),
            (Err(error), Ok(_)) => assert!(error.is_tickets_used(), "{error:?}"),
            _ => panic!("one should win: {refunded:?} {scanned:?}"),
        }
        cluster
            .on(1, async || {
                assert_eq!(fresh(&ga).await.sold, i64::from(scanned.is_ok()));
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweeper_on_every_server_sends_each_waiting_refund_once() {
    let cluster = cluster(3).await;
    let mut refunds = Vec::new();
    for _ in 0..5 {
        let (_ga, _order, tickets) = paid_order(&cluster, 10, 2).await;
        cluster.gateway.fail(true);
        refunds.push(
            cluster
                .on(0, async || tickets[0].refund().await.unwrap())
                .await,
        );
        cluster.gateway.fail(false);
    }
    cluster
        .on(0, async || {
            db::table("ticketing_refunds")
                .update(values! { locked_until: None::<Timestamp> })
                .await
                .unwrap();
        })
        .await;
    let sweeps = race(&cluster, 6, |_| {
        Box::pin(async { Tickets::sweep().await.unwrap() })
    })
    .await;
    assert_eq!(sweeps.iter().map(|sweep| sweep.refunds).sum::<u64>(), 5);
    assert_eq!(cluster.gateway.refunds().len(), 5);
    cluster
        .on(1, async || {
            for refund in &refunds {
                let refund = refund.fresh().await.unwrap().unwrap();
                assert_eq!(
                    (refund.status, refund.attempts),
                    (RefundStatus::Refunded, 2)
                );
            }
            assert_eq!(outbox("RefundIssued").await, 5);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dashboard_refunds_reaching_servers_at_once_are_recorded_once() {
    let cluster = cluster(3).await;
    for _ in 0..5 {
        let (_ga, order, _tickets) = paid_order(&cluster, 10, 2).await;
        let session = order.gateway_session_id.clone().unwrap();
        let first = cluster.gateway.partly_refunded_webhook(&session, usd(3000));
        let second = cluster.gateway.partly_refunded_webhook(&session, usd(5000));
        let webhooks = Arc::new([first.clone(), second.clone(), first, second]);
        let results = race(&cluster, 4, |i| {
            let webhooks = Arc::clone(&webhooks);
            Box::pin(async move { Webhooks::receive(webhooks[i].clone()).await.unwrap() })
        })
        .await;
        assert_eq!(
            results
                .iter()
                .filter(|received| **received == Received::Handled)
                .count(),
            2,
            "{results:?}"
        );
        cluster
            .on(0, async || {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(
                    (order.status, order.refunded),
                    (OrderStatus::Paid, usd(5000))
                );
                let recorded = order.refunds().get().await.unwrap();
                assert_eq!(
                    recorded
                        .iter()
                        .map(|refund| refund.amount.amount)
                        .sum::<i64>(),
                    5000
                );
            })
            .await;
    }
}

/// Checks that no seat is in two of `holds`, that each has a seat per ticket, and that the seats
/// held and the ticket type's counters agree.
async fn each_seat_once(ticket_type: &TicketType, holds: &[Hold]) -> Vec<Vec<Seat>> {
    let mut seats = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for hold in holds {
        let mine = hold.seats().get().await.unwrap();
        assert_eq!(mine.len() as i64, hold.quantity, "a seat for each ticket");
        for seat in &mine {
            assert!(seen.insert(seat.id), "{} is in two holds", seat.label);
        }
        seats.push(mine);
    }
    assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
    seats
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn buyers_on_three_servers_choosing_the_same_seats_get_each_seat_once() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (reserved, seats) = cluster
        .on(0, async || {
            let (_concert, reserved, stalls) = common::seated(2, 10).await;
            let seats = stalls
                .seats()
                .order_by(Seat::row_index)
                .order_by(Seat::position)
                .get()
                .await
                .unwrap();
            (reserved, seats)
        })
        .await;
    let (reserved, seats) = (Arc::new(reserved), Arc::new(seats));
    // Each buyer wants a pair, and the pairs overlap...
    let pair = |i: usize| [10 * (i % 2) + i % 9, 10 * (i % 2) + i % 9 + 1];
    let results = race(&cluster, 240, |i| {
        let (reserved, seats) = (Arc::clone(&reserved), Arc::clone(&seats));
        Box::pin(async move {
            reserved
                .hold_seats(pair(i).map(|seat| seats[seat].id))
                .await
        })
    })
    .await;

    let mut holds = Vec::new();
    for (i, result) in results.into_iter().enumerate() {
        match result {
            Ok(hold) => {
                let wanted: Vec<i64> = pair(i).iter().map(|seat| seats[*seat].id).collect();
                let got = cluster
                    .on(0, async || hold.seats().get().await.unwrap())
                    .await;
                assert_eq!(got.iter().map(|seat| seat.id).collect::<Vec<_>>(), wanted);
                holds.push(hold);
            }
            Err(error) => assert!(
                error.is_seat_taken() || error.is_sold_out(),
                "unexpected refusal: {error}"
            ),
        }
    }
    assert!(holds.len() >= 2 && holds.len() <= 10, "{}", holds.len());
    cluster
        .on(1, async || {
            each_seat_once(&reserved, &holds).await;
            assert_eq!(fresh(&reserved).await.held, 2 * holds.len() as i64);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_best_seats_rushed_on_three_servers_go_side_by_side_once_each() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let reserved = cluster.on(0, async || common::seated(6, 10).await.1).await;
    let reserved = Arc::new(reserved);
    let results = race(&cluster, 100, |_| {
        let reserved = Arc::clone(&reserved);
        Box::pin(async move { reserved.hold(2).await })
    })
    .await;
    let (holds, refused): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
    let holds: Vec<Hold> = holds.into_iter().map(Result::unwrap).collect();
    // Pairs from the middle out leave no seat alone, so all 60 seats are held...
    assert_eq!((holds.len(), refused.len()), (30, 70));
    assert!(
        refused
            .into_iter()
            .all(|refusal| refusal.unwrap_err().is_sold_out())
    );
    cluster
        .on(2, async || {
            for pair in each_seat_once(&reserved, &holds).await {
                assert_eq!(pair[0].row, pair[1].row);
                assert_eq!(pair[0].position + 1, pair[1].position, "side by side");
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seated_and_standing_holds_on_three_servers_share_a_pool_and_keep_every_limit() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (types, pool, buyers) = cluster
        .on(0, async || {
            let hall = Venue::create().name("Town Hall").await.unwrap();
            let stalls = hall.sections().create().name("Stalls").await.unwrap();
            for row in 0..4 {
                stalls.add_row(common::row_name(row), 1..=10).await.unwrap();
            }
            let concert = Event::create()
                .name("Rust Fest")
                .venue(&hall)
                .max_per_user(4)
                .await
                .unwrap();
            let pool = concert
                .pools()
                .create()
                .name("Room")
                .capacity(30)
                .await
                .unwrap();
            let mut types = Vec::new();
            for (name, capacity) in [("Reserved", 0), ("Standing", 40)] {
                types.push(
                    concert
                        .ticket_types()
                        .create()
                        .name(name)
                        .capacity(capacity)
                        .price(usd(4900))
                        .pool(&pool)
                        .max_per_user(3)
                        .await
                        .unwrap(),
                );
            }
            types[0].add_seats(&stalls).await.unwrap();
            types[0] = fresh(&types[0]).await;
            let mut buyers = Vec::new();
            for i in 0..15 {
                buyers.push(user(&format!("Buyer{i}")).await);
            }
            (types, pool, buyers)
        })
        .await;
    let (types, buyers) = (Arc::new(types), Arc::new(buyers));
    let ask = |i: usize| {
        (
            i % 2,
            1 + (i % 3) as i64,
            (!i.is_multiple_of(7)).then_some(i % 15),
        )
    };
    let results = race(&cluster, 200, |i| {
        let (types, buyers) = (Arc::clone(&types), Arc::clone(&buyers));
        let (ticket_type, quantity, buyer) = ask(i);
        Box::pin(async move {
            let hold = types[ticket_type].hold(quantity);
            match buyer {
                Some(buyer) => hold.for_user(&buyers[buyer]).await,
                None => hold.await,
            }
        })
    })
    .await;
    let mut seated = Vec::new();
    for (i, result) in results.into_iter().enumerate() {
        let (ticket_type, quantity, buyer) = ask(i);
        match result {
            Ok(hold) => {
                assert_eq!(
                    (hold.ticket_type_id, hold.user_id, hold.quantity),
                    (
                        types[ticket_type].id,
                        buyer.map(|buyer| buyers[buyer].id),
                        quantity
                    )
                );
                if ticket_type == 0 {
                    seated.push(hold);
                }
            }
            Err(error) => assert!(
                error.is_sold_out()
                    || error.is_no_seats_together()
                    || error.is_user_limit_exceeded()
                    || error.is_event_limit_exceeded(),
                "unexpected refusal: {error}"
            ),
        }
    }
    cluster
        .on(1, async || {
            for block in each_seat_once(&types[0], &seated).await {
                assert!(
                    block.windows(2).all(|pair| pair[0].row == pair[1].row
                        && pair[0].position + 1 == pair[1].position)
                );
            }
            assert_eq!(consistent(&types[1]).await.unwrap(), Ok(()));
            let pool = pool.fresh().await.unwrap().unwrap();
            let held = fresh(&types[0]).await.held + fresh(&types[1]).await.held;
            assert_eq!(pool.held, held);
            assert!(held <= 30);
            for buyer in buyers.iter() {
                let mut all = 0;
                for ticket_type in types.iter() {
                    let holding: i64 = db::table("ticketing_holds")
                        .filter(col("ticket_type_id").eq(ticket_type.id))
                        .filter(col("user_id").eq(buyer.id) & col("status").eq(HoldStatus::Active))
                        .sum("quantity")
                        .await
                        .unwrap()
                        .unwrap_or(0);
                    assert!(holding <= 3);
                    all += holding;
                }
                let counted: Option<i64> = db::table("ticketing_event_purchases")
                    .filter(col("user_id").eq(buyer.id))
                    .value("quantity")
                    .await
                    .unwrap();
                assert_eq!(counted.unwrap_or(0), all);
                assert!(all <= 4);
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seats_the_sweepers_release_on_every_server_are_held_again_once() {
    let cluster = cluster(3).await;
    let (reserved, old) = cluster
        .on(0, async || {
            let reserved = common::seated(2, 10).await.1;
            let mut old = Vec::new();
            for _ in 0..10 {
                let hold = reserved.hold(2).await.unwrap();
                run_out(hold.id).await;
                old.push(hold.id);
            }
            (reserved, old)
        })
        .await;
    let reserved = Arc::new(reserved);
    let results = race(&cluster, 33, |i| {
        let reserved = Arc::clone(&reserved);
        Box::pin(async move {
            if i < 3 {
                Tickets::sweep().await.unwrap();
                return None;
            }
            for _ in 0..500 {
                match reserved.hold(1).await {
                    Ok(hold) => return Some(hold),
                    Err(error) if error.is_sold_out() => {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Err(error) => panic!("unexpected refusal: {error}"),
                }
            }
            None
        })
    })
    .await;
    let holds: Vec<Hold> = results.into_iter().flatten().collect();
    assert_eq!(holds.len(), 20, "every seat came back and was held again");
    cluster
        .on(1, async || {
            each_seat_once(&reserved, &holds).await;
            assert_eq!(
                outbox("HoldExpired").await,
                10,
                "each old hold expired once"
            );
            for id in old {
                assert_eq!(
                    HoldRecord::find_or_fail(id).await.unwrap().status,
                    HoldStatus::Expired
                );
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seats_released_on_every_server_go_to_the_waitlist_side_by_side_and_to_buyers_once() {
    let cluster = cluster(3).await;
    for _ in 0..5 {
        let (reserved, holds, waiting) = cluster
            .on(0, async || {
                let (_concert, reserved, stalls) = common::seated(1, 10).await;
                let mut holds = Vec::new();
                for seat in stalls
                    .seats()
                    .order_by(Seat::position)
                    .pluck(Seat::id)
                    .await
                    .unwrap()
                {
                    holds.push(reserved.hold_seats([seat]).await.unwrap());
                }
                // Every other seat comes back, so none is beside another, and the line waits
                // for pairs...
                for hold in holds.iter().skip(1).step_by(2) {
                    hold.clone().release().await.unwrap();
                }
                let mut waiting = Vec::new();
                for i in 0..4 {
                    let user = user(&format!("Waiting{i}")).await;
                    reserved.waitlist().join(&user).quantity(2).await.unwrap();
                    waiting.push(user);
                }
                (reserved, holds, waiting)
            })
            .await;
        let (reserved, holds) = (Arc::new(reserved), Arc::new(holds));
        // The other seats come back on every server, as buyers on every server take singles...
        let results = race(&cluster, 15, |i| {
            let (reserved, holds) = (Arc::clone(&reserved), Arc::clone(&holds));
            Box::pin(async move {
                if i < 5 {
                    holds[2 * i].clone().release().await.unwrap();
                    return None;
                }
                for _ in 0..20 {
                    match reserved.hold(1).await {
                        Ok(hold) => return Some(hold),
                        Err(error) if error.is_sold_out() => {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                        Err(error) => panic!("unexpected refusal: {error}"),
                    }
                }
                None
            })
        })
        .await;
        cluster
            .on(1, async || {
                let mut all: Vec<Hold> = results.into_iter().flatten().collect();
                for user in &waiting {
                    for offer in user.holds().await.unwrap() {
                        let pair = offer.seats().get().await.unwrap();
                        assert_eq!(pair[0].position + 1, pair[1].position, "side by side");
                        all.push(offer);
                    }
                }
                each_seat_once(&reserved, &all).await;
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_payment_and_a_new_buyer_racing_for_its_seats_sell_them_once() {
    let cluster = cluster(3).await;
    for _ in 0..10 {
        let (reserved, hold, session, seats) = cluster
            .on(0, async || {
                let (_concert, reserved, stalls) = common::seated(1, 2).await;
                let seats: Vec<i64> = stalls.seats().pluck(Seat::id).await.unwrap();
                let hold = reserved.hold_seats(seats.clone()).await.unwrap();
                let session = hold.checkout().await.unwrap().session_id;
                run_out(hold.id).await;
                (reserved, hold, session, seats)
            })
            .await;
        let gateway = cluster.gateway.clone();
        let (_swept, paid, other) = tokio::join!(
            cluster.on(0, async || Tickets::sweep().await.unwrap()),
            cluster.on(1, async || gateway.pay(&session).await.unwrap()),
            cluster.on(2, async || {
                for _ in 0..50 {
                    match reserved.hold_seats(seats.clone()).await {
                        Ok(hold) => return Some(hold),
                        Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
                    }
                }
                None
            }),
        );
        assert_eq!(paid, Received::Handled);
        cluster
            .on(0, async || {
                let order = Order::first_where(Order::hold_id.eq(hold.id))
                    .await
                    .unwrap()
                    .unwrap();
                match &other {
                    Some(theirs) => {
                        assert_eq!(
                            order.status,
                            OrderStatus::Refunded,
                            "the other buyer was first"
                        );
                        assert_eq!(common::labels(theirs).await.len(), 2);
                        assert!(common::labels(&hold).await.is_empty());
                    }
                    None => {
                        assert_eq!(order.status, OrderStatus::Paid);
                        let tickets = order
                            .tickets()
                            .order_by(Ticket::number)
                            .get()
                            .await
                            .unwrap();
                        assert_eq!(
                            tickets
                                .iter()
                                .map(|ticket| ticket.seat_id)
                                .collect::<Vec<_>>(),
                            seats.iter().copied().map(Some).collect::<Vec<_>>()
                        );
                    }
                }
                assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seat_refunded_on_one_server_is_held_again_once_on_the_others() {
    let cluster = cluster(3).await;
    for _ in 0..5 {
        let (reserved, ticket) = cluster
            .on(0, async || {
                let reserved = common::seated(1, 3).await.1;
                let hold = reserved.hold(3).await.unwrap();
                let order = common::buy(&cluster, &hold).await.order;
                let ticket = order
                    .tickets()
                    .order_by(Ticket::number)
                    .first()
                    .await
                    .unwrap()
                    .unwrap();
                (reserved, ticket)
            })
            .await;
        let seat = ticket.seat_id.unwrap();
        let (reserved, ticket) = (Arc::new(reserved), Arc::new(ticket));
        let refunded = Arc::new(AtomicBool::new(false));
        let results = race(&cluster, 7, |i| {
            let (reserved, ticket) = (Arc::clone(&reserved), Arc::clone(&ticket));
            let refunded = Arc::clone(&refunded);
            Box::pin(async move {
                if i == 0 {
                    let refund = ticket.refund().await;
                    refunded.store(true, Ordering::SeqCst);
                    refund.unwrap();
                    return None;
                }
                // Each buyer tries until the refund is done, then once more, however long the
                // refund took to come...
                loop {
                    let done = refunded.load(Ordering::SeqCst);
                    match reserved.hold_seats([seat]).await {
                        Ok(hold) => return Some(hold),
                        Err(error) if error.is_seat_taken() || error.is_sold_out() => {
                            if done {
                                return None;
                            }
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                        Err(error) => panic!("unexpected refusal: {error}"),
                    }
                }
            })
        })
        .await;
        let holds: Vec<Hold> = results.into_iter().flatten().collect();
        assert_eq!(holds.len(), 1, "one buyer got the seat back");
        cluster
            .on(1, async || {
                each_seat_once(&reserved, &holds).await;
                assert_eq!(
                    (fresh(&reserved).await.sold, fresh(&reserved).await.held),
                    (2, 1)
                );
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seats_put_on_sale_on_two_servers_at_once_are_on_sale_once() {
    let cluster = cluster(2).await;
    let (types, stalls) = cluster
        .on(0, async || {
            let hall = Venue::create().name("Town Hall").await.unwrap();
            let stalls = hall.sections().create().name("Stalls").await.unwrap();
            for row in 0..5 {
                stalls.add_row(common::row_name(row), 1..=10).await.unwrap();
            }
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let mut types = Vec::new();
            for name in ["Reserved", "Also reserved"] {
                types.push(
                    concert
                        .ticket_types()
                        .create()
                        .name(name)
                        .capacity(0)
                        .price(usd(4900))
                        .await
                        .unwrap(),
                );
            }
            (types, stalls)
        })
        .await;
    let (types, stalls) = (Arc::new(types), Arc::new(stalls));
    let added = race(&cluster, 4, |i| {
        let (types, stalls) = (Arc::clone(&types), Arc::clone(&stalls));
        Box::pin(async move { types[i / 2].add_seats(&stalls).await.unwrap() })
    })
    .await;
    assert_eq!(added.iter().sum::<u64>(), 50);
    cluster
        .on(1, async || {
            let mut capacity = 0;
            for ticket_type in types.iter() {
                let fresh = fresh(ticket_type).await;
                assert_eq!(
                    fresh.capacity as u64,
                    ticket_type.seats().count().await.unwrap()
                );
                assert_eq!(consistent(&fresh).await.unwrap(), Ok(()));
                capacity += fresh.capacity;
            }
            assert_eq!(capacity, 50);
            assert_eq!(EventSeat::query().count().await.unwrap(), 50);
        })
        .await;
}

/// An event behind a waiting room that opens in an hour, letting `admit` in each turn, and
/// `buyers` users.
async fn rush_room(admit: i64, every: Duration, buyers: usize) -> (Event, TicketType, Vec<User>) {
    let (concert, ga) = concert(1000).await;
    concert
        .waiting_room()
        .create()
        .opens_at(laravel::now().plus(1.hour()).timestamp())
        .admit(admit)
        .every(every)
        .await
        .unwrap();
    let mut users = Vec::with_capacity(buyers);
    for i in 0..buyers {
        users.push(user(&format!("Buyer{i}")).await);
    }
    (concert, ga, users)
}

/// The entries of the event's waiting room in line order: their user, and when they were let in.
async fn line(concert: &Event) -> Vec<(i64, Option<Timestamp>)> {
    db::table("ticketing_waiting_room_entries")
        .select(["user_id", "admitted_at"])
        .filter(col("event_id").eq(concert.id))
        .order_by("draw")
        .order_by("id")
        .get::<(i64, Option<Timestamp>)>()
        .await
        .unwrap()
}

/// A waiting room's counter.
async fn room(concert: &Event, column: &str) -> i64 {
    db::table("ticketing_waiting_rooms")
        .filter(col("event_id").eq(concert.id))
        .value::<i64>(column)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn buyers_joining_on_three_servers_at_once_get_one_place_each_in_one_line() {
    let cluster = cluster(3).await;
    let (concert, _ga, users) = cluster
        .on(0, async || {
            rush_room(25, Duration::from_secs(10), 120).await
        })
        .await;
    let (concert, users) = (Arc::new(concert), Arc::new(users));

    // Each of the first 100 joins on all three servers at once, before the sale opens...
    let early = race(&cluster, 300, |i| {
        let (concert, users) = (Arc::clone(&concert), Arc::clone(&users));
        Box::pin(async move { concert.waiting_room().join(&users[i / 3]).await.unwrap() })
    })
    .await;
    assert!(
        early
            .iter()
            .all(|admission| matches!(admission, Admission::Early { .. }))
    );
    cluster
        .on(0, async || {
            let entries = line(&concert).await;
            assert_eq!(entries.len(), 100, "one place each");
            common::open_sale(&concert).await;
        })
        .await;

    // ...and the last 20, twice each, once it has...
    let late = race(&cluster, 40, |i| {
        let (concert, users) = (Arc::clone(&concert), Arc::clone(&users));
        Box::pin(async move {
            concert
                .waiting_room()
                .join(&users[100 + i / 2])
                .await
                .unwrap()
        })
    })
    .await;
    assert!(
        late.iter()
            .all(|admission| matches!(admission, Admission::Waiting { .. }))
    );
    let places = race(&cluster, 120, |i| {
        let (concert, users) = (Arc::clone(&concert), Arc::clone(&users));
        Box::pin(async move { common::position(&concert, &users[i]).await })
    })
    .await;
    let mut early_places = places[..100].to_vec();
    early_places.sort_unstable();
    assert_eq!(early_places, (1..=100).collect::<Vec<u64>>());
    let mut late_places = places[100..].to_vec();
    late_places.sort_unstable();
    assert_eq!(
        late_places,
        (101..=120).collect::<Vec<u64>>(),
        "after every early one"
    );
    assert_ne!(
        &places[..100],
        early_places.as_slice(),
        "drawn, not first come"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn servers_letting_a_waiting_room_in_at_once_let_each_turns_batch_in_once_in_line_order() {
    let cluster = cluster(3).await;
    let (concert, _ga, users) = cluster
        .on(0, async || {
            let rush = rush_room(7, Duration::from_secs(10), 100).await;
            for buyer in &rush.2 {
                rush.0.waiting_room().join(buyer).await.unwrap();
            }
            common::open_sale(&rush.0).await;
            rush
        })
        .await;
    for round in 1..=10 {
        let admitted = race(&cluster, 12, |_| {
            Box::pin(async move { WaitingRoom::admit().await.unwrap() })
        })
        .await;
        assert_eq!(admitted.iter().sum::<u64>(), 7, "round {round}");
        cluster
            .on(0, async || common::next_turn(&concert).await)
            .await;
    }
    cluster
        .on(1, async || {
            let entries = line(&concert).await;
            let let_in = entries.iter().take_while(|(_, at)| at.is_some()).count();
            assert_eq!(let_in, 70, "the first 70 in line, and nobody after them");
            assert!(entries[70..].iter().all(|(_, at)| at.is_none()));
            assert_eq!(
                (
                    room(&concert, "batches").await,
                    room(&concert, "admitted").await
                ),
                (10, 70)
            );
            assert_eq!(outbox("WaitingRoomAdmitted").await, 70);
            for buyer in &users {
                let place = entries.iter().position(|(id, _)| *id == buyer.id).unwrap();
                let admission = concert
                    .waiting_room()
                    .admission(buyer)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(matches!(admission, Admission::Admitted { .. }), place < 70);
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_killed_mid_batch_leaves_its_turn_to_the_others() {
    let mut cluster = cluster(3).await;
    let (concert, _ga, _users) = cluster
        .on(0, async || {
            let rush = rush_room(5, Duration::from_secs(10), 20).await;
            for buyer in &rush.2 {
                rush.0.waiting_room().join(buyer).await.unwrap();
            }
            common::open_sale(&rush.0).await;
            rush
        })
        .await;
    let concert = Arc::new(concert);
    // Server 2 holds the first in line's row, so server 0 takes the turn and then waits for it,
    // mid-batch (SQLite has one lock, so there server 0 waits to take the turn)...
    let first = cluster.on(2, async || line(&concert).await[0].0).await;
    let (locked, release) = (
        tokio::sync::oneshot::channel(),
        tokio::sync::oneshot::channel::<()>(),
    );
    let (locked_tx, locked_rx) = locked;
    let (release_tx, release_rx) = release;
    let holder = {
        let (app, concert) = (cluster.apps[2].clone(), Arc::clone(&concert));
        tokio::spawn(async move {
            app.scope(async || {
                db::transaction(async |_| {
                    db::table("ticketing_waiting_room_entries")
                        .filter(col("event_id").eq(concert.id) & col("user_id").eq(first))
                        .update(values! { used: 0 })
                        .await?;
                    let _ = locked_tx.send(());
                    let _ = release_rx.await;
                    Ok::<_, laravel::Error>(())
                })
                .await
                .unwrap();
            })
            .await;
        })
    };
    locked_rx.await.unwrap();
    let doomed = {
        let app = cluster.apps[0].clone();
        tokio::spawn(async move { app.scope(async || WaitingRoom::admit().await).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!doomed.is_finished(), "server 0 is waiting mid-batch");
    doomed.abort();
    assert!(doomed.await.unwrap_err().is_cancelled());
    drop(cluster.apps.remove(0));
    release_tx.send(()).unwrap();
    holder.await.unwrap();

    // ...and the others take the turn it never finished, once...
    let added = cluster.add().clone();
    let admitted = race(&cluster, 6, |_| {
        Box::pin(async { WaitingRoom::admit().await.unwrap() })
    })
    .await;
    assert_eq!(admitted.iter().sum::<u64>(), 5);
    added
        .scope(async || {
            let entries = line(&concert).await;
            assert!(entries[..5].iter().all(|(_, at)| at.is_some()));
            assert!(entries[5..].iter().all(|(_, at)| at.is_none()));
            assert_eq!(
                (
                    room(&concert, "batches").await,
                    room(&concert, "admitted").await
                ),
                (1, 5)
            );
            assert_eq!(outbox("WaitingRoomAdmitted").await, 5);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_keeps_its_rate_and_its_order_when_servers_are_killed_and_added_mid_rush() {
    const EVERY: Duration = Duration::from_millis(20);
    let mut cluster = cluster(3).await;
    let (concert, _ga, _users) = cluster
        .on(0, async || {
            let rush = rush_room(3, EVERY, 240).await;
            for buyer in &rush.2 {
                rush.0.waiting_room().join(buyer).await.unwrap();
            }
            common::open_sale(&rush.0).await;
            rush
        })
        .await;
    let concert = Arc::new(concert);
    // Each server lets turns in as fast as it can, as its tick would if it ticked that often...
    let start = |app: &Application| {
        let (app, concert) = (app.clone(), Arc::clone(&concert));
        tokio::spawn(async move {
            app.scope(async || {
                while room(&concert, "admitted").await < 240 {
                    WaitingRoom::admit().await.unwrap();
                    tokio::task::yield_now().await;
                }
            })
            .await;
        })
    };
    let mut admitters: Vec<_> = cluster.apps.iter().map(start).collect();
    // ...while one is killed mid-batch, and another started, again and again...
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let killed = admitters.remove(0);
        killed.abort();
        let _ = killed.await;
        drop(cluster.apps.remove(0));
        admitters.push(start(cluster.add()));
    }
    for admitter in admitters {
        admitter.await.unwrap();
    }
    cluster
        .on(0, async || {
            let entries = line(&concert).await;
            let times: Vec<Timestamp> = entries.iter().map(|(_, at)| at.unwrap()).collect();
            assert!(times.is_sorted(), "let in in line order");
            assert_eq!(
                (
                    room(&concert, "batches").await,
                    room(&concert, "admitted").await
                ),
                (80, 240)
            );
            assert_eq!(
                outbox("WaitingRoomAdmitted").await,
                240,
                "each once, as its entry was"
            );
            // Turn k is due 20ms after turn k - 1, however many servers came and went...
            let span = times[239].duration_since(times[0]);
            assert!(
                span >= laravel::time::SignedDuration::try_from(
                    EVERY * 79 - Duration::from_millis(100)
                )
                .unwrap(),
                "80 turns 20ms apart took {span:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_admission_used_on_three_servers_at_once_never_holds_more_than_its_quantity() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (ga, reserved, users) = cluster
        .on(0, async || {
            let (concert, reserved, _stalls) = common::seated(4, 10).await;
            let ga = concert
                .ticket_types()
                .create()
                .name("General admission")
                .capacity(200)
                .price(usd(4900))
                .await
                .unwrap();
            concert
                .waiting_room()
                .create()
                .max_per_admission(5)
                .await
                .unwrap();
            let mut users = Vec::new();
            for i in 0..12 {
                let buyer = user(&format!("Buyer{i}")).await;
                concert.waiting_room().join(&buyer).await.unwrap();
                users.push(buyer);
            }
            assert_eq!(WaitingRoom::admit().await.unwrap(), 12);
            let mut tokens = Vec::new();
            for buyer in &users {
                tokens.push(common::token(&concert, buyer).await);
            }
            (
                ga,
                reserved,
                users.into_iter().zip(tokens).collect::<Vec<_>>(),
            )
        })
        .await;
    let (ga, reserved, users) = (Arc::new(ga), Arc::new(reserved), Arc::new(users));
    let hold = |i: usize| {
        let (ga, reserved, users) = (Arc::clone(&ga), Arc::clone(&reserved), Arc::clone(&users));
        Box::pin(async move {
            let (buyer, token) = &users[i % users.len()];
            let ticket_type = if i.is_multiple_of(2) {
                &*ga
            } else {
                &*reserved
            };
            ticket_type.hold(1).for_user(buyer).admission(token).await
        }) as std::pin::Pin<Box<dyn Future<Output = laravel::Result<Hold>> + Send>>
    };

    // Ten holds of one for each buyer's admission of five, at once, on servers batching or not...
    let results = race(&cluster, 120, hold).await;
    let mut held: Vec<Hold> = Vec::new();
    for result in results {
        match result {
            Ok(hold) => held.push(hold),
            Err(error) => assert!(error.is_admission_used_up(), "{error}"),
        }
    }
    assert_eq!(held.len(), 60, "five each");
    // ...then two of each buyer's released, as four more are tried...
    let released = Arc::new(Mutex::new(held.split_off(36)));
    let more = race(&cluster, 72, |i| {
        let (hold, released) = (hold(i), Arc::clone(&released));
        Box::pin(async move {
            if i < 24 {
                let gone = released.lock().unwrap().pop().unwrap();
                gone.release().await.map(|()| None)
            } else {
                hold.await.map(Some)
            }
        }) as std::pin::Pin<Box<dyn Future<Output = laravel::Result<Option<Hold>>> + Send>>
    })
    .await;
    for result in more {
        if let Err(error) = result {
            assert!(error.is_admission_used_up(), "{error}");
        }
    }
    cluster
        .on(2, async || {
            for (buyer, _) in users.iter() {
                let used: i64 = db::table("ticketing_waiting_room_entries")
                    .filter(col("user_id").eq(buyer.id))
                    .value("used")
                    .await
                    .unwrap()
                    .unwrap();
                let holding = HoldRecord::query()
                    .filter(
                        HoldRecord::user_id.eq(buyer.id)
                            & HoldRecord::status.eq(HoldStatus::Active),
                    )
                    .sum::<i64>(HoldRecord::quantity)
                    .await
                    .unwrap()
                    .unwrap_or(0);
                assert_eq!(
                    used, holding,
                    "{}'s admission counts their holds",
                    buyer.name
                );
                assert!(used <= 5);
            }
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn holds_without_an_admission_take_nothing_of_a_sale_behind_a_waiting_room_on_any_server() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (ga, reserved, users) = cluster
        .on(0, async || {
            let (concert, reserved, _stalls) = common::seated(4, 10).await;
            let ga = concert
                .ticket_types()
                .create()
                .name("General admission")
                .capacity(100)
                .price(usd(4900))
                .await
                .unwrap();
            concert
                .waiting_room()
                .create()
                .max_per_admission(1)
                .await
                .unwrap();
            let mut users = Vec::new();
            for i in 0..60 {
                let buyer = user(&format!("Buyer{i}")).await;
                concert.waiting_room().join(&buyer).await.unwrap();
                users.push(buyer);
            }
            WaitingRoom::admit().await.unwrap();
            let mut admitted = Vec::new();
            for buyer in users {
                let token = common::token(&concert, &buyer).await;
                admitted.push((buyer, token));
            }
            (ga, reserved, admitted)
        })
        .await;
    let (ga, reserved, users) = (Arc::new(ga), Arc::new(reserved), Arc::new(users));
    // A third with their admission, a third the same buyers without it, and a third guests, all
    // at once, standing and seated, on servers batching and not...
    let results = race(&cluster, 180, |i| {
        let (ga, reserved, users) = (Arc::clone(&ga), Arc::clone(&reserved), Arc::clone(&users));
        Box::pin(async move {
            let (buyer, token) = &users[i / 3];
            let ticket_type = if i.is_multiple_of(2) {
                &*ga
            } else {
                &*reserved
            };
            let hold = match i % 3 {
                0 => ticket_type.hold(1).for_user(buyer).admission(token).await,
                1 => ticket_type.hold(1).for_user(buyer).await,
                _ => ticket_type.hold(1).await,
            };
            (i % 3, hold.map(|hold| hold.quantity))
        })
    })
    .await;
    for (kind, result) in &results {
        match (kind, result) {
            (0, Ok(1)) => {}
            (0, other) => panic!("an admitted hold failed: {other:?}"),
            (_, Err(error)) => assert!(error.is_admission_required(), "{error}"),
            (_, Ok(_)) => panic!("a hold without an admission was made"),
        }
    }
    cluster
        .on(1, async || {
            let (ga, reserved) = (fresh(&ga).await, fresh(&reserved).await);
            assert_eq!(
                ga.held + reserved.held,
                60,
                "the admitted holds, and nothing else"
            );
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
            assert_eq!(consistent(&reserved).await.unwrap(), Ok(()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admissions_and_turns_keep_the_databases_time_whatever_the_servers_clocks_say() {
    let cluster = cluster(3).await;
    cluster.apps[1].travel(3.hours());
    cluster.apps[2].travel(-(3.hours()));
    let (concert, ga, users) = cluster
        .on(0, async || {
            let rush = rush_room(10, Duration::from_secs(10), 1).await;
            rush.0
                .waiting_room()
                .create()
                .admission_lasts(2.seconds())
                .await
                .unwrap();
            rush
        })
        .await;
    let buyer = &users[0];
    cluster
        .on(1, async || {
            assert!(matches!(
                concert.waiting_room().join(buyer).await.unwrap(),
                Admission::Early { .. }
            ));
            assert_eq!(
                WaitingRoom::admit().await.unwrap(),
                0,
                "not open by the database's time"
            );
        })
        .await;
    cluster
        .on(0, async || common::open_sale(&concert).await)
        .await;
    let token = cluster
        .on(2, async || {
            assert_eq!(
                WaitingRoom::admit().await.unwrap(),
                1,
                "open by the database's time"
            );
            common::token(&concert, buyer).await
        })
        .await;
    cluster
        .on(1, async || {
            let _hold = ga.hold(1).for_user(buyer).admission(&token).await.unwrap();
        })
        .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    cluster
        .on(2, async || {
            let late = ga.hold(1).for_user(buyer).admission(&token).await;
            assert!(late.unwrap_err().is_admission_expired());
            assert_eq!(
                concert.waiting_room().admission(buyer).await.unwrap(),
                Some(Admission::Expired)
            );
        })
        .await;
}

/// Each hold's parts, checking every hold of a bundle has a part of each of its ticket types, as
/// many as the bundle has of it times its bundles, all active.
async fn whole(hold: &Hold, items: &[(i64, i64)]) {
    let parts: Vec<_> = hold
        .parts()
        .await
        .unwrap()
        .into_iter()
        .map(|part| (part.ticket_type_id, part.quantity, part.status))
        .collect();
    let bundles = hold.bundle_quantity.unwrap_or(1);
    let expected: Vec<_> = items
        .iter()
        .map(|&(ticket_type, each)| (ticket_type, each * bundles, HoldStatus::Active))
        .collect();
    assert_eq!(parts, expected, "hold {} is whole", hold.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bundles_and_their_ticket_types_rushed_on_three_servers_are_held_whole_or_not_at_all() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    // Two days in one pool, parking on its own, three bundles of them and each alone...
    let (ticket_types, bundles, buyers) = cluster
        .on(0, async || {
            let (concert, weekend, [saturday, sunday, parking]) = common::weekend(40, 25).await;
            let grounds = concert
                .pools()
                .create()
                .name("Grounds")
                .capacity(60)
                .await
                .unwrap();
            for ticket_type in [&saturday, &sunday] {
                db::table("ticketing_ticket_types")
                    .filter(col("id").eq(ticket_type.id))
                    .update(values! { pool_id: grounds.id, max_per_user: 4 })
                    .await
                    .unwrap();
            }
            let days = concert
                .bundles()
                .create()
                .name("Both days")
                .price(usd(14000))
                .await
                .unwrap();
            days.add(&saturday).await.unwrap();
            days.add(&sunday).await.unwrap();
            let drive = concert
                .bundles()
                .create()
                .name("Sunday by car")
                .price(usd(9000))
                .await
                .unwrap();
            drive.add(&sunday).await.unwrap();
            drive.add(&parking).quantity(2).await.unwrap();
            let mut buyers = Vec::new();
            for i in 0..20 {
                buyers.push(user(&format!("Buyer{i}")).await);
            }
            let ticket_types = [
                fresh(&saturday).await,
                fresh(&sunday).await,
                fresh(&parking).await,
            ];
            (ticket_types, [weekend, days, drive], buyers)
        })
        .await;
    let [saturday, sunday, parking] = &ticket_types;
    let items = [
        vec![(saturday.id, 1), (sunday.id, 1), (parking.id, 1)],
        vec![(saturday.id, 1), (sunday.id, 1)],
        vec![(sunday.id, 1), (parking.id, 2)],
        vec![(saturday.id, 1)],
        vec![(parking.id, 1)],
    ];
    let shared = Arc::new((ticket_types.clone(), bundles, buyers));

    let results = race(&cluster, 300, |i| {
        let shared = Arc::clone(&shared);
        Box::pin(async move {
            let (ticket_types, bundles, buyers) = &*shared;
            let buyer = &buyers[i % buyers.len()];
            let quantity = 1 + i64::from(i % 5 < 3 && i % 2 == 0);
            let hold = match i % 5 {
                0..3 => (bundles[i % 5]).hold(quantity),
                3 => ticket_types[0].hold(quantity),
                _ => ticket_types[2].hold(quantity),
            };
            let hold = if i % 3 == 0 {
                hold.await
            } else {
                hold.for_user(buyer).await
            };
            (i % 5, quantity, (i % 3 != 0).then_some(buyer.id), hold)
        })
    })
    .await;

    let other: Vec<_> = results
        .iter()
        .filter_map(|(.., result)| result.as_ref().err())
        .filter(|error| !error.is_sold_out() && !error.is_user_limit_exceeded())
        .map(ToString::to_string)
        .collect();
    assert!(other.is_empty(), "unexpected failures: {other:?}");
    cluster
        .on(2, async || {
            for (kind, _, _, result) in &results {
                if let Ok(hold) = result {
                    whole(hold, &items[*kind]).await;
                }
            }
            let [saturday, sunday, parking] = [
                fresh(saturday).await,
                fresh(sunday).await,
                fresh(parking).await,
            ];
            for ticket_type in [&saturday, &sunday, &parking] {
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
            }
            let pool: i64 = db::table("ticketing_pools")
                .value("held")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pool, saturday.held + sunday.held);
            assert!(pool <= 60 && parking.held <= 25);
            // Nothing is let go in the rush, so what's left only shrinks, and a buyer's counts
            // only grow: a hold refused doesn't fit what's left at the end, or its buyer's limit.
            let counts: Vec<(i64, i64, i64)> = db::table("ticketing_purchases")
                .select(["user_id", "ticket_type_id", "quantity"])
                .get()
                .await
                .unwrap();
            let types = [&saturday, &sunday, &parking];
            for (kind, quantity, buyer, result) in &results {
                let Err(refusal) = result else { continue };
                let needs: Vec<(&TicketType, i64)> = (items[*kind].iter())
                    .map(|&(id, each)| {
                        let ticket_type = types.into_iter().find(|of| of.id == id).unwrap();
                        (ticket_type, each * quantity)
                    })
                    .collect();
                let fits = if refusal.is_sold_out() {
                    let pooled: i64 = (needs.iter())
                        .filter(|(ticket_type, _)| ticket_type.pool_id.is_some())
                        .map(|(_, need)| need)
                        .sum();
                    pooled <= 60 - pool
                        && (needs.iter())
                            .all(|(ticket_type, need)| *need <= ticket_type.available())
                } else {
                    buyer.is_none_or(|buyer| {
                        needs.iter().all(|(ticket_type, need)| {
                            let counted = (counts.iter())
                                .find(|&&(user, of, _)| (user, of) == (buyer, ticket_type.id))
                                .map_or(0, |&(.., counted)| counted);
                            ticket_type
                                .max_per_user
                                .is_none_or(|max| counted + need <= max)
                        })
                    })
                };
                assert!(
                    !fits,
                    "kind {kind} of {quantity} refused though it fits: {refusal}"
                );
            }
            // Each buyer's counts are what their holds have...
            for (table, column, of) in [
                ("ticketing_purchases", "ticket_type_id", saturday.id),
                ("ticketing_purchases", "ticket_type_id", sunday.id),
                ("ticketing_event_purchases", "event_id", saturday.event_id),
            ] {
                let counts: Vec<(i64, i64)> = db::table(table)
                    .select(["user_id", "quantity"])
                    .filter(col(column).eq(of))
                    .get()
                    .await
                    .unwrap();
                for (user, counted) in counts {
                    let holds = db::table("ticketing_holds")
                        .filter(col("user_id").eq(user) & col("status").eq("active"));
                    let holds = if table == "ticketing_purchases" {
                        holds.filter(col("ticket_type_id").eq(of))
                    } else {
                        holds
                    };
                    let has: i64 = holds.sum("quantity").await.unwrap().unwrap_or(0);
                    assert_eq!(counted, has, "{table} of user {user}");
                }
            }
            let parts = HoldRecord::query().count().await.unwrap();
            assert_eq!(outbox("TicketsHeld").await, parts);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_of_bundle_holds_gives_each_every_part_or_none_in_the_order_they_came() {
    let cluster = cluster_with(2, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i == 0).to_string())
    })
    .await;
    let (bundle, saturday, parking, buyers) = cluster
        .on(0, async || {
            let concert = Event::create().name("Rust Fest").await.unwrap();
            let saturday = concert
                .ticket_types()
                .create()
                .name("Saturday")
                .capacity(5)
                .price(usd(7900))
                .max_per_user(2)
                .await
                .unwrap();
            let parking = concert
                .ticket_types()
                .create()
                .name("Parking")
                .capacity(3)
                .price(usd(2000))
                .await
                .unwrap();
            let bundle = concert
                .bundles()
                .create()
                .name("Saturday by car")
                .price(usd(9000))
                .await
                .unwrap();
            bundle.add(&saturday).await.unwrap();
            bundle.add(&parking).await.unwrap();
            let mut buyers = Vec::new();
            for name in ["Taylor", "Abigail", "Jess"] {
                buyers.push(user(name).await);
            }
            (bundle, saturday, parking, buyers)
        })
        .await;
    let (bundle, buyers) = (Arc::new(bundle), Arc::new(buyers));
    let reads = statements(&cluster, 0, &["ticketing_bundle_items"]).await;

    // Server 1 keeps parking's row locked while server 0's holds queue up behind it...
    let blocker = lock_on_server_1(
        &cluster,
        TYPES,
        col("id").eq(parking.id),
        Duration::from_secs(1),
    )
    .await;
    // Who holds how many: Taylor, Abigail, Taylor again, Jess, a guest.
    let asks = [
        (Some(0), 2),
        (Some(1), 2),
        (Some(0), 1),
        (Some(2), 1),
        (None, 1),
    ];
    let mut holds = Vec::new();
    for (buyer, quantity) in asks {
        let (app, bundle, buyers) = (
            cluster.apps[0].clone(),
            Arc::clone(&bundle),
            Arc::clone(&buyers),
        );
        holds.push(tokio::spawn(async move {
            app.scope(async || {
                let hold = bundle.hold(quantity);
                match buyer {
                    Some(buyer) => hold.for_user(&buyers[buyer]).await,
                    None => hold.await,
                }
            })
            .await
        }));
        // So they reach the writer in this order, with room for a slow runner...
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for hold in holds {
        results.push(hold.await.unwrap());
    }

    // The first hold is a batch of its own, and the others one batch, each reading the bundle's
    // ticket types once...
    assert_eq!(reads.load(Ordering::Relaxed), 2);
    // Abigail's two weekends got Saturdays but not parking, so the next got hers...
    let (taylor, jess) = (buyers[0].id, buyers[2].id);
    let held: Vec<_> = results
        .iter()
        .map(|result| {
            result
                .as_ref()
                .map(|hold| (hold.user_id, hold.bundle_quantity))
                .ok()
        })
        .collect();
    assert_eq!(
        held,
        [
            Some((Some(taylor), Some(2))),
            None,
            None,
            Some((Some(jess), Some(1))),
            None
        ]
    );
    let refusals: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().err().map(common::error))
        .collect();
    assert!(
        matches!(
            refusals.as_slice(),
            [
                Error::SoldOut {
                    requested: 2,
                    available: 1,
                    ..
                },
                Error::UserLimitExceeded {
                    max: 2,
                    already: 2,
                    ..
                },
                Error::SoldOut {
                    requested: 1,
                    available: 0,
                    ..
                },
            ]
        ),
        "{refusals:?}"
    );
    cluster
        .on(1, async || {
            for ticket_type in [&saturday, &parking] {
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
                assert_eq!(fresh(ticket_type).await.held, 3);
            }
            assert_eq!(outbox("TicketsHeld").await, 4);
            for (buyer, counted) in [(0, 2), (1, 0), (2, 1)] {
                let quantity: Option<i64> = db::table("ticketing_purchases")
                    .filter(col("user_id").eq(buyers[buyer].id))
                    .filter(col("ticket_type_id").eq(saturday.id))
                    .value("quantity")
                    .await
                    .unwrap();
                assert_eq!(quantity.unwrap_or(0), counted);
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_of_bundle_holds_shares_out_a_pool_its_ticket_types_share_as_if_one_by_one() {
    let cluster = cluster_with(2, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i == 0).to_string())
    })
    .await;
    let (both, days) = cluster
        .on(0, async || {
            let (concert, _weekend, [saturday, sunday, _parking]) = common::weekend(10, 10).await;
            let grounds = concert
                .pools()
                .create()
                .name("Grounds")
                .capacity(5)
                .await
                .unwrap();
            for day in [&saturday, &sunday] {
                db::table("ticketing_ticket_types")
                    .filter(col("id").eq(day.id))
                    .update(values! { pool_id: grounds.id })
                    .await
                    .unwrap();
            }
            let both = concert
                .bundles()
                .create()
                .name("Both days")
                .price(usd(14000))
                .await
                .unwrap();
            both.add(&saturday).await.unwrap();
            both.add(&sunday).await.unwrap();
            (both, [fresh(&saturday).await, fresh(&sunday).await])
        })
        .await;
    let both = Arc::new(both);

    // Server 1 keeps Sunday's row locked while four holds of both days queue on server 0: the
    // first is a batch of its own, and the other three one batch, whose Saturdays take the pool's
    // last three and whose Sundays find none left...
    let blocker = lock_on_server_1(
        &cluster,
        TYPES,
        col("id").eq(days[1].id),
        Duration::from_secs(1),
    )
    .await;
    let mut holds = Vec::new();
    for _ in 0..4 {
        let (app, both) = (cluster.apps[0].clone(), Arc::clone(&both));
        holds.push(tokio::spawn(async move {
            app.scope(async || both.hold(1).await).await
        }));
        // So they reach the writer in this order, with room for a slow runner...
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for hold in holds {
        results.push(
            hold.await
                .unwrap()
                .map(|hold| hold.id)
                .map_err(|error| common::error(&error)),
        );
    }

    // ...so the second gets the pool's last two, and the others are refused, as one by one...
    assert!(results[0].is_ok() && results[1].is_ok(), "{results:?}");
    for refused in &results[2..] {
        assert!(
            matches!(
                refused,
                Err(Error::SoldOut {
                    requested: 1,
                    available: 0,
                    ..
                })
            ),
            "{results:?}"
        );
    }
    cluster
        .on(1, async || {
            for day in &days {
                assert_eq!(fresh(day).await.held, 2);
                assert_eq!(consistent(day).await.unwrap(), Ok(()));
            }
            let pool: Option<i64> = db::table("ticketing_pools").value("held").await.unwrap();
            assert_eq!(pool, Some(4));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_of_bundle_holds_seats_and_counts_a_part_whose_pool_its_other_part_took_first() {
    let cluster = cluster_with(2, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i == 0).to_string())
    })
    .await;
    let (both, sunday, taylor) = cluster
        .on(1, async || {
            let hall = Venue::create().name("Town Hall").await.unwrap();
            let stalls = hall.sections().create().name("Stalls").await.unwrap();
            stalls.add_row("A", 1..=10).await.unwrap();
            let concert = Event::create()
                .name("Rust Fest")
                .venue(&hall)
                .await
                .unwrap();
            let grounds = concert
                .pools()
                .create()
                .name("Grounds")
                .capacity(5)
                .await
                .unwrap();
            let saturday = concert
                .ticket_types()
                .create()
                .name("Saturday")
                .capacity(10)
                .price(usd(7900))
                .pool(&grounds)
                .await
                .unwrap();
            let sunday = concert
                .ticket_types()
                .create()
                .name("Sunday")
                .capacity(0)
                .price(usd(7900))
                .pool(&grounds)
                .max_per_user(1)
                .await
                .unwrap();
            sunday.add_seats(&stalls).await.unwrap();
            let both = concert
                .bundles()
                .create()
                .name("Both days")
                .price(usd(14000))
                .await
                .unwrap();
            both.add(&saturday).await.unwrap();
            both.add(&sunday).await.unwrap();
            let taylor = user("Taylor").await;
            let sunday = fresh(&sunday).await;
            let _seat = sunday.hold(1).for_user(&taylor).await.unwrap();
            (both, sunday, taylor)
        })
        .await;
    let (both, taylor) = (Arc::new(both), Arc::new(taylor));

    // Server 1 keeps Sunday's row locked while three holds of both days queue on server 0: a
    // guest's, a batch of its own, then Taylor's and another guest's, whose Saturdays take the
    // pool's last two, so their Sundays share out what those leave...
    let blocker = lock_on_server_1(
        &cluster,
        TYPES,
        col("id").eq(sunday.id),
        Duration::from_secs(1),
    )
    .await;
    let mut holds = Vec::new();
    for signed_in in [false, true, false] {
        let (app, both, taylor) = (
            cluster.apps[0].clone(),
            Arc::clone(&both),
            Arc::clone(&taylor),
        );
        holds.push(tokio::spawn(async move {
            app.scope(async || {
                let hold = if signed_in {
                    both.hold(1).for_user(&*taylor).await?
                } else {
                    both.hold(1).await?
                };
                Ok::<_, laravel::Error>(hold.seats().get().await?.len())
            })
            .await
        }));
        // So they reach the writer in this order, with room for a slow runner...
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    blocker.await.unwrap().unwrap();
    let mut results = Vec::new();
    for hold in holds {
        results.push(hold.await.unwrap().map_err(|error| common::error(&error)));
    }

    // ...Taylor's past their one Sunday, so the guest behind gets it, with a seat...
    assert!(
        matches!(
            results.as_slice(),
            [
                Ok(1),
                Err(Error::UserLimitExceeded {
                    max: 1,
                    already: 1,
                    ..
                }),
                Ok(1)
            ]
        ),
        "{results:?}"
    );
    cluster
        .on(1, async || {
            assert_eq!(consistent(&sunday).await.unwrap(), Ok(()));
            assert_eq!(fresh(&sunday).await.held, 3);
            let counted: Option<i64> = db::table("ticketing_purchases")
                .filter(col("user_id").eq(taylor.id) & col("ticket_type_id").eq(sunday.id))
                .value("quantity")
                .await
                .unwrap();
            assert_eq!(counted, Some(1));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweeper_on_every_server_ends_each_bundle_hold_and_all_its_parts_once() {
    let cluster = cluster(3).await;
    let ticket_types = cluster
        .on(0, async || {
            let (_concert, weekend, ticket_types) = common::weekend(40, 40).await;
            for _ in 0..20 {
                let hold = weekend.hold(2).await.unwrap();
                run_out(hold.id).await;
            }
            ticket_types
        })
        .await;
    let sweeps = race(&cluster, 6, |_| {
        Box::pin(async { Tickets::sweep().await.unwrap() })
    })
    .await;
    assert_eq!(
        sweeps.iter().map(|sweep| sweep.expired_holds).sum::<u64>(),
        20
    );
    cluster
        .on(1, async || {
            for ticket_type in &ticket_types {
                assert_eq!(fresh(ticket_type).await.held, 0);
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
            }
            assert_eq!(outbox("HoldExpired").await, 60);
            let active = HoldRecord::query()
                .filter(HoldRecord::status.eq(HoldStatus::Active))
                .count()
                .await
                .unwrap();
            assert_eq!(active, 0);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_bundle_payment_and_a_buyer_racing_for_one_of_its_parts_sell_it_once() {
    let cluster = cluster(3).await;
    for _ in 0..10 {
        let (ticket_types, hold, session) = cluster
            .on(0, async || {
                let (_concert, weekend, ticket_types) = common::weekend(10, 1).await;
                let hold = weekend.hold(1).await.unwrap();
                let session = hold.checkout().await.unwrap().session_id;
                run_out(hold.id).await;
                (ticket_types, hold, session)
            })
            .await;
        let gateway = cluster.gateway.clone();
        let parking = &ticket_types[2];
        let (_swept, paid, other) = tokio::join!(
            cluster.on(0, async || Tickets::sweep().await.unwrap()),
            cluster.on(1, async || gateway.pay(&session).await.unwrap()),
            cluster.on(2, async || {
                for _ in 0..50 {
                    match parking.hold(1).await {
                        Ok(hold) => return Some(hold),
                        Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
                    }
                }
                None
            }),
        );
        assert_eq!(paid, Received::Handled);
        cluster
            .on(0, async || {
                let order = Order::first_where(Order::hold_id.eq(hold.id))
                    .await
                    .unwrap()
                    .unwrap();
                let sold = if other.is_some() {
                    assert_eq!(order.status, OrderStatus::Refunded, "the buyer was first");
                    0
                } else {
                    assert_eq!(order.status, OrderStatus::Paid);
                    assert_eq!(order.tickets().count().await.unwrap(), 3);
                    1
                };
                for ticket_type in &ticket_types {
                    let ticket_type = fresh(ticket_type).await;
                    assert_eq!(
                        ticket_type.sold, sold,
                        "{} sold with the rest",
                        ticket_type.name
                    );
                    assert_eq!(consistent(&ticket_type).await.unwrap(), Ok(()));
                }
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tickets_of_one_bundle_refunded_on_two_servers_refund_it_once() {
    let cluster = cluster(2).await;
    for _ in 0..10 {
        let (ticket_types, order, tickets) = cluster
            .on(0, async || {
                let (_concert, weekend, ticket_types) = common::weekend(10, 10).await;
                let hold = weekend.hold(2).await.unwrap();
                let order = common::buy(&cluster, &hold).await.order;
                let tickets = order
                    .tickets()
                    .order_by(Ticket::number)
                    .get()
                    .await
                    .unwrap();
                (ticket_types, order, tickets)
            })
            .await;
        // Saturday's and parking's tickets of the first weekend, one on each server...
        let tickets = Arc::new([tickets[0].clone(), tickets[4].clone()]);
        let results = race(&cluster, 2, |i| {
            let tickets = Arc::clone(&tickets);
            Box::pin(async move { tickets[i].refund().await.map(|refund| refund.quantity) })
        })
        .await;
        assert_eq!(
            results
                .iter()
                .filter_map(|result| result.as_ref().ok())
                .collect::<Vec<_>>(),
            [&3]
        );
        let refusal = results.into_iter().find_map(Result::err).unwrap();
        assert!(refusal.is_ticket_void(), "{refusal:?}");
        cluster
            .on(1, async || {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(order.refunded, usd(12_900));
                assert_eq!(order.status, OrderStatus::Paid);
                for ticket_type in &ticket_types {
                    assert_eq!(fresh(ticket_type).await.sold, 1, "its stock came back once");
                }
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admission_on_three_servers_holds_bundles_and_tickets_within_its_quantity() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (concert, weekend, ticket_types, buyers, tokens) = cluster
        .on(0, async || {
            let (concert, weekend, ticket_types) = common::weekend(100, 100).await;
            concert
                .waiting_room()
                .create()
                .max_per_admission(5)
                .await
                .unwrap();
            let mut buyers = Vec::new();
            for i in 0..6 {
                let buyer = user(&format!("Buyer{i}")).await;
                concert.waiting_room().join(&buyer).await.unwrap();
                buyers.push(buyer);
            }
            WaitingRoom::admit().await.unwrap();
            let mut tokens = Vec::new();
            for buyer in &buyers {
                tokens.push(common::token(&concert, buyer).await);
            }
            (concert, weekend, ticket_types, buyers, tokens)
        })
        .await;
    let shared = Arc::new((weekend, ticket_types.clone(), buyers, tokens));
    // Each buyer tries two weekends of three tickets and two Saturdays, on every server at once,
    // and releases some, so only some fit in five...
    let results = race(&cluster, 6 * 4, |i| {
        let shared = Arc::clone(&shared);
        Box::pin(async move {
            let (weekend, ticket_types, buyers, tokens) = &*shared;
            let (buyer, token) = (&buyers[i % 6], &tokens[i % 6]);
            let hold = if i / 6 < 2 {
                weekend.hold(1)
            } else {
                ticket_types[0].hold(1)
            };
            let hold = hold.for_user(buyer).admission(token).await;
            if let (Ok(hold), true) = (&hold, i % 4 == 0) {
                hold.clone().release().await.unwrap();
                return Err(true);
            }
            hold.map(|hold| hold.id)
                .map_err(|error| error.is_admission_used_up() || panic!("{error:?}"))
        })
    })
    .await;
    assert!(results.iter().any(Result::is_ok));
    cluster
        .on(2, async || {
            let entries: Vec<(i64, i64)> = db::table("ticketing_waiting_room_entries")
                .select(["user_id", "used"])
                .filter(col("event_id").eq(concert.id))
                .get()
                .await
                .unwrap();
            for (user, used) in entries {
                let held: i64 = db::table("ticketing_holds")
                    .filter(col("user_id").eq(user) & col("status").eq("active"))
                    .sum("quantity")
                    .await
                    .unwrap()
                    .unwrap_or(0);
                assert_eq!(used, held, "user {user}'s admission counts their holds");
                assert!(used <= 5);
            }
            for ticket_type in &ticket_types {
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
            }
        })
        .await;
}

/// The load test: run with `cargo test --release --test distributed load -- --ignored --nocapture`,
/// against PostgreSQL through `TEST_DATABASE_URL`. It prints holds per second with batching off
/// and on, for standing tickets, for seats picked best first and for bundles of a ticket and
/// parking, as guests, as signed-in buyers and through a waiting room, and fails on any oversell.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a load test: run it with --ignored"]
async fn load() {
    let tickets: i64 = std::env::var("LOAD_TICKETS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(2000);
    let buyers: usize = std::env::var("LOAD_BUYERS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(10_000);
    for (seated, batching) in [(false, false), (false, true), (true, false), (true, true)] {
        let cluster = cluster_with(3, |builder, _| {
            builder
                .with_env("TICKETING_BATCH_HOLDS", batching.to_string())
                .with_env("DB_MAX_CONNECTIONS", "20")
        })
        .await;
        // Seated, every buyer races for the best seat left, rows of 20 from the front...
        let ga = cluster
            .on(0, async || {
                if seated {
                    let rows = usize::try_from(tickets).unwrap().div_ceil(20);
                    let reserved = common::seated(rows, 20).await.1;
                    assert_eq!(
                        reserved.capacity, tickets,
                        "LOAD_TICKETS is a multiple of 20"
                    );
                    reserved
                } else {
                    concert(tickets).await.1
                }
            })
            .await;
        let ga = Arc::new(ga);
        let started = Instant::now();
        let reports = race(&cluster, 3, |_| {
            let ga = Arc::clone(&ga);
            Box::pin(async move { laravel_ticketing::bench(&ga, buyers / 3, 64).await.unwrap() })
        })
        .await;
        let seconds = started.elapsed().as_secs_f64();
        let held: i64 = reports.iter().map(|report| report.held).sum();
        let failed: usize = reports.iter().map(|report| report.failed).sum();
        let attempts: usize = reports.iter().map(|report| report.attempts).sum();
        println!(
            "load: 3 servers, {}, batching {}: {attempts} holds tried for {tickets} tickets in {seconds:.2}s, {:.0} tried/s, {held} held, {:.0} held/s, {failed} failed",
            if seated { "seated" } else { "standing" },
            if batching { "on" } else { "off" },
            attempts as f64 / seconds,
            held as f64 / seconds
        );
        assert_eq!(
            held,
            tickets.min(attempts as i64),
            "every ticket was held, and no more"
        );
        assert_eq!(failed, 0);
        cluster
            .on(0, async || {
                assert_eq!(consistent(&ga).await.unwrap(), Ok(()))
            })
            .await;
    }
    // Guests holding bundles, signed-in buyers, whose holds count against their limits, then the
    // same buyers through a waiting room...
    let buyers = buyers / 3 * 3;
    for batching in [false, true] {
        rush_of_buyers(tickets, buyers, Sale::Bundle, batching, Buyers::Guests).await;
    }
    for who in [Buyers::SignedIn, Buyers::Queued] {
        for sale in [Sale::Standing, Sale::Seated, Sale::Bundle] {
            for batching in [false, true] {
                rush_of_buyers(tickets, buyers, sale, batching, who).await;
            }
        }
    }
}

/// What a load test's buyers hold one of.
#[derive(Clone, Copy, PartialEq)]
enum Sale {
    Standing,
    /// The best seat left, in rows of 20.
    Seated,
    /// A standing ticket with parking.
    Bundle,
}

/// Who a load test's buyers are.
#[derive(Clone, Copy, PartialEq)]
enum Buyers {
    Guests,
    SignedIn,
    /// Signed in, through a waiting room.
    Queued,
}

type Job<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

/// Every result of `work` for `0..n`, a third on each of the cluster's servers, 64 at a time on
/// each, and how many seconds it took.
async fn spread<T: Send + 'static>(
    cluster: &Cluster,
    n: usize,
    work: impl Fn(usize) -> Job<T> + Send + Sync + 'static,
) -> (Vec<T>, f64) {
    let work = Arc::new(work);
    let started = Instant::now();
    let parts = race(cluster, 3, |server| {
        let work = Arc::clone(&work);
        Box::pin(async move {
            let range = server * n / 3..(server + 1) * n / 3;
            laravel::task::map(range, 64, async |i| Ok::<_, laravel::Error>(work(i).await))
                .await
                .unwrap()
        })
    })
    .await;
    (
        parts.into_iter().flatten().collect(),
        started.elapsed().as_secs_f64(),
    )
}

/// The load test's rush of buyers, each holding one ticket, seat or bundle. Through a waiting
/// room, they join it before the sale opens, are let in 1,000 every 100ms by every server's
/// admissions, then hold with their tokens.
async fn rush_of_buyers(tickets: i64, buyers: usize, sale: Sale, batching: bool, who: Buyers) {
    let cluster = cluster_with(3, |builder, _| {
        builder
            .with_env("TICKETING_BATCH_HOLDS", batching.to_string())
            .with_env("DB_MAX_CONNECTIONS", "20")
    })
    .await;
    let room = who == Buyers::Queued;
    let (concert, ticket_types, bundle, users) = cluster
        .on(0, async || {
            let (concert, ticket_type) = if sale == Sale::Seated {
                let rows = usize::try_from(tickets).unwrap().div_ceil(20);
                let (concert, reserved, _) = common::seated(rows, 20).await;
                (concert, reserved)
            } else {
                concert(tickets).await
            };
            let mut ticket_types = vec![ticket_type];
            let mut bundle = None;
            if sale == Sale::Bundle {
                let parking = concert
                    .ticket_types()
                    .create()
                    .name("Parking")
                    .capacity(tickets)
                    .price(usd(2000))
                    .await
                    .unwrap();
                let with_parking = concert
                    .bundles()
                    .create()
                    .name("Ticket and parking")
                    .price(usd(6000))
                    .await
                    .unwrap();
                for ticket_type in [&ticket_types[0], &parking] {
                    with_parking.add(ticket_type).await.unwrap();
                }
                ticket_types.push(parking);
                bundle = Some(with_parking);
            }
            if room {
                concert
                    .waiting_room()
                    .create()
                    .opens_at(laravel::now().plus(1.hour()).timestamp())
                    .admit(1000)
                    .every(Duration::from_millis(100))
                    .max_per_admission(ticket_types.len() as i64)
                    .await
                    .unwrap();
            }
            let now = laravel::now().timestamp();
            let numbers: Vec<usize> = (0..buyers).collect();
            for chunk in numbers.chunks(1000) {
                let rows: Vec<_> = chunk
                    .iter()
                    .map(|i| {
                        values! {
                            name: format!("Buyer{i}"),
                            email: format!("buyer{i}@load.test"),
                            created_at: now,
                            updated_at: now,
                        }
                    })
                    .collect();
                db::table("users").insert(rows).await.unwrap();
            }
            let users = User::query().order_by(User::id).get().await.unwrap();
            (concert, ticket_types, bundle, users)
        })
        .await;
    let (concert, users) = (Arc::new(concert), Arc::new(users));
    let sold = Arc::new((ticket_types, bundle));
    let rate = |seconds: f64| buyers as f64 / seconds;

    let mut queue = String::new();
    let mut tokens = vec![None; buyers];
    if room {
        let (joined, join_seconds) = spread(&cluster, buyers, {
            let (concert, users) = (Arc::clone(&concert), Arc::clone(&users));
            move |i| {
                let (concert, users) = (Arc::clone(&concert), Arc::clone(&users));
                Box::pin(async move { concert.waiting_room().join(&users[i]).await.is_ok() })
            }
        })
        .await;
        assert!(joined.iter().all(|joined| *joined));
        // Every server lets turns in as they come, as its tick does, until nobody is waiting...
        cluster
            .on(0, async || common::open_sale(&concert).await)
            .await;
        let started = Instant::now();
        race(&cluster, 3, |_| {
            let concert = Arc::clone(&concert);
            Box::pin(async move {
                loop {
                    WaitingRoom::admit().await.unwrap();
                    let waiting = db::table("ticketing_waiting_room_entries")
                        .filter(col("event_id").eq(concert.id) & col("status").eq("waiting"))
                        .exists()
                        .await
                        .unwrap();
                    if !waiting {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        })
        .await;
        let admit_seconds = started.elapsed().as_secs_f64();
        let (admitted, poll_seconds) = spread(&cluster, buyers, {
            let (concert, users) = (Arc::clone(&concert), Arc::clone(&users));
            move |i| {
                let (concert, users) = (Arc::clone(&concert), Arc::clone(&users));
                Box::pin(async move { Some(common::token(&concert, &users[i]).await) })
            }
        })
        .await;
        tokens = admitted;
        queue = format!(
            ", through a waiting room: {buyers} joined in {join_seconds:.2}s ({:.0} joins/s), let in in {admit_seconds:.2}s ({:.0}/s, 10,000/s set), {:.0} admissions read/s",
            rate(join_seconds),
            rate(admit_seconds),
            rate(poll_seconds),
        );
    }
    let tokens = Arc::new(tokens);
    let (outcomes, hold_seconds) = spread(&cluster, buyers, {
        let (sold, users) = (Arc::clone(&sold), Arc::clone(&users));
        move |i| {
            let (sold, users, tokens) =
                (Arc::clone(&sold), Arc::clone(&users), Arc::clone(&tokens));
            Box::pin(async move {
                let mut hold = match &sold.1 {
                    Some(bundle) => bundle.hold(1),
                    None => sold.0[0].hold(1),
                }
                .expires_in(10.minutes());
                if who != Buyers::Guests {
                    hold = hold.for_user(&users[i]);
                }
                if let Some(token) = &tokens[i] {
                    hold = hold.admission(token);
                }
                match hold.await {
                    Ok(_hold) => Ok(()),
                    Err(error) if error.is_sold_out() => Err(true),
                    Err(error) => {
                        eprintln!("a load hold failed: {error}");
                        Err(false)
                    }
                }
            })
        }
    })
    .await;
    let held = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    let failed = outcomes
        .iter()
        .filter(|outcome| **outcome == Err(false))
        .count();
    println!(
        "load: 3 servers, {}, batching {}, {}{queue}: {buyers} holds tried for {tickets} {} in {hold_seconds:.2}s, {:.0} tried/s, {held} held, {:.0} held/s, {failed} failed",
        match sale {
            Sale::Standing => "standing",
            Sale::Seated => "seated",
            Sale::Bundle => "bundles of a standing ticket and parking",
        },
        if batching { "on" } else { "off" },
        if who == Buyers::Guests {
            "guests"
        } else {
            "signed-in buyers"
        },
        if sale == Sale::Bundle {
            "bundles"
        } else {
            "tickets"
        },
        rate(hold_seconds),
        held as f64 / hold_seconds,
    );
    assert_eq!(
        held as i64,
        tickets.min(buyers as i64),
        "every ticket was held, and no more"
    );
    assert_eq!(failed, 0);
    let (ticket_types, _) = &*sold;
    cluster
        .on(0, async || {
            for ticket_type in ticket_types {
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
                assert_eq!(fresh(ticket_type).await.held, held as i64);
            }
            let used: i64 = db::table("ticketing_waiting_room_entries")
                .filter(col("event_id").eq(concert.id))
                .sum("used")
                .await
                .unwrap()
                .unwrap_or(0);
            assert_eq!(
                used,
                if room {
                    (held * ticket_types.len()) as i64
                } else {
                    0
                },
                "each hold counted against its admission"
            );
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkout_retried_on_two_servers_at_once_long_after_a_crash_opens_one_session() {
    let cluster = cluster(1).await;
    let servers = [
        with_stripe(&cluster, "testing"),
        with_stripe(&cluster, "testing"),
    ];
    let api = FakeStripe::default();
    // Server 0 asks Stripe for the session and dies before saving it...
    let (hold, first) = servers[0]
        .scope(async || {
            let _http = api.install();
            let (_concert, ga) = concert(10).await;
            let hold = ga.hold(2).await.unwrap();
            let first = hold.checkout().await.unwrap();
            forget_session(first.order.id).await;
            (hold, first)
        })
        .await;
    // ...and 15 minutes later, the buyer's retries reach both servers at once, which ask Stripe
    // what server 0 asked, so it answers with its session...
    for server in &servers {
        server.travel(15.minutes());
    }
    let retries: Vec<_> = servers
        .iter()
        .map(|server| {
            let (server, api, hold) = (server.clone(), api.clone(), hold.clone());
            tokio::spawn(async move {
                server
                    .scope(async || {
                        let _http = api.install();
                        hold.checkout().await.unwrap().session_id
                    })
                    .await
            })
        })
        .collect();
    for retry in retries {
        assert_eq!(retry.await.unwrap(), first.session_id);
    }
    assert_eq!(api.opened(), 1);
    servers[1]
        .scope(async || {
            let order = Order::find_or_fail(first.order.id).await.unwrap();
            assert_eq!(order.gateway_session_id, Some(first.session_id.clone()));
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_event_id_from_two_gateways_reaching_three_servers_at_once_is_handled_once_for_each() {
    let cluster = cluster(3).await;
    let (ga, sessions) = cluster
        .on(0, async || {
            let (_concert, ga) = concert(10).await;
            let mut sessions = Vec::new();
            for _ in 0..2 {
                let hold = ga.hold(2).await.unwrap();
                sessions.push(hold.checkout().await.unwrap().session_id);
            }
            (ga, sessions)
        })
        .await;
    // The fake and another gateway each send an event named `evt_1`, paying one order each...
    let webhooks: Vec<Webhook> = ["fake", "paddle"]
        .into_iter()
        .zip(&sessions)
        .map(|(gateway, session)| Webhook {
            id: "evt_1".into(),
            gateway: gateway.into(),
            ..cluster.gateway.paid(session)
        })
        .collect();
    let results = race(&cluster, 6, |i| {
        let webhook = webhooks[i % 2].clone();
        Box::pin(async move {
            (
                webhook.gateway.clone(),
                Webhooks::receive(webhook).await.unwrap(),
            )
        })
    })
    .await;
    for gateway in ["fake", "paddle"] {
        let of = |received: Received| {
            results
                .iter()
                .filter(|(of, result)| of == gateway && *result == received)
                .count()
        };
        assert_eq!(
            (of(Received::Handled), of(Received::Duplicate)),
            (1, 2),
            "{gateway}"
        );
    }
    cluster
        .on(2, async || {
            assert_eq!(fresh(&ga).await.sold, 4);
            assert_eq!(outbox("OrderPaid").await, 2);
            assert_eq!(outbox("TicketIssued").await, 4);
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn holds_on_three_servers_with_a_ticket_type_loaded_before_it_joined_a_full_pool_take_none() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    let (ga, vip, venue) = cluster
        .on(0, async || {
            let (concert, ga) = concert(100).await;
            let venue = concert
                .pools()
                .create()
                .name("Venue")
                .capacity(10)
                .await
                .unwrap();
            let vip = concert
                .ticket_types()
                .create()
                .name("VIP")
                .capacity(10)
                .price(usd(14900))
                .pool(&venue)
                .await
                .unwrap();
            let _full = vip.hold(10).await.unwrap();
            (ga, vip, venue)
        })
        .await;
    // Every server has the ticket type loaded when it's moved into the full pool...
    cluster
        .on(1, async || {
            db::table("ticketing_ticket_types")
                .filter(col("id").eq(ga.id))
                .update(values! { pool_id: venue.id })
                .await
                .unwrap();
        })
        .await;
    let ga = Arc::new(ga);
    let results = race(&cluster, 60, |_| {
        let ga = Arc::clone(&ga);
        Box::pin(async move {
            ga.hold(1)
                .await
                .map(drop)
                .map_err(|error| error.to_string())
        })
    })
    .await;
    for result in &results {
        let error = result.as_ref().expect_err("a stale ticket type took stock");
        assert!(error.contains("load it again"), "{error}");
    }
    cluster
        .on(2, async || {
            let ga = fresh(&ga).await;
            assert_eq!((ga.held, ga.pool_id), (0, Some(venue.id)));
            let pool = Pool::find_or_fail(venue.id).await.unwrap();
            assert_eq!(pool.held, fresh(&vip).await.held + ga.held);
            assert_eq!(consistent(&ga).await.unwrap(), Ok(()));
        })
        .await;
}

/// A concert of `capacity` at $49 with 10% of sales tax added at checkout, a $2 booking fee a
/// ticket, and a $3 service fee an order, taxed and not refundable.
async fn taxed_concert(capacity: i64) -> (Event, TicketType, TaxRate) {
    let (concert, ga) = concert(capacity).await;
    let rate = (concert.tax_rates().create())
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
    (concert, ga, rate)
}

/// Whether the order's totals are what its lines add up to.
async fn adds_up(order: &Order) -> bool {
    let lines = order.lines().get().await.unwrap();
    let sum = |kept: &dyn Fn(&laravel_ticketing::OrderLine) -> bool| -> i64 {
        lines
            .iter()
            .filter(|line| kept(line))
            .map(|line| line.amount.amount)
            .sum()
    };
    use laravel_ticketing::LineKind::{Discount, Fee, Tax};
    sum(&|line| line.counts()) == order.total.amount
        && sum(&|line| line.kind == Tax) == order.tax.amount
        && sum(&|line| line.kind == Fee && line.counts()) == order.fees.amount
        && -sum(&|line| line.kind == Discount) == order.discount.amount
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_hold_checked_out_on_three_servers_at_once_is_one_order_priced_once() {
    let cluster = cluster(3).await;
    for _ in 0..5 {
        let hold = cluster
            .on(0, async || {
                let (concert, ga, _rate) = taxed_concert(10).await;
                (concert.promo_codes().create())
                    .code("EARLY")
                    .percent_off(10)
                    .max_uses(1)
                    .await
                    .unwrap();
                Arc::new(ga.hold(3).await.unwrap())
            })
            .await;
        let orders = race(&cluster, 6, |_| {
            let hold = Arc::clone(&hold);
            Box::pin(async move {
                let checkout = hold.checkout().with_promo("EARLY").await;
                checkout.map(|checkout| checkout.order.id).unwrap()
            })
        })
        .await;
        assert!(orders.iter().all(|order| *order == orders[0]), "{orders:?}");
        cluster
            .on(1, async || {
                let order = Order::find_or_fail(orders[0]).await.unwrap();
                // Tickets, their discount and tax, two fees, and the service fee's tax, once...
                let numbers = order.lines().pluck(laravel_ticketing::OrderLine::number);
                assert_eq!(numbers.await.unwrap(), [1, 2, 3, 4, 5, 6]);
                assert_eq!(
                    (
                        order.subtotal,
                        order.discount,
                        order.tax,
                        order.fees,
                        order.total
                    ),
                    (
                        usd(14_700),
                        usd(1470),
                        usd(1323 + 30),
                        usd(900),
                        usd(15_483)
                    )
                );
                assert!(adds_up(&order).await);
                let promo = PromoCode::first_where(PromoCode::event_id.eq(order.event_id));
                assert_eq!(promo.await.unwrap().unwrap().uses, 1);
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_taxed_orders_tickets_refunded_on_three_servers_give_back_all_but_the_fees_kept() {
    let cluster = cluster(3).await;
    for _ in 0..5 {
        let (order, tickets) = cluster
            .on(0, async || {
                let (_concert, ga, _rate) = taxed_concert(10).await;
                let hold = ga.hold(6).await.unwrap();
                let order = common::buy(&cluster, &hold).await.order;
                let tickets = order.tickets().order_by(Ticket::number).get().await;
                (order, Arc::new(tickets.unwrap()))
            })
            .await;
        // Each ticket refunded once, though asked for by servers racing for half of them twice...
        let refunds = race(&cluster, 9, |i| {
            let tickets = Arc::clone(&tickets);
            Box::pin(async move { tickets[i % 6].refund().await })
        })
        .await;
        let refused: Vec<_> = refunds
            .iter()
            .filter_map(|refund| refund.as_ref().err())
            .collect();
        // A ticket refunded already, or an order refunded already once its last went...
        let void = |error: &&laravel::Error| error.is_ticket_void() || error.is_order_not_paid();
        assert!(
            refused.len() == 3 && refused.iter().all(void),
            "{refused:?}"
        );
        let refunds: Vec<Refund> = refunds.into_iter().filter_map(Result::ok).collect();
        let sum = |part: fn(&Refund) -> Money| Money::sum(refunds.iter().map(part)).unwrap();
        // ...gives back the total, but the service fee and its tax, to the cent.
        assert_eq!(order.total, usd(29_400 + 2970 + 1200 + 300));
        assert_eq!(sum(|refund| refund.amount), usd(29_400 + 2940 + 1200));
        assert_eq!(sum(|refund| refund.tax), usd(2940));
        assert_eq!(sum(|refund| refund.fees), usd(1200));
        cluster
            .on(2, async || {
                let order = Order::find_or_fail(order.id).await.unwrap();
                assert_eq!(
                    (order.status, order.refunded),
                    (OrderStatus::Refunded, usd(33_540))
                );
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orders_checked_out_on_servers_while_staff_change_the_rate_each_have_one_rate() {
    let cluster = cluster(3).await;
    let (rate, holds) = cluster
        .on(0, async || {
            let (_concert, ga, rate) = taxed_concert(40).await;
            let mut holds = Vec::new();
            for _ in 0..40 {
                holds.push(ga.hold(1).await.unwrap());
            }
            (rate, Arc::new(holds))
        })
        .await;
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let staff = {
        let (app, done) = (cluster.apps[0].clone(), Arc::clone(&done));
        tokio::spawn(async move {
            app.scope(async || {
                let mut rate = rate;
                for percent in ["20", "10"].iter().cycle() {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    rate.update().percent(*percent).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await;
        })
    };
    let orders = race(&cluster, 40, |i| {
        let holds = Arc::clone(&holds);
        Box::pin(async move { holds[i].checkout().await.unwrap().order })
    })
    .await;
    done.store(true, Ordering::Relaxed);
    staff.await.unwrap();
    cluster
        .on(1, async || {
            for order in &orders {
                let taxes: Vec<String> = (order.lines().get().await.unwrap().into_iter())
                    .filter(|line| line.kind == laravel_ticketing::LineKind::Tax)
                    .map(|line| line.percent.to_string())
                    .collect();
                assert!(taxes.len() == 2 && taxes[0] == taxes[1], "{taxes:?}");
                let total = if taxes[0] == "20" {
                    4900 + 980 + 200 + 300 + 60
                } else {
                    4900 + 490 + 200 + 300 + 30
                };
                assert_eq!(order.total, usd(total), "{taxes:?}");
                assert!(adds_up(order).await);
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_order_checked_out_while_staff_move_its_rate_to_the_event_has_one_rate_or_the_other() {
    let cluster = cluster(2).await;
    let (concert, own, hold) = cluster
        .on(0, async || {
            let (concert, ga) = concert(10).await;
            let own = (ga.tax_rates().create())
                .name("Reduced")
                .percent("5")
                .inclusive(false)
                .await
                .unwrap();
            (concert, own, ga.hold(1).await.unwrap())
        })
        .await;
    // Server 0's checkout waits after its first read of rates until staff on server 1 have moved
    // the rate, or 2 s have passed, as SQLite's one writer then waits for the checkout...
    let (read, was_read) = std::sync::mpsc::channel::<()>();
    let (moved, was_moved) = std::sync::mpsc::channel::<()>();
    let (read, was_moved) = (Mutex::new(read), Mutex::new(was_moved));
    let armed = AtomicBool::new(true);
    cluster
        .on(0, async || {
            db::listen(move |query| {
                if query.sql.contains("ticketing_tax_rates") && armed.swap(false, Ordering::SeqCst)
                {
                    let _ = read.lock().unwrap().send(());
                    let waited = was_moved.lock().unwrap();
                    let _ = waited.recv_timeout(Duration::from_secs(2));
                }
            });
        })
        .await;
    let checkout = {
        let app = cluster.apps[0].clone();
        tokio::spawn(async move {
            app.scope(async || hold.checkout().await.unwrap().order)
                .await
        })
    };
    tokio::task::spawn_blocking(move || was_read.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .unwrap();
    cluster
        .on(1, async || {
            db::transaction(async |_| {
                own.delete().await?;
                (concert.tax_rates().create())
                    .name("VAT")
                    .percent("20")
                    .inclusive(false)
                    .await
                    .map(drop)
            })
            .await
            .unwrap();
        })
        .await;
    let _ = moved.send(());
    let order = checkout.await.unwrap();
    cluster
        .on(1, async || {
            let taxes: Vec<(String, i64)> = (order.lines().get().await.unwrap().into_iter())
                .filter(|line| line.kind == laravel_ticketing::LineKind::Tax)
                .map(|line| (line.description, line.amount.amount))
                .collect();
            let (before, after) = ([("Reduced".to_owned(), 245)], [("VAT".to_owned(), 980)]);
            assert!(taxes == before || taxes == after, "{taxes:?}");
            assert!(adds_up(&order).await);
        })
        .await;
}

/// What `delete` on server 0 and an order for `hold` on server 1, its checkout or else a cash
/// payment, return, with the delete stopped for a moment before its `delete from {table}`, once it
/// has checked for orders, and the order made meanwhile.
async fn order_while_deleting(
    cluster: &Cluster,
    table: &'static str,
    hold: Hold,
    checkout: bool,
    delete: impl Future<Output = laravel::Result<()>> + Send + 'static,
) -> (laravel::Result<()>, laravel::Result<i64>) {
    let checked = Arc::new(tokio::sync::Notify::new());
    let stopping = Arc::new(AtomicBool::new(true));
    cluster
        .on(0, async || {
            let (checked, stopping) = (Arc::clone(&checked), Arc::clone(&stopping));
            db::manager().before_executing(move |query| {
                let sql = query.sql.to_lowercase().replace(['`', '"'], "");
                if sql.starts_with(&format!("delete from {table} "))
                    && stopping.swap(false, Ordering::SeqCst)
                {
                    checked.notify_one();
                    std::thread::sleep(Duration::from_millis(500));
                }
                Ok(())
            });
        })
        .await;
    let app = cluster.apps[0].clone();
    let deleting = tokio::spawn(async move { app.scope(async || delete.await).await });
    checked.notified().await;
    let ordered = cluster
        .on(1, async || {
            if checkout {
                hold.checkout().await.map(|session| session.order.id)
            } else {
                hold.pay(Payment::offline("cash"))
                    .await
                    .map(|paid| paid.order().id)
            }
        })
        .await;
    let deleted = deleting.await.expect("the delete panicked");
    (deleted, ordered)
}

/// Whether `deleted` is the delete refused for the event's orders.
fn refused(deleted: &laravel::Result<()>) -> bool {
    deleted
        .as_ref()
        .is_err_and(|error| matches!(Error::from_laravel(error), Some(Error::NotDeletable { .. })))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_order_made_as_its_event_or_a_bundles_ticket_type_is_deleted_stops_the_delete_or_misses_it()
 {
    for checkout in [false, true] {
        // The event deleted and its hold with it, or the event kept for the order...
        let cluster = common::cluster(2).await;
        let (concert, ga) = cluster.on(0, async || concert(10).await).await;
        let hold = cluster.on(1, async || ga.hold(2).await.unwrap()).await;
        let id = concert.id;
        let (deleted, ordered) =
            order_while_deleting(&cluster, "ticketing_events", hold, checkout, async move {
                concert.delete().await
            })
            .await;
        assert!(
            (deleted.is_ok() && ordered.is_err()) || (refused(&deleted) && ordered.is_ok()),
            "{deleted:?}, {ordered:?}"
        );
        cluster
            .on(0, async || {
                let orders = Order::query().filter(Order::event_id.eq(id)).count();
                let kept = Event::find(id).await.unwrap().is_some();
                assert_eq!(
                    (kept, orders.await.unwrap()),
                    (ordered.is_ok(), u64::from(ordered.is_ok()))
                );
            })
            .await;

        // ...and a bundle's part deleted, and its hold released with it, which a checkout then
        // refuses and a box office's payment holds again without it, or kept for the order: a
        // bundle's order is its first part's, which the part deleted isn't, but its order lines
        // name each part's.
        let cluster = common::cluster(2).await;
        let (weekend, sunday) = cluster
            .on(0, async || {
                let (_festival, weekend, [_saturday, sunday, _parking]) =
                    common::weekend(10, 10).await;
                (weekend, sunday)
            })
            .await;
        let hold = cluster.on(1, async || weekend.hold(1).await.unwrap()).await;
        let id = sunday.id;
        let (deleted, ordered) = order_while_deleting(
            &cluster,
            "ticketing_ticket_types",
            hold,
            checkout,
            async move { sunday.delete().await },
        )
        .await;
        assert!(
            (deleted.is_ok() && (ordered.is_err() || !checkout))
                || (refused(&deleted) && ordered.is_ok()),
            "{deleted:?}, {ordered:?}"
        );
        cluster
            .on(0, async || {
                let kept = TicketType::find(id).await.unwrap().is_some();
                let lines = db::table("ticketing_order_lines").filter(col("ticket_type_id").eq(id));
                assert!(
                    kept || lines.count().await.unwrap() == 0,
                    "{deleted:?}, {ordered:?}"
                );
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pooled_ticket_type_deleted_while_held_on_three_servers_gives_back_every_hold() {
    let cluster = cluster_with(3, |builder, i| {
        builder.with_env("TICKETING_BATCH_HOLDS", (i != 1).to_string())
    })
    .await;
    // Two days in one pool, and the weekend of both and parking...
    let (saturday, sunday, parking, weekend, grounds, buyers) = cluster
        .on(0, async || {
            let (concert, weekend, [saturday, sunday, parking]) = common::weekend(40, 40).await;
            let grounds = concert
                .pools()
                .create()
                .name("Grounds")
                .capacity(60)
                .await
                .unwrap();
            db::table("ticketing_ticket_types")
                .filter(col("id").is_in([saturday.id, sunday.id]))
                .update(values! { pool_id: grounds.id })
                .await
                .unwrap();
            let mut buyers = Vec::new();
            for i in 0..10 {
                buyers.push(user(&format!("Buyer{i}")).await);
            }
            let days = (fresh(&saturday).await, fresh(&sunday).await);
            (days.0, days.1, parking, weekend, grounds, buyers)
        })
        .await;
    let shared = Arc::new((saturday.clone(), sunday.clone(), weekend, buyers));

    // ...held on every server while Saturday is deleted on two of them at once, which release
    // each hold once between them.
    let results = race(&cluster, 90, |i| {
        let shared = Arc::clone(&shared);
        Box::pin(async move {
            let (saturday, sunday, weekend, buyers) = &*shared;
            if i == 30 || i == 31 {
                return saturday.clone().delete().await;
            }
            let hold = match i % 3 {
                0 => saturday.hold(1),
                1 => sunday.hold(1),
                _ => weekend.hold(1),
            };
            hold.for_user(&buyers[i % buyers.len()]).await.map(drop)
        })
    })
    .await;

    results[30].as_ref().unwrap();
    results[31].as_ref().unwrap();
    let mut refusals = results.iter().filter_map(|result| result.as_ref().err());
    assert!(refusals.all(laravel::Error::is_sold_out));
    cluster
        .on(2, async || {
            let (sunday, parking) = (fresh(&sunday).await, fresh(&parking).await);
            let pool = Pool::find_or_fail(grounds.id).await.unwrap();
            assert_eq!(pool.held, sunday.held);
            for ticket_type in [&sunday, &parking] {
                assert_eq!(consistent(ticket_type).await.unwrap(), Ok(()));
            }
            let held = db::table("ticketing_holds").filter(col("status").eq("active"));
            let parted = held.clone().filter(db::raw!(
                "bundle_hold_id NOT IN (SELECT id FROM ticketing_holds WHERE status = 'active')"
            ));
            assert_eq!(parted.count().await.unwrap(), 0);
            let saturdays = held.clone().filter(col("ticket_type_id").eq(saturday.id));
            assert_eq!(saturdays.count().await.unwrap(), 0);
            let counts: Vec<(i64, i64)> = db::table("ticketing_event_purchases")
                .select(["user_id", "quantity"])
                .get()
                .await
                .unwrap();
            for (user, counted) in counts {
                let holds = held.clone().filter(col("user_id").eq(user));
                let has: i64 = holds.sum("quantity").await.unwrap().unwrap_or(0);
                assert_eq!(counted, has, "the event's count of user {user}");
            }
        })
        .await;
}
