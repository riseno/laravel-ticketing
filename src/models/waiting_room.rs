//! The rows behind an event's [`WaitingRoom`](crate::WaitingRoom): its settings and turns, and
//! each buyer's place in it.

use laravel::model::model;
use laravel::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};

pub(crate) const ROOMS: &str = "ticketing_waiting_rooms";
pub(crate) const ENTRIES: &str = "ticketing_waiting_room_entries";

/// The place drawn for who joins once the sale is open: after every place drawn before.
pub(crate) const LATE: i64 = i64::MAX;

/// Where a buyer is in a waiting room.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EntryStatus {
    Waiting,
    /// Let in, until `expires_at`.
    Admitted,
}

/// An event's waiting room: its settings, and the turn it's on.
#[model(table = "ticketing_waiting_rooms")]
pub(crate) struct Room {
    pub id: i64,
    pub event_id: i64,
    /// When the first batch is let in.
    pub opens_at: Timestamp,
    /// How many each batch lets in.
    pub admit: i64,
    pub every_ms: i64,
    /// How long an admission lasts.
    pub lasts_seconds: i64,
    pub max_per_admission: i64,
    /// When the next batch is let in, by the database's clock.
    pub next_batch_at: Timestamp,
    /// The batches let in so far, which each turn moves on by one.
    pub batches: i64,
    /// The buyers let in so far.
    pub admitted: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// A buyer's place in an event's waiting room, then their admission.
#[model(table = "ticketing_waiting_room_entries")]
pub(crate) struct Entry {
    pub id: i64,
    pub event_id: i64,
    pub user_id: i64,
    /// The place drawn: at random before the sale opens, [`LATE`] after. Batches let entries in by
    /// `(draw, id)`.
    pub draw: i64,
    pub status: EntryStatus,
    /// The most its holds may have at once, held or bought.
    pub quantity: i64,
    /// What its holds have.
    pub used: i64,
    pub admitted_at: Option<Timestamp>,
    pub expires_at: Option<Timestamp>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}
