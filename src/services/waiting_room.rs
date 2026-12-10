use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, AssertSqlSafe, col, values};
use laravel::time::{ExactDuration, SignedDuration, Timestamp};
use serde::Serialize;

use crate::database::clock;
use crate::events::{WaitingRoomAdmitted, outbox};
use crate::models::ticket::{sign, signed};
use crate::models::waiting_room::{ENTRIES, Entry, EntryStatus, LATE, ROOMS, Room};
use crate::{Error, Event, HasTickets};

/// The version prefix of an admission token: `A1.{entry}.{user}.{event}.{signature}`.
const PREFIX: &str = "A1";

/// How far behind its turns a room catches up: a second, the tick's period. A room further
/// behind, as when every server was down, lets one batch in and carries on from then.
const CATCH_UP: SignedDuration = SignedDuration::from_secs(1);

/// The most entries one statement lets in.
const CHUNK: usize = 500;

/// An event's waiting room for a rush: [`Event::waiting_room`] returns it.
///
/// Buyers join a line kept in the database, so any server takes any buyer. Who joins before the
/// sale opens gets a place drawn at random, so arriving first, or by a script, gains nothing, and
/// who joins later goes to the back. From `opens_at`, a batch is let in every so often, in line
/// order, each buyer with a signed token that their holds need, for a while and up to a number
/// of tickets. Each server's tick lets the batches in, once a second; each turn is taken by one
/// conditional update, so they're let in once however many servers there are, and any of them
/// may stop or start mid-rush.
///
/// ```no_run
/// use laravel::prelude::*;
/// use laravel_ticketing::prelude::*;
/// use laravel_ticketing::Admission;
///
/// # async fn example(concert: Event, ga: TicketType, user: impl HasTickets, nine: laravel::time::Timestamp) -> laravel::Result<()> {
/// concert.waiting_room().create().opens_at(nine).admit(500).every(30.seconds()).await?;
///
/// concert.waiting_room().join(&user).await?;
/// if let Some(Admission::Admitted { token, .. }) = concert.waiting_room().admission(&user).await? {
///     let hold = ga.hold(2).for_user(&user).admission(&token).await?;
/// }
/// # Ok(()) }
/// ```
pub struct WaitingRoom<'a> {
    event: &'a Event,
}

/// Where a buyer is in a waiting room. It serializes with a `status`, for a page that asks. More
/// states may come, so a `match` needs a `_` arm.
///
/// ```no_run
/// use laravel_ticketing::Admission;
///
/// # async fn example(concert: laravel_ticketing::Event, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
/// match concert.waiting_room().join(&user).await? {
///     Admission::Early { opens_at } => { /* "you'll get a place at random when the sale opens" */ }
///     Admission::Waiting { position, expected_at } => { /* "you're number {position}" */ }
///     Admission::Admitted { token, quantity, expires_at } => { /* send them to the shop */ }
///     Admission::Expired => { /* join again, at the back */ }
///     _ => { /* a state a later version adds */ }
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Admission {
    /// In line before the sale opens. Everyone who joins before then gets a place at random,
    /// shown once it opens.
    Early { opens_at: Timestamp },
    /// In line at `position`, from 1, to be let in about `expected_at` if nobody ahead leaves.
    Waiting {
        position: u64,
        expected_at: Timestamp,
    },
    /// Let in: their holds may have up to `quantity` tickets, made with `token` until
    /// `expires_at`.
    Admitted {
        token: String,
        quantity: i64,
        expires_at: Timestamp,
    },
    /// Let in, but their time ran out. Joining again puts them at the back.
    Expired,
}

impl Event {
    /// The event's waiting room, which a sale with a rush sells through: buyers join it, are let
    /// in in batches, and hold with their admission's token.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let admission = concert.waiting_room().join(&user).await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub const fn waiting_room(&self) -> WaitingRoom<'_> {
        WaitingRoom { event: self }
    }
}

