//! A cluster of application instances in one process, sharing one database the way separate
//! servers do: each `Application` has its own connection pool, container, clock and batcher, and
//! the database is the only thing they share. Every test gets a database of its own, migrated and
//! committed for real, so concurrent transactions meet as they do in production.
//!
//! The database is SQLite in a file, or the server `TEST_DATABASE_URL` names, as CI's PostgreSQL
//! and MySQL jobs do: each test creates its own database there.

#![allow(dead_code, reason = "each test file uses some of these")]

use std::sync::atomic::{AtomicU64, Ordering};

use laravel::db::{self, col, values};
use laravel::foundation::ApplicationBuilder;
use laravel::model::{create, model};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_ticketing::prelude::*;
use laravel_ticketing::{CheckoutSession, FakeGateway, HasTickets, TicketingServiceProvider};

laravel::db::migrations!(fn migrations = "tests/migrations");

/// The key every instance signs QR codes and sessions with, as servers of one application share
/// theirs.
pub const APP_KEY: &str = "base64:YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXoxMjM0NTY=";
pub const WEBHOOK_SECRET: &str = "whsec_test_secret";

#[model]
pub struct User {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl HasTickets for User {}

/// Several instances of one application on one database.
pub struct Cluster {
    pub apps: Vec<Application>,
    pub gateway: FakeGateway,
    pub url: String,
    database: Database,
}

/// Where a test's database lives, to delete it afterwards.
enum Database {
    File(String),
    /// The server's URL and the database's name.
    Server(String, String),
}

impl Cluster {
    /// The first instance, for work that any instance could do.
    pub fn app(&self) -> &Application {
        &self.apps[0]
    }

    /// Start another instance on the same database, as a server added mid-rush.
    pub fn add(&mut self) -> &Application {
        self.apps
            .push(configure(&self.url, self.gateway.clone()).create());
        self.apps.last().unwrap()
    }

    /// Run `work` on instance `i`, as a request to that server would.
    pub async fn on<T>(&self, i: usize, work: impl AsyncFnOnce() -> T) -> T {
        self.apps[i % self.apps.len()].scope(work).await
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        match &self.database {
            Database::File(file) => {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = std::fs::remove_file(format!("{file}{suffix}"));
                }
            }
            // A runtime of its own, as `Drop` can't await, connected to the server's own
            // database, as a database can't be dropped from inside it...
            Database::Server(server, name) => {
                let (server, name) = (server.clone(), name.clone());
                let dropped = std::thread::spawn(move || {
                    let (maintenance, sql) = if server.starts_with("postgres") {
                        (
                            "postgres",
                            format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"),
                        )
                    } else {
                        ("mysql", format!("DROP DATABASE IF EXISTS `{name}`"))
                    };
                    let app = Application::configure()
                        .for_testing(env!("CARGO_MANIFEST_DIR"))
                        .with_env("DATABASE_URL", format!("{server}/{maintenance}"))
                        .create();
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("a runtime to drop the database");
                    runtime.block_on(app.scope(async || {
                        db::default_connection()?
                            .query(db::AssertSqlSafe(sql))
                            .statement()
                            .await
                    }))
                });
                if let Ok(Err(error)) = dropped.join() {
                    eprintln!("couldn't drop the test database: {error}");
                }
            }
        }
    }
}

static DATABASES: AtomicU64 = AtomicU64::new(0);

/// A new database's URL: a file for SQLite, or a database on `TEST_DATABASE_URL`'s server.
fn new_database() -> (String, Database) {
    let name = format!(
        "ticketing_{}_{}",
        std::process::id(),
        DATABASES.fetch_add(1, Ordering::Relaxed)
    );
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => {
            let (server, _) = url
                .rsplit_once('/')
                .expect("TEST_DATABASE_URL names a database");
            (
                format!("{server}/{name}"),
                Database::Server(server.to_owned(), name),
            )
        }
        Err(_) => {
            let file = std::env::temp_dir().join(format!("{name}.sqlite"));
            let file = file.to_string_lossy().into_owned();
            (
                format!("sqlite://{file}?mode=rwc&journal_mode=wal&busy_timeout=20000"),
                Database::File(file),
            )
        }
    }
}

