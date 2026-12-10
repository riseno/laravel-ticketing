//! The demo, end to end through its pages: sign in, hold, check out with a promo code through the
//! fake gateway, see the tickets' QR codes, and check one in twice.

#[path = "../examples/ticketing-demo/app.rs"]
mod app;

use laravel::db::{self, col};
use laravel::testing::prelude::*;
use laravel_ticketing::prelude::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_demo_sells_a_ticket_and_admits_it_once() {
    let file = std::env::temp_dir().join(format!("ticketing-demo-{}.sqlite", std::process::id()));
    let app = app::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env(
            "DATABASE_URL",
            format!("sqlite://{}?mode=rwc", file.display()),
        )
        .create();
    app.command("migrate:fresh --force")
        .await
        .assert_successful();

    app.get("/").await.assert_ok().assert_see("Sign in");
    app.post("/login")
        .form([("name", "Taylor")])
        .await
        .assert_redirect_to("/");
    let (user, ga) = app
        .scope(async || {
            let user = app::User::first_where(app::User::name.eq("Taylor"))
                .await
                .unwrap()
                .unwrap();
            let ga = TicketType::first_where(TicketType::name.eq("General admission"))
                .await
                .unwrap()
                .unwrap();
            (user, ga)
        })
        .await;
    app.get("/")
        .acting_as(&user)
        .await
        .assert_ok()
        .assert_see("General admission")
        .assert_see("100 left at 39.00 USD");

    let held = app
        .post("/holds")
        .acting_as(&user)
        .form([
            ("ticket_type_id", ga.id.to_string()),
            ("quantity", "2".into()),
        ])
        .await;
    held.assert_redirect_contains("/holds/");
    let hold = held.header("location").unwrap().to_owned();
    app.get(&hold)
        .acting_as(&user)
        .await
        .assert_ok()
        .assert_see("78.00 USD");

    let checkout = app
        .post(format!("{hold}/checkout"))
        .acting_as(&user)
        .form([("promo", "early")])
        .await;
    checkout.assert_redirect_contains("/ticketing/fake-checkout/cs_fake_");
    let pay = checkout
        .header("location")
        .unwrap()
        .replace("http://localhost", "");
    app.get(&pay)
        .acting_as(&user)
        .await
        .assert_ok()
        .assert_see("62.40 USD");
    app.post(&pay)
        .acting_as(&user)
        .await
        .assert_redirect_to("/tickets");

    app.get("/tickets")
        .acting_as(&user)
        .await
        .assert_ok()
        .assert_see("data:image/svg+xml");
    let payload = app
        .scope(async || {
            let tickets = user.tickets().await.unwrap();
            assert_eq!(tickets.len(), 2);
            let sold: i64 = db::table("ticketing_ticket_types")
                .filter(col("id").eq(ga.id))
                .value("sold")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sold, 2);
            tickets[0].qr_code().unwrap()
        })
        .await;

    let scan = [("payload", payload.as_str()), ("gate", "A")];
    let status = |response: &laravel::testing::TestResponse| {
        response
            .session("status")
            .map(ToString::to_string)
            .unwrap_or_default()
    };
    let first = app.post("/check-in").form(scan).await;
    assert!(
        status(&first).contains("admitted at gate A"),
        "{}",
        status(&first)
    );
    let second = app.post("/check-in").form(scan).await;
    assert!(
        status(&second).contains("was checked in at"),
        "{}",
        status(&second)
    );

    drop(app);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", file.display()));
    }
}