impl<'a> WaitingRoom<'a> {
    /// Put the event's sale behind a waiting room, or change the settings it names of the one it
    /// has. Awaiting it sets the room up: from `opens_at` (now, unless it says), it lets in 100
    /// buyers every 10 seconds, each for 10 minutes and up to the event's `max_per_user` tickets,
    /// or 4.
    ///
    /// ```no_run
    /// use laravel::prelude::*;
    ///
    /// # async fn example(concert: laravel_ticketing::Event, nine: laravel::time::Timestamp) -> laravel::Result<()> {
    /// concert
    ///     .waiting_room()
    ///     .create()
    ///     .opens_at(nine)
    ///     .admit(500)
    ///     .every(30.seconds())
    ///     .admission_lasts(15.minutes())
    ///     .max_per_admission(4)
    ///     .await?;
    /// concert.waiting_room().create().admit(1000).await?; // faster, mid-rush
    /// # Ok(()) }
    /// ```
    pub const fn create(&self) -> CreateWaitingRoom<'a> {
        CreateWaitingRoom {
            event: self.event,
            opens_at: None,
            admit: None,
            every: None,
            lasts: None,
            max_per_admission: None,
        }
    }

    /// Put the user in line, and say where they are. Joining again while in line, or while let
    /// in, changes nothing; joining after their time ran out puts them at the back.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let admission = concert.waiting_room().join(&user).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NoWaitingRoom`], or when the database can't be written.
    pub async fn join(&self, user: &impl HasTickets) -> laravel::Result<Admission> {
        let user = user.ticketing_id();
        let Some(room) = self.room().await? else {
            return Err(Error::NoWaitingRoom {
                event: self.event.name.clone(),
            }
            .into());
        };
        let now = clock::read().await?;
        let draw = if now < room.opens_at { draw() } else { LATE };
        self.enter(&room, user, draw).await?;
        let mut entry = self.entry(user).await?;
        if let Some(ended) = &entry
            && ended.status == EntryStatus::Admitted
            && ended.expires_at.is_none_or(|at| at <= now)
        {
            // Their time ran out: to the back of the line...
            db::table(ENTRIES)
                .filter(col("id").eq(ended.id))
                .delete()
                .await?;
            self.enter(&room, user, LATE).await?;
            entry = self.entry(user).await?;
        }
        let entry = entry.ok_or_else(|| {
            laravel::Error::msg("the user left the waiting room as they joined; join again")
        })?;
        status(&room, &entry, now).await
    }

    /// Where the user is, or `None` when they aren't in line, or the event has no waiting room.
    ///
    /// ```no_run
    /// use laravel_ticketing::Admission;
    ///
    /// # async fn example(concert: laravel_ticketing::Event, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// if let Some(Admission::Waiting { position, .. }) = concert.waiting_room().admission(&user).await? {
    ///     println!("you're number {position}");
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn admission(&self, user: &impl HasTickets) -> laravel::Result<Option<Admission>> {
        let Some(room) = self.room().await? else {
            return Ok(None);
        };
        let Some(entry) = self.entry(user.ticketing_id()).await? else {
            return Ok(None);
        };
        let now = clock::read().await?;
        Ok(Some(status(&room, &entry, now).await?))
    }

    /// Take the user out of line, or end their admission, and say whether they were in it. Their
    /// holds stay theirs.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let left = concert.waiting_room().leave(&user).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written.
    pub async fn leave(&self, user: &impl HasTickets) -> laravel::Result<bool> {
        Ok(db::table(ENTRIES)
            .filter(col("event_id").eq(self.event.id) & col("user_id").eq(user.ticketing_id()))
            .delete()
            .await?
            > 0)
    }

    /// Close the waiting room, once the rush is over: its line goes, and holds need no admission
    /// again. Says whether there was one.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
    /// concert.waiting_room().close().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written.
    pub async fn close(&self) -> laravel::Result<bool> {
        let event = self.event.id;
        db::transaction_with_attempts(5, async |_| {
            let closed = db::table(ROOMS)
                .filter(col("event_id").eq(event))
                .delete()
                .await?;
            db::table(ENTRIES)
                .filter(col("event_id").eq(event))
                .delete()
                .await?;
            Ok(closed > 0)
        })
        .await
    }

    async fn room(&self) -> laravel::Result<Option<Room>> {
        Room::query()
            .filter(Room::event_id.eq(self.event.id))
            .first()
            .await
    }

    async fn entry(&self, user: i64) -> laravel::Result<Option<Entry>> {
        Entry::query()
            .filter(Entry::event_id.eq(self.event.id) & Entry::user_id.eq(user))
            .first()
            .await
    }

    /// Put the user in line at `draw`, unless they're in it.
    async fn enter(&self, room: &Room, user: i64, draw: i64) -> laravel::Result<()> {
        let now = clock::now()?;
        db::table(ENTRIES)
            .insert_or_ignore(values! {
                event_id: self.event.id,
                user_id: user,
                draw: draw,
                status: EntryStatus::Waiting,
                quantity: room.max_per_admission,
                used: 0,
                created_at: now.clone(),
                updated_at: now,
            })
            .await?;
        Ok(())
    }
}