/// One instance's configuration, pointed at `url`.
pub fn configure(url: &str, gateway: FakeGateway) -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("DATABASE_URL", url),
            ("DB_MAX_CONNECTIONS", "4"),
            ("APP_KEY", APP_KEY),
            ("APP_URL", "http://tickets.test"),
            ("STRIPE_WEBHOOK_SECRET", WEBHOOK_SECRET),
        ])
        .with_providers(move |providers| {
            providers.add(TicketingServiceProvider::new().gateway(gateway));
        })
        .with_migrations(migrations())
}

/// An instance on the cluster's database with Stripe for its gateway, as `STRIPE_SECRET` makes
/// it, in `env`.
pub fn with_stripe(cluster: &Cluster, env: &str) -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("DATABASE_URL", cluster.url.as_str()),
            ("DB_MAX_CONNECTIONS", "4"),
            ("APP_KEY", APP_KEY),
            ("APP_URL", "http://tickets.test"),
            ("APP_ENV", env),
            ("STRIPE_SECRET", "sk_test_123"),
            ("STRIPE_WEBHOOK_SECRET", WEBHOOK_SECRET),
        ])
        .with_providers(|providers| {
            providers.add(TicketingServiceProvider::new());
        })
        .with_migrations(migrations())
        .create()
}

/// `n` instances on a new, migrated database.
pub async fn cluster(n: usize) -> Cluster {
    cluster_with(n, |builder, _| builder).await
}

/// `n` instances on a new, migrated database, each configured further by `configure`, which gets
/// the instance's number.
pub async fn cluster_with(
    n: usize,
    configure_each: impl Fn(ApplicationBuilder, usize) -> ApplicationBuilder,
) -> Cluster {
    let (url, database) = new_database();
    let gateway = FakeGateway::new();
    let apps: Vec<Application> = (0..n)
        .map(|i| configure_each(configure(&url, gateway.clone()), i).create())
        .collect();
    apps[0]
        .command("migrate:fresh --force")
        .await
        .assert_successful();
    Cluster {
        apps,
        gateway,
        url,
        database,
    }
}

static USERS: AtomicU64 = AtomicU64::new(0);

pub async fn user(name: &str) -> User {
    let n = USERS.fetch_add(1, Ordering::Relaxed);
    create!(User {
        name,
        email: format!("{}{n}@example.com", name.to_lowercase()),
    })
    .await
    .unwrap()
}

/// An event with one general admission type of `capacity` at $49.
pub async fn concert(capacity: i64) -> (Event, TicketType) {
    let concert = Event::create().name("Rust Fest").await.unwrap();
    let ga = concert
        .ticket_types()
        .create()
        .name("General admission")
        .capacity(capacity)
        .price(Money::usd(4900))
        .await
        .unwrap();
    (concert, ga)
}

/// A row's name: `A` to `Z`, then `R27` on.
pub fn row_name(row: usize) -> String {
    match u8::try_from(row).ok().filter(|row| *row < 26) {
        Some(row) => char::from(b'A' + row).to_string(),
        None => format!("R{}", row + 1),
    }
}

