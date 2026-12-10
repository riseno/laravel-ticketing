//! The database's clock, in each driver's SQL. Every expiry is written and compared with it, so
//! servers whose clocks disagree still agree on when a hold runs out.

use laravel::db::{self, AssertSqlSafe, Driver, Raw};
use laravel::time::Timestamp;

/// The database's current time, as a value or in a condition.
pub(crate) fn now() -> laravel::Result<Raw> {
    later(0)
}

/// The database's current time plus `seconds`.
pub(crate) fn later(seconds: i64) -> laravel::Result<Raw> {
    Ok(match db::default_connection()?.driver() {
        Driver::Postgres => {
            db::raw!("((CURRENT_TIMESTAMP AT TIME ZONE 'UTC') + make_interval(secs => {seconds}))")
        }
        Driver::MySql | Driver::MariaDb => {
            db::raw!("(UTC_TIMESTAMP(6) + INTERVAL {seconds} SECOND)")
        }
        // The format Laravel writes a `Timestamp` in, so text comparison orders them...
        Driver::Sqlite => {
            let modifier = format!("{seconds:+} seconds");
            db::raw!("strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', {modifier})")
        }
    })
}

/// The database's current time, read, for arithmetic on times the database gave.
pub(crate) async fn read() -> laravel::Result<Timestamp> {
    let sql = match db::default_connection()?.driver() {
        Driver::Postgres => "SELECT CURRENT_TIMESTAMP AT TIME ZONE 'UTC'",
        Driver::MySql | Driver::MariaDb => "SELECT UTC_TIMESTAMP(6)",
        Driver::Sqlite => "SELECT strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')",
    };
    db::default_connection()?
        .query(AssertSqlSafe(sql))
        .scalar::<Timestamp>()
        .await?
        .ok_or_else(|| laravel::Error::msg("the database didn't say what time it is"))
}

/// Whether the default connection can skip rows another transaction has locked:
/// `FOR UPDATE SKIP LOCKED` on PostgreSQL and MySQL 8. SQLite has one writer, so it needn't.
pub(crate) fn skips_locked() -> laravel::Result<bool> {
    Ok(!matches!(
        db::default_connection()?.driver(),
        Driver::Sqlite
    ))
}