impl WaitingRoom<'_> {
    /// Let the next batch in, for every waiting room whose turn has come by the database's
    /// clock, and return how many buyers were let in. A tick runs it every second on every
    /// server and queue worker; it's safe on all of them at once, as each turn is taken by one
    /// conditional update, and a server that stops mid-batch leaves the turn to the next.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// let admitted = laravel_ticketing::WaitingRoom::admit().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read or written.
    pub async fn admit() -> laravel::Result<u64> {
        let waiting = EntryStatus::Waiting;
        let due = Room::query()
            .filter(col("next_batch_at").le(clock::now()?))
            .filter(db::raw!(
                "EXISTS (SELECT 1 FROM ticketing_waiting_room_entries e WHERE e.event_id = ticketing_waiting_rooms.event_id AND e.status = {waiting})"
            ))
            .order_by(Room::id)
            .get()
            .await?;
        if due.is_empty() {
            return Ok(0);
        }
        let now = clock::read().await?;
        let mut admitted = 0;
        for mut room in due {
            // A room behind its turns catches up on the last second's...
            while let Some((batch, next)) =
                db::transaction_with_attempts(5, async |_| let_in(&room, now).await).await?
            {
                admitted += batch;
                room.batches += 1;
                room.next_batch_at = next;
                if next > now {
                    break;
                }
            }
        }
        Ok(admitted)
    }
}

/// Take the room's turn, as it was read, and let the next batch in, in the caller's transaction:
/// how many came in, and when the next turn is. `None` when another server took the turn.
async fn let_in(room: &Room, now: Timestamp) -> laravel::Result<Option<(u64, Timestamp)>> {
    let every = SignedDuration::from_millis(room.every_ms);
    let next = room.next_batch_at + every;
    let next = if next > now - CATCH_UP {
        next
    } else {
        now + every
    };
    // A turn lets someone in, so a room catching up on its turns takes none once nobody waits...
    let (event, waiting) = (room.event_id, EntryStatus::Waiting);
    let taken = db::table(ROOMS)
        .filter(col("id").eq(room.id) & col("batches").eq(room.batches))
        .filter(db::raw!(
            "EXISTS (SELECT 1 FROM ticketing_waiting_room_entries e WHERE e.event_id = {event} AND e.status = {waiting})"
        ))
        .update(
            values! { batches: room.batches + 1, next_batch_at: next, updated_at: clock::now()? },
        )
        .await?;
    if taken == 0 {
        return Ok(None);
    }
    let entries = Entry::query()
        .filter(Entry::event_id.eq(room.event_id) & Entry::status.eq(EntryStatus::Waiting))
        .order_by(Entry::draw)
        .order_by(Entry::id)
        .limit(u64::try_from(room.admit).unwrap_or(0))
        .lock_for_update()
        .get()
        .await?;
    let admitted_at = clock::read().await?;
    let expires_at = admitted_at + SignedDuration::from_secs(room.lasts_seconds);
    for chunk in entries.chunks(CHUNK) {
        db::table(ENTRIES)
            .filter(col("id").is_in(chunk.iter().map(|entry| entry.id)))
            .update(values! {
                status: EntryStatus::Admitted,
                admitted_at: admitted_at,
                expires_at: expires_at,
                updated_at: clock::now()?,
            })
            .await?;
        let events: Vec<WaitingRoomAdmitted> = chunk
            .iter()
            .map(|entry| WaitingRoomAdmitted {
                id: outbox::id(),
                event_id: entry.event_id,
                user_id: entry.user_id,
                quantity: entry.quantity,
                expires_at,
            })
            .collect();
        outbox::record_all(&events).await?;
    }
    let batch = entries.len() as u64;
    db::table(ROOMS)
        .filter(col("id").eq(room.id))
        .increment("admitted", batch as i64)
        .await?;
    Ok(Some((batch, next)))
}

