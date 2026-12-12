//! The database's clock, the stock counters and the seats on sale, which every guarantee rests on.

use laravel::db::{self, Builder, Driver};

pub(crate) mod clock;
pub(crate) mod seats;
pub(crate) mod stock;

/// The query, reading what's committed: MySQL's plain read would see the transaction's snapshot,
/// which a transaction that read before it locked the ticket type's row took too early.
pub(crate) fn latest<M>(query: Builder<M>) -> laravel::Result<Builder<M>> {
    Ok(match db::default_connection()?.driver() {
        Driver::MySql | Driver::MariaDb => query.shared_lock(),
        Driver::Postgres | Driver::Sqlite => query,
    })
}
