use std::future::{Future, IntoFuture};
use std::pin::Pin;

use laravel::db::{self, col, values};

use crate::database::stock::Stock;
use crate::database::{clock, latest};
use crate::events::{WaitlistOffered, outbox};
use crate::models::hold::{self, Spec};
use crate::models::waitlist_entry::ENTRIES;
use crate::models::{HasTickets, TicketType, WaitlistEntry, WaitlistStatus};
use crate::services::waiting_room;
use crate::{Error, TicketingConfig};

/// A ticket type's waitlist: [`TicketType::waitlist`] returns it.
///
/// When stock comes back, from a hold that expires or is released, or an order refunded or
/// cancelled, the transaction that gives it back offers it to the line, oldest first, as a hold
/// for `TICKETING_WAITLIST_HOLD_MINUTES`, so nobody outside the line can take it first. The line
/// is strict: the head waits for as many as it asked for, and those behind it wait too. Offers
/// for a ticket type are made one transaction at a time, under the ticket type's row lock.
///
/// ```no_run
/// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
/// let waitlist = ga.waitlist();
/// waitlist.join(&user).await?;
/// let place = waitlist.position(&user).await?;
/// waitlist.leave(&user).await?;
/// # Ok(()) }
/// ```
pub struct Waitlist<'a> {
    ticket_type: &'a TicketType,
}

impl<'a> Waitlist<'a> {
    pub(crate) const fn new(ticket_type: &'a TicketType) -> Self {
        Self { ticket_type }
    }

    /// Put the user in line, at the back. Joining again while in line, or while holding an
    /// offer, returns their entry; joining after an offer ended goes to the back again. While
    /// the sale has a waiting room, joining needs the buyer's admission:
    /// [`admission`](JoinWaitlist::admission).
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let entry = ga.waitlist().join(&user).quantity(2).await?;
    /// # Ok(()) }
    /// ```
    pub fn join(&self, user: &impl HasTickets) -> JoinWaitlist<'a> {
        JoinWaitlist {
            ticket_type: self.ticket_type,
            user: user.ticketing_id(),
            quantity: 1,
            admission: None,
        }
    }

    /// Take the user out of line, and say whether they were in it. An offer they hold stays
    /// theirs until it's released or expires.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let left = ga.waitlist().leave(&user).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written.
    pub async fn leave(&self, user: &impl HasTickets) -> laravel::Result<bool> {
        Ok(db::table(ENTRIES)
            .filter(
                col("ticket_type_id").eq(self.ticket_type.id)
                    & col("user_id").eq(user.ticketing_id()),
            )
            .filter(col("status").eq(WaitlistStatus::Waiting))
            .update(values! { status: WaitlistStatus::Left, updated_at: clock::now()? })
            .await?
            > 0)
    }

    /// The user's place in line, from 1, or `None` when they aren't waiting.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// if let Some(place) = ga.waitlist().position(&user).await? {
    ///     println!("you're number {place}");
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn position(&self, user: &impl HasTickets) -> laravel::Result<Option<u64>> {
        let waiting = WaitlistEntry::query()
            .filter(WaitlistEntry::ticket_type_id.eq(self.ticket_type.id))
            .filter(WaitlistEntry::status.eq(WaitlistStatus::Waiting));
        let Some(entry) = waiting
            .clone()
            .filter(WaitlistEntry::user_id.eq(user.ticketing_id()))
            .first()
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(
            waiting
                .filter(WaitlistEntry::id.le(entry.id))
                .count()
                .await?,
        ))
    }

    /// The entries in line, in order.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType) -> laravel::Result<()> {
    /// let waiting = ga.waitlist().waiting().await?.len();
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the database can't be read.
    pub async fn waiting(&self) -> laravel::Result<Vec<WaitlistEntry>> {
        WaitlistEntry::query()
            .filter(WaitlistEntry::ticket_type_id.eq(self.ticket_type.id))
            .filter(WaitlistEntry::status.eq(WaitlistStatus::Waiting))
            .order_by(WaitlistEntry::id)
            .get()
            .await
    }

    /// Offer what's available of `ticket_type` to its line, in the caller's transaction, and
    /// return the entries offered a hold.
    pub(crate) async fn offer(ticket_type: &TicketType) -> laravel::Result<Vec<WaitlistEntry>> {
        Stock::of(ticket_type).lock().await?;
        // Offered as it is under the lock, not as the caller loaded it: staff may have changed
        // its limits, seats or pool since, which a hold of the copy would be refused for...
        let Some(ticket_type) =
            latest(TicketType::query().filter(TicketType::id.eq(ticket_type.id)))?
                .first()
                .await?
        else {
            return Ok(Vec::new());
        };
        let lasts = laravel::config()
            .section::<TicketingConfig>()
            .waitlist_hold_for;
        let mut offered = Vec::new();
        let mut after = 0;
        loop {
            // A locking read sees what's committed, where MySQL's plain read would see the
            // transaction's snapshot, and an entry offered since would come back forever...
            let Some(entry) = WaitlistEntry::query()
                .filter(WaitlistEntry::ticket_type_id.eq(ticket_type.id))
                .filter(
                    WaitlistEntry::status.eq(WaitlistStatus::Waiting) & WaitlistEntry::id.gt(after),
                )
                .order_by(WaitlistEntry::id)
                .lock_for_update()
                .first()
                .await?
            else {
                return Ok(offered);
            };
            after = entry.id;
            if !WaitlistEntry::transition(
                entry.id,
                WaitlistStatus::Waiting,
                WaitlistStatus::Offered,
            )
            .await?
            {
                continue;
            }
            let spec = Spec {
                ticket_type: ticket_type.clone(),
                quantity: entry.quantity,
                seats: None,
                accessible: false,
                user: Some(entry.user_id),
                seconds: i64::try_from(lasts.as_secs()).unwrap_or(i64::MAX),
                waitlist_entry: Some(entry.id),
                admission: None,
                bundle: None,
            };
            // ...and to a max per order lowered since the entry joined.
            let hold = match hold::check_quantity(&ticket_type, entry.quantity) {
                Ok(()) => {
                    db::transaction(async |_| hold::reserve(std::slice::from_ref(&spec)).await)
                        .await
                }
                Err(error) => Err(error.into()),
            };
            match hold.map(|mut parts| parts.swap_remove(0)) {
                Ok(hold) => {
                    db::table(ENTRIES)
                        .filter(col("id").eq(entry.id))
                        .update(values! { hold_id: hold.id, offered_at: clock::now()?, updated_at: clock::now()? })
                        .await?;
                    outbox::record(&WaitlistOffered {
                        id: outbox::id(),
                        waitlist_entry_id: entry.id,
                        hold_id: hold.id,
                        ticket_type_id: ticket_type.id,
                        user_id: entry.user_id,
                        quantity: entry.quantity,
                    })
                    .await?;
                    offered.push(WaitlistEntry::find_or_fail(entry.id).await?);
                }
                Err(error) => match Error::from_laravel(&error) {
                    // They'd pass a limit: they leave the line, and the next is offered...
                    Some(
                        Error::OrderLimitExceeded { .. }
                        | Error::UserLimitExceeded { .. }
                        | Error::EventLimitExceeded { .. },
                    ) => {
                        WaitlistEntry::transition(
                            entry.id,
                            WaitlistStatus::Offered,
                            WaitlistStatus::Expired,
                        )
                        .await?;
                    }
                    Some(
                        Error::SoldOut { .. }
                        | Error::NotOnSale { .. }
                        | Error::NoSeatsTogether { .. },
                    ) => {
                        WaitlistEntry::transition(
                            entry.id,
                            WaitlistStatus::Offered,
                            WaitlistStatus::Waiting,
                        )
                        .await?;
                        return Ok(offered);
                    }
                    _ => return Err(error),
                },
            }
        }
    }
}