/// An event at a hall with one section of `rows` rows of `seats` seats each, every seat on sale
/// as one ticket type at $49.
pub async fn seated(rows: usize, seats: usize) -> (Event, TicketType, Section) {
    let hall = Venue::create().name("Town Hall").await.unwrap();
    let stalls = hall.sections().create().name("Stalls").await.unwrap();
    for row in 0..rows {
        stalls.add_row(row_name(row), 1..=seats).await.unwrap();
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
        .price(Money::usd(4900))
        .await
        .unwrap();
    reserved.add_seats(&stalls).await.unwrap();
    (concert, fresh(&reserved).await, stalls)
}

/// The seat of `section` in `row` numbered `number`.
pub async fn seat(section: &Section, row: &str, number: &str) -> Seat {
    section
        .seats()
        .filter(Seat::row.eq(row) & Seat::number.eq(number))
        .first()
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no seat {row}{number}"))
}

/// Each seat's labels a hold has, in order.
pub async fn labels(hold: &Hold) -> Vec<String> {
    hold.seats()
        .get()
        .await
        .unwrap()
        .into_iter()
        .map(|seat| seat.label)
        .collect()
}

/// The ticketing error inside a `laravel::Error`.
pub fn error(error: &laravel::Error) -> Error {
    Error::from_laravel(error).unwrap_or_else(|| panic!("not a ticketing error: {error}"))
}

/// The ticketing error a result failed with.
pub fn refused<T: std::fmt::Debug>(result: laravel::Result<T>) -> Error {
    error(&result.expect_err("it should be refused"))
}

/// Make the hold's time up now, as if it had been held long enough.
pub async fn run_out(hold: i64) {
    let past: Timestamp = "2000-01-01T00:00:00Z".parse().unwrap();
    db::table("ticketing_holds")
        .filter(col("id").eq(hold))
        .update(values! { expires_at: past })
        .await
        .unwrap();
}

/// Check the hold out and pay for it through the fake gateway's webhook.
pub async fn buy(cluster: &Cluster, hold: &Hold) -> CheckoutSession {
    let checkout = hold.checkout().await.unwrap();
    cluster.gateway.pay(&checkout.session_id).await.unwrap();
    checkout
}

/// The ticket type as the database has it now.
pub async fn fresh(ticket_type: &TicketType) -> TicketType {
    ticket_type.fresh().await.unwrap().unwrap()
}

/// The outbox's rows of `name`, published or not.
pub async fn outbox(name: &str) -> u64 {
    db::table("ticketing_outbox")
        .filter(col("name").eq(name))
        .count()
        .await
        .unwrap()
}

/// A time long gone, for turns and admissions whose time has come.
fn long_ago() -> Timestamp {
    "2000-01-01T00:00:00Z".parse().unwrap()
}

/// Open the sale behind the event's waiting room now, as if its time had come.
pub async fn open_sale(event: &Event) {
    db::table("ticketing_waiting_rooms")
        .filter(col("event_id").eq(event.id))
        .update(values! { opens_at: long_ago(), next_batch_at: long_ago() })
        .await
        .unwrap();
}

/// Make the event's waiting room's next turn come now.
pub async fn next_turn(event: &Event) {
    db::table("ticketing_waiting_rooms")
        .filter(col("event_id").eq(event.id))
        .update(values! { next_batch_at: long_ago() })
        .await
        .unwrap();
}

/// Make the user's admission to the event run out now.
pub async fn run_out_admission(event: &Event, user: &User) {
    db::table("ticketing_waiting_room_entries")
        .filter(col("event_id").eq(event.id) & col("user_id").eq(user.id))
        .update(values! { expires_at: long_ago() })
        .await
        .unwrap();
}

/// The user's admission token to the event, once they're let in.
pub async fn token(event: &Event, user: &User) -> String {
    match event.waiting_room().admission(user).await.unwrap() {
        Some(laravel_ticketing::Admission::Admitted { token, .. }) => token,
        other => panic!("{} isn't let in: {other:?}", user.name),
    }
}

/// The user's place in line for the event, once the sale is open.
pub async fn position(event: &Event, user: &User) -> u64 {
    match event.waiting_room().admission(user).await.unwrap() {
        Some(laravel_ticketing::Admission::Waiting { position, .. }) => position,
        other => panic!("{} isn't waiting: {other:?}", user.name),
    }
}

/// An event with Saturday and Sunday tickets at $79, `days` of each, parking at $20 for
/// `parking` cars, and a weekend bundle of one of each at $129.
pub async fn weekend(days: i64, parking: i64) -> (Event, Bundle, [TicketType; 3]) {
    let concert = Event::create().name("Rust Fest").await.unwrap();
    let mut ticket_types = Vec::new();
    for (name, capacity, price) in [
        ("Saturday", days, 7900),
        ("Sunday", days, 7900),
        ("Parking", parking, 2000),
    ] {
        let ticket_type = concert
            .ticket_types()
            .create()
            .name(name)
            .capacity(capacity)
            .price(Money::usd(price))
            .await
            .unwrap();
        ticket_types.push(ticket_type);
    }
    let weekend = concert
        .bundles()
        .create()
        .name("Weekend")
        .price(Money::usd(12900))
        .await
        .unwrap();
    for ticket_type in &ticket_types {
        weekend.add(ticket_type).await.unwrap();
    }
    (concert, weekend, ticket_types.try_into().unwrap())
}