/// Where the entry is, by the database's time `now`.
async fn status(room: &Room, entry: &Entry, now: Timestamp) -> laravel::Result<Admission> {
    Ok(match (entry.status, entry.expires_at) {
        (EntryStatus::Admitted, Some(expires_at)) if expires_at > now => Admission::Admitted {
            token: sign(&format!(
                "{PREFIX}.{}.{}.{}",
                entry.id, entry.user_id, entry.event_id
            ))?,
            quantity: entry.quantity,
            expires_at,
        },
        (EntryStatus::Admitted, _) => Admission::Expired,
        (EntryStatus::Waiting, _) if now < room.opens_at => Admission::Early {
            opens_at: room.opens_at,
        },
        (EntryStatus::Waiting, _) => {
            // ponytail: a count of who's ahead, an index range as long as the line ahead; keep a
            // place number on the entry if lines of many thousands poll often.
            let (draw, id) = (entry.draw, entry.id);
            let ahead = db::table(ENTRIES)
                .filter(col("event_id").eq(entry.event_id) & col("status").eq(EntryStatus::Waiting))
                .filter(db::raw!("(draw, id) < ({draw}, {id})"))
                .count()
                .await?;
            let turns = i64::try_from(ahead / u64::try_from(room.admit.max(1)).unwrap_or(1))
                .unwrap_or(i64::MAX);
            let wait = SignedDuration::from_millis(room.every_ms.saturating_mul(turns));
            Admission::Waiting {
                position: ahead + 1,
                expected_at: (room.next_batch_at + wait).max(now),
            }
        }
    })
}

/// A place in line at random, from the operating system's generator, before every [`LATE`] one.
fn draw() -> i64 {
    let (high, low) = laravel::str::uuid().as_u64_pair();
    i64::try_from((high ^ low) >> 1).map_or(0, |draw| draw.min(LATE - 1))
}

/// The admission a hold of the event for `user` counts against, from its token, once its
/// signature, event and buyer are right. The admission itself is counted in the hold's
/// transaction, by [`Admissions`].
pub(crate) fn verify(event: i64, user: Option<i64>, token: &str) -> laravel::Result<i64> {
    let invalid = |message: &str| -> laravel::Error {
        Error::InvalidAdmission {
            message: message.to_owned(),
        }
        .into()
    };
    let mut parts = signed(token)?.unwrap_or_default().split('.');
    let (Some(PREFIX), Some(entry), Some(holder), Some(signed_event), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(invalid(
            "it isn't one this application signed; send the buyer's token as it was given",
        ));
    };
    if signed_event.parse() != Ok(event) {
        return Err(invalid(
            "it's for another event; join this event's waiting room",
        ));
    }
    if holder.parse().ok() != user {
        return Err(invalid(
            "it was given to another buyer; hold for the buyer who joined",
        ));
    }
    entry
        .parse()
        .map_err(|_| invalid("it isn't one this application signed"))
}

/// Whether the event's sale has a waiting room.
pub(crate) async fn exists(event: i64) -> laravel::Result<bool> {
    db::table(ROOMS)
        .filter(col("event_id").eq(event))
        .exists()
        .await
}