/// Joining a waitlist: [`Waitlist::join`] starts it, and awaiting it puts the user in line, then
/// offers any stock that's there to the head of the line.
///
/// ```no_run
/// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
/// let entry = ga.waitlist().join(&user).quantity(2).await?;
/// # Ok(()) }
/// ```
#[must_use = "joining a waitlist does nothing until it's awaited"]
pub struct JoinWaitlist<'a> {
    ticket_type: &'a TicketType,
    user: i64,
    quantity: i64,
    admission: Option<String>,
}

impl JoinWaitlist<'_> {
    /// How many tickets they wait for, 1 unless it says.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let entry = ga.waitlist().join(&user).quantity(4).await?;
    /// # Ok(()) }
    /// ```
    pub const fn quantity(mut self, quantity: i64) -> Self {
        self.quantity = quantity;
        self
    }

    /// Join with the buyer's admission from the event's waiting room, which joining needs while
    /// the sale has one, so nobody skips its line through the waitlist: the token
    /// [`Admission::Admitted`](crate::Admission::Admitted) gave them, while it lasts. Joining
    /// counts nothing against it.
    ///
    /// ```no_run
    /// # async fn example(ga: laravel_ticketing::TicketType, user: impl laravel_ticketing::HasTickets, token: String) -> laravel::Result<()> {
    /// let entry = ga.waitlist().join(&user).admission(&token).await?;
    /// # Ok(()) }
    /// ```
    pub fn admission(mut self, token: impl Into<String>) -> Self {
        self.admission = Some(token.into());
        self
    }

    async fn run(self) -> laravel::Result<WaitlistEntry> {
        let ticket_type = self.ticket_type;
        hold::check_quantity(ticket_type, self.quantity)?;
        let (user, quantity, event) = (self.user, self.quantity, ticket_type.event_id);
        let admission = (self.admission.as_deref())
            .map(|token| waiting_room::verify(event, Some(user), token))
            .transpose()?;
        db::transaction_with_attempts(5, async |_| {
            Stock::of(ticket_type).lock().await?;
            if waiting_room::exists(event).await? {
                match admission {
                    Some(entry) => waiting_room::check(entry).await??,
                    None => return Err(waiting_room::required(event).await?.into()),
                }
            }
            let mine = WaitlistEntry::query().filter(
                WaitlistEntry::ticket_type_id.eq(ticket_type.id) & WaitlistEntry::user_id.eq(user),
            );
            if let Some(entry) = mine.clone().first().await? {
                if matches!(
                    entry.status,
                    WaitlistStatus::Waiting | WaitlistStatus::Offered
                ) {
                    return Ok(entry);
                }
                mine.delete().await?;
            }
            let now = clock::now()?;
            let id = db::table(ENTRIES)
                .insert_get_id(
                    values! {
                        ticket_type_id: ticket_type.id,
                        user_id: user,
                        quantity: quantity,
                        status: WaitlistStatus::Waiting,
                        created_at: now.clone(),
                        updated_at: now,
                    },
                    "id",
                )
                .await?;
            Waitlist::offer(ticket_type).await?;
            WaitlistEntry::find_or_fail(id).await
        })
        .await
    }
}

impl<'a> IntoFuture for JoinWaitlist<'a> {
    type Output = laravel::Result<WaitlistEntry>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}
