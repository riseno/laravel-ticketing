//! Helpers for an application's own tests.

use laravel::db::{self, AssertSqlSafe, Driver};
use laravel::time::ExactDuration;

use crate::Error;

/// Each table's times that the package compares with the database's clock.
const TIMERS: &[(&str, &[&str])] = &[
    ("ticketing_holds", &["expires_at"]),
    ("ticketing_refunds", &["locked_until"]),
    ("ticketing_webhook_events", &["locked_until", "created_at"]),
    ("ticketing_outbox", &["locked_until"]),
    ("ticketing_waiting_rooms", &["opens_at", "next_batch_at"]),
    ("ticketing_waiting_room_entries", &["expires_at"]),
    ("ticketing_price_tiers", &["starts_at", "ends_at"]),
    ("ticketing_promo_codes", &["expires_at"]),
];

/// Let `span` pass for the package's own timers: holds run out, refunds and webhooks are due to
/// be sent again, a waiting room's next batch and an admission's end come, as they would that much
/// later. The package times them by the database's clock, which a test's transaction freezes, as
/// `refresh_database` runs each test in one; `app.travel(..)` moves only the application's clock.
/// So this moves each of those times back by `span` instead, in the test's own transaction. Call
/// [`Tickets::sweep`](crate::Tickets::sweep) or [`WaitingRoom::admit`](crate::WaitingRoom::admit)
/// after it, as the scheduler and the tick would. The frozen clock is when the transaction began,
/// a little before `laravel::now()` in the test, so travel a little past a time set from that.
///
/// ```no_run
/// use laravel::prelude::*;
/// use laravel_ticketing::{Tickets, testing};
///
/// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
/// let hold = ga.hold(2).expires_in(10.minutes()).await?;
/// testing::travel(11.minutes()).await?;
/// assert_eq!(Tickets::sweep().await?.expired_holds, 1);
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Fails with [`Error::NotConfigured`] in production, where it would move every buyer's hold,
/// and when the database can't be written.
pub async fn travel(span: impl Into<ExactDuration>) -> laravel::Result<()> {
    if laravel::config().app.env.is_production() {
        return Err(Error::NotConfigured(
            "`testing::travel` moves every hold's and refund's time, so it's for tests, not production",
        )
        .into());
    }
    let micros = i64::try_from(span.into().as_micros()).unwrap_or(i64::MAX);
    let connection = db::default_connection()?;
    let driver = connection.driver();
    for (table, columns) in TIMERS {
        let set: Vec<String> = columns
            .iter()
            .map(|column| format!("{column} = {}", earlier(driver, column, micros)))
            .collect();
        let sql = format!("UPDATE {table} SET {}", set.join(", "));
        connection.query(AssertSqlSafe(sql)).statement().await?;
    }
    Ok(())
}

/// `column` less `micros`, in the driver's SQL, in the format the clock writes.
fn earlier(driver: Driver, column: &str, micros: i64) -> String {
    match driver {
        Driver::Postgres => format!("{column} - make_interval(secs => {micros} / 1000000.0)"),
        Driver::MySql | Driver::MariaDb => format!("{column} - INTERVAL {micros} MICROSECOND"),
        Driver::Sqlite => format!(
            "strftime('%Y-%m-%dT%H:%M:%f+00:00', {column}, '-{}.{:06} seconds')",
            micros / 1_000_000,
            micros % 1_000_000
        ),
    }
}