/// The refusal of a hold without an admission, of the event's sale behind a waiting room.
pub(crate) async fn required(event: i64) -> laravel::Result<Error> {
    Ok(Error::AdmissionRequired {
        event: Event::find_or_fail(event).await?.name,
    })
}

/// A batch's counts against its holds' admissions: read once, their rows locked, before its
/// holds share out their stock, counted in memory hold by hold in the order they came, and written
/// once, in one statement.
pub(crate) struct Admissions {
    event: i64,
    /// Each admission let in that lasts by the database's clock: its quantity, and what its holds
    /// have.
    live: BTreeMap<i64, (i64, i64)>,
    /// What the batch counts, by admission.
    counted: BTreeMap<i64, i64>,
}

impl Admissions {
    /// Read and lock the admissions, of the event's waiting room, that holds of a batch count
    /// against.
    pub(crate) async fn read(
        event: i64,
        entries: impl IntoIterator<Item = i64>,
    ) -> laravel::Result<Self> {
        let ids: BTreeSet<i64> = entries.into_iter().collect();
        let mut admissions = Self {
            event,
            live: BTreeMap::new(),
            counted: BTreeMap::new(),
        };
        if ids.is_empty() {
            return Ok(admissions);
        }
        let rows: Vec<(i64, i64, i64)> = db::table(ENTRIES)
            .select(["id", "quantity", "used"])
            .filter(col("id").is_in(ids) & col("status").eq(EntryStatus::Admitted))
            .filter(col("expires_at").gt(clock::now()?))
            .order_by("id")
            .lock_for_update()
            .get()
            .await?;
        let rows = rows.into_iter();
        admissions.live = rows
            .map(|(id, quantity, used)| (id, (quantity, used)))
            .collect();
        Ok(admissions)
    }

    /// Count `n` tickets against the admission while its holds stay within its quantity. Says
    /// whether it counted them: not when the event's waiting room has closed, as its sale needs no
    /// admission then. A refusal counts nothing.
    pub(crate) async fn take(
        &mut self,
        entry: i64,
        n: i64,
    ) -> laravel::Result<Result<bool, Error>> {
        if let Some((quantity, used)) = self.live.get_mut(&entry)
            && used.saturating_add(n) <= *quantity
        {
            *used += n;
            *self.counted.entry(entry).or_default() += n;
            return Ok(Ok(true));
        }
        if !exists(self.event).await? {
            return Ok(Ok(false));
        }
        Ok(Err(match self.live.get(&entry) {
            Some(&(quantity, used)) => Error::AdmissionUsedUp { quantity, used },
            None => refusal(entry).await?,
        }))
    }

    /// Give back `n` tickets that [`take`](Self::take) counted, for a hold refused after.
    pub(crate) fn give_back(&mut self, entry: i64, n: i64) {
        if let Some((_, used)) = self.live.get_mut(&entry) {
            *used -= n;
        }
        *self.counted.entry(entry).or_default() -= n;
    }

    /// Write what the batch counted.
    pub(crate) async fn write(&self) -> laravel::Result<()> {
        let counted: Vec<(i64, i64)> = (self.counted.iter())
            .filter(|(_, n)| **n != 0)
            .map(|(entry, n)| (*entry, *n))
            .collect();
        if counted.is_empty() {
            return Ok(());
        }
        // Ids the database gave and counts of tickets, so the SQL is only numbers...
        let cases: String = (counted.iter())
            .map(|(entry, n)| format!(" WHEN {entry} THEN {n}"))
            .collect();
        db::table(ENTRIES)
            .filter(col("id").is_in(counted.iter().map(|(entry, _)| *entry).collect::<Vec<_>>()))
            .update(values! { used: db::raw!(AssertSqlSafe(format!("used + CASE id{cases} END"))) })
            .await?;
        Ok(())
    }
}

