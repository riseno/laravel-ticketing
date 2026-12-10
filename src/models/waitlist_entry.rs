use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, model};
use laravel::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

use crate::database::clock;
use crate::models::{Hold, TicketType};

pub(crate) const ENTRIES: &str = "ticketing_waitlist_entries";

/// Where a waitlist entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WaitlistStatus {
    /// In line.
    Waiting,
    /// Offered a hold, which is theirs until it expires.
    Offered,
    /// Bought the offered tickets.
    Converted,
    /// Let the offer's hold run out, or would have passed their limit.
    Expired,
    /// Left the line.
    Left,
}

/// A user in line for a sold-out ticket type.
///
/// ```no_run
/// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
/// let entry = ga.waitlist().join(&user).quantity(2).await?;
/// if let Some(hold) = entry.hold().await? {
///     // Offered already: check the hold out.
/// }
/// # Ok(()) }
/// ```
#[model(table = "ticketing_waitlist_entries")]
#[non_exhaustive]
pub struct WaitlistEntry {
    pub id: i64,
    pub ticket_type_id: i64,
    pub user_id: i64,
    pub quantity: i64,
    pub status: WaitlistStatus,
    /// The hold offered to them, once there is one.
    pub hold_id: Option<i64>,
    pub offered_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub ticket_type: BelongsTo<TicketType>,
}

impl WaitlistEntry {
    /// The hold offered to this entry, while it's active.
    ///
    /// ```no_run
    /// # async fn example(entry: laravel_ticketing::WaitlistEntry) -> laravel::Result<()> {
    /// if let Some(hold) = entry.fresh().await?.unwrap().hold().await? {
    ///     let checkout = hold.checkout().await?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn hold(&self) -> laravel::Result<Option<Hold>> {
        match self.hold_id {
            Some(id) => Hold::find_active(id).await,
            None => Ok(None),
        }
    }

    /// Move the entry from `from` to `to`, unless it's moved on already.
    pub(crate) async fn transition(
        id: i64,
        from: WaitlistStatus,
        to: WaitlistStatus,
    ) -> laravel::Result<bool> {
        Ok(db::table(ENTRIES)
            .filter(col("id").eq(id) & col("status").eq(from))
            .update(values! { status: to, updated_at: clock::now()? })
            .await?
            > 0)
    }
}