/// Whether the admission lets its buyer in now, by the database's clock, in the caller's
/// transaction: a waitlist join of a sale behind a waiting room needs one, and counts nothing.
pub(crate) async fn check(entry: i64) -> laravel::Result<Result<(), Error>> {
    let live = db::table(ENTRIES)
        .filter(col("id").eq(entry) & col("status").eq(EntryStatus::Admitted))
        .filter(col("expires_at").gt(clock::now()?))
        .exists()
        .await?;
    Ok(if live {
        Ok(())
    } else {
        Err(refusal(entry).await?)
    })
}

/// Why an admission didn't count: it was given up, it ran out, or its holds have all it allows.
async fn refusal(entry: i64) -> laravel::Result<Error> {
    let Some(admission) = Entry::find(entry).await? else {
        return Ok(Error::InvalidAdmission {
            message: "the buyer left the waiting room, or joined it again; use their new token"
                .to_owned(),
        });
    };
    let lasts = db::table(ENTRIES)
        .filter(col("id").eq(entry) & col("expires_at").gt(clock::now()?))
        .exists()
        .await?;
    Ok(match admission.expires_at {
        Some(expired_at) if !lasts => Error::AdmissionExpired { expired_at },
        _ => Error::AdmissionUsedUp {
            quantity: admission.quantity,
            used: admission.used,
        },
    })
}

/// Give `n` tickets back to the admission, as a hold of it ends unpaid.
pub(crate) async fn give_back(entry: i64, n: i64) -> laravel::Result<()> {
    db::table(ENTRIES)
        .filter(col("id").eq(entry) & col("used").ge(n))
        .decrement("used", n)
        .await?;
    Ok(())
}

/// Count `n` tickets against the admission again, as a payment lands after its hold ended, while
/// its holds stay within its quantity, however long ago it ran out. A refusal counts nothing; an
/// admission given up since, or of a room closed since, counts nothing and refuses nothing.
pub(crate) async fn recount(entry: i64, n: i64) -> laravel::Result<Result<(), Error>> {
    let counted = db::table(ENTRIES)
        .filter(col("id").eq(entry))
        .filter(db::raw!("used + {n} <= quantity"))
        .increment("used", n)
        .await?;
    if counted > 0 {
        return Ok(Ok(()));
    }
    Ok(match Entry::find(entry).await? {
        Some(admission) => Err(Error::AdmissionUsedUp {
            quantity: admission.quantity,
            used: admission.used,
        }),
        None => Ok(()),
    })
}

/// A waiting room being set up: [`WaitingRoom::create`] starts it, and awaiting it puts the
/// event's sale behind it.
///
/// ```no_run
/// use laravel::prelude::*;
///
/// # async fn example(concert: laravel_ticketing::Event, nine: laravel::time::Timestamp) -> laravel::Result<()> {
/// concert.waiting_room().create().opens_at(nine).admit(500).every(30.seconds()).await?;
/// # Ok(()) }
/// ```
#[must_use = "a waiting room is set up only when it's awaited"]
pub struct CreateWaitingRoom<'a> {
    event: &'a Event,
    opens_at: Option<Timestamp>,
    admit: Option<i64>,
    every: Option<ExactDuration>,
    lasts: Option<ExactDuration>,
    max_per_admission: Option<i64>,
}

impl CreateWaitingRoom<'_> {
    /// When the sale opens, and the first batch is let in: everyone who joined before then gets
    /// a place at random. A new room opens now, unless it says.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event, nine: laravel::time::Timestamp) -> laravel::Result<()> {
    /// concert.waiting_room().create().opens_at(nine).await?;
    /// # Ok(()) }
    /// ```
    pub const fn opens_at(mut self, at: Timestamp) -> Self {
        self.opens_at = Some(at);
        self
    }

    /// How many buyers each batch lets in, 100 unless it says.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
    /// concert.waiting_room().create().admit(500).await?;
    /// # Ok(()) }
    /// ```
    pub const fn admit(mut self, buyers: i64) -> Self {
        self.admit = Some(buyers);
        self
    }

    /// How long from one batch to the next, 10 seconds unless it says.
    ///
    /// ```no_run
    /// use laravel::prelude::*;
    ///
    /// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
    /// concert.waiting_room().create().admit(500).every(30.seconds()).await?;
    /// # Ok(()) }
    /// ```
    pub fn every(mut self, interval: impl Into<ExactDuration>) -> Self {
        self.every = Some(interval.into());
        self
    }

    /// How long a buyer let in has to hold, 10 minutes unless it says. A hold made in time lasts
    /// as long as holds do.
    ///
    /// ```no_run
    /// use laravel::prelude::*;
    ///
    /// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
    /// concert.waiting_room().create().admission_lasts(15.minutes()).await?;
    /// # Ok(()) }
    /// ```
    pub fn admission_lasts(mut self, duration: impl Into<ExactDuration>) -> Self {
        self.lasts = Some(duration.into());
        self
    }

    /// The most tickets a buyer's holds may have with one admission, held or bought, of any of
    /// the event's ticket types: the event's `max_per_user`, or 4, unless it says. The limits per
    /// user still apply.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event) -> laravel::Result<()> {
    /// concert.waiting_room().create().max_per_admission(2).await?;
    /// # Ok(()) }
    /// ```
    pub const fn max_per_admission(mut self, tickets: i64) -> Self {
        self.max_per_admission = Some(tickets);
        self
    }

    async fn run(self) -> laravel::Result<()> {
        let invalid = |message: &str| -> laravel::Error {
            Error::InvalidWaitingRoom {
                message: message.to_owned(),
            }
            .into()
        };
        let every_ms =
            (self.every).map(|every| i64::try_from(every.as_millis()).unwrap_or(i64::MAX));
        let lasts_seconds =
            (self.lasts).map(|lasts| i64::try_from(lasts.as_secs()).unwrap_or(i64::MAX));
        if self.admit.is_some_and(|admit| admit < 1) {
            return Err(invalid("each batch must let at least one buyer in"));
        }
        if every_ms.is_some_and(|every| every < 1) {
            return Err(invalid("batches must be at least a millisecond apart"));
        }
        if lasts_seconds.is_some_and(|lasts| lasts < 1) {
            return Err(invalid("an admission must last at least a second"));
        }
        if self.max_per_admission.is_some_and(|max| max < 1) {
            return Err(invalid("an admission must allow at least one ticket"));
        }
        let event = self.event.id;
        let opens_at = match self.opens_at {
            Some(at) => at,
            None => clock::read().await?,
        };
        let mut named = values! { updated_at: clock::now()? };
        for (column, value) in [
            ("admit", self.admit),
            ("every_ms", every_ms),
            ("lasts_seconds", lasts_seconds),
            ("max_per_admission", self.max_per_admission),
        ] {
            if let Some(value) = value {
                named = named.set(column, value);
            }
        }
        let room = values! {
            event_id: event,
            opens_at: opens_at,
            admit: self.admit.unwrap_or(100),
            every_ms: every_ms.unwrap_or(10_000),
            lasts_seconds: lasts_seconds.unwrap_or(600),
            max_per_admission: (self.max_per_admission)
                .or(self.event.max_per_user)
                .unwrap_or(4),
            next_batch_at: opens_at,
            created_at: clock::now()?,
            updated_at: clock::now()?,
        };
        let moved = self.opens_at;
        db::transaction_with_attempts(5, async |_| {
            if db::table(ROOMS).insert_or_ignore(room.clone()).await? > 0 {
                return Ok(());
            }
            let room = db::table(ROOMS).filter(col("event_id").eq(event));
            room.clone().update(named.clone()).await?;
            if let Some(at) = moved {
                room.clone().update(values! { opens_at: at }).await?;
                // A room that hasn't let anyone in yet opens at its new time...
                room.filter(col("batches").eq(0))
                    .update(values! { next_batch_at: at })
                    .await?;
            }
            Ok(())
        })
        .await
    }
}

impl<'a> IntoFuture for CreateWaitingRoom<'a> {
    type Output = laravel::Result<()>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}
