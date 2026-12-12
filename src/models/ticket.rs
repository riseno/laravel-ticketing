use std::future::{Future, IntoFuture};
use std::pin::Pin;

use hmac::{Hmac, KeyInit, Mac};
use laravel::db::{self, col, values};
use laravel::model::{BelongsTo, model};
use laravel::prelude::*;
use laravel::time::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::database::{clock, latest, seats};
use crate::events::{TicketCheckedIn, TicketIssued, TicketTransferred, outbox};
use crate::{Error, Event, HasTickets, HoldRecord, Money, Order, TicketType, TicketingConfig};

pub(crate) const TICKETS: &str = "ticketing_tickets";

/// The version prefix of a QR payload: `T1.{id}.{code}.{signature}`.
const PREFIX: &str = "T1";

/// Whether a ticket admits someone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Enum)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TicketStatus {
    /// Admits its holder once.
    Valid,
    /// It was refunded, alone or with its order.
    Refunded,
    /// Its order was cancelled.
    Cancelled,
}

/// A place at the event, issued for a paid order, with a code that a signed QR payload carries,
/// and its seat when its ticket type has seats.
///
/// ```no_run
/// use laravel_ticketing::HasTickets;
///
/// # async fn example(user: impl HasTickets, friend: impl HasTickets) -> laravel::Result<()> {
/// let tickets = user.tickets().get().await?;
/// let payload = tickets[0].qr_code()?;
/// let moved = tickets[0].transfer_to(&friend).await?;
/// # Ok(()) }
/// ```
#[model(table = "ticketing_tickets")]
#[non_exhaustive]
pub struct Ticket {
    pub id: i64,
    pub order_id: i64,
    pub event_id: i64,
    pub ticket_type_id: i64,
    /// Who holds it now.
    pub user_id: Option<i64>,
    /// Its place in the order, from 1.
    pub number: i64,
    /// Its [`Seat`](crate::Seat), for a ticket type with seats.
    pub seat_id: Option<i64>,
    /// Its seat as the ticket prints it, which a check-in shows: `Stalls, row A, seat 12`.
    pub seat_label: Option<String>,
    /// What it cost before the order's discount, which weighs its share of the order in a refund:
    /// for a ticket of a bundle, its share of the bundle's price.
    #[embed]
    pub price: Money,
    /// Which of its order's bundles it's in, from 1, for a ticket of a bundle: it's refunded with
    /// the others of that bundle.
    pub bundle_number: Option<i64>,
    /// The secret the QR payload carries. A transfer replaces it.
    #[serde(skip)]
    pub code: String,
    pub status: TicketStatus,
    /// When it was scanned in, by the database's clock.
    pub checked_in_at: Option<Timestamp>,
    pub checked_in_gate: Option<String>,
    /// The [`Refund`](crate::Refund) that voided it, if one did.
    pub refund_id: Option<i64>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,

    #[belongs_to]
    pub order: BelongsTo<Order>,
    #[belongs_to]
    pub event: BelongsTo<Event>,
    #[belongs_to]
    pub ticket_type: BelongsTo<TicketType>,
}

impl Ticket {
    /// The text to draw as the ticket's QR code: its id and code, signed with HMAC-SHA256 so
    /// a payload can't be made up. Every server must sign with the same key.
    ///
    /// ```no_run
    /// # fn example(ticket: laravel_ticketing::Ticket) -> laravel::Result<()> {
    /// let payload = ticket.qr_code()?; // "T1.42.Zk3….9f1c…"
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotConfigured`] when neither `TICKETING_QR_KEY` nor `APP_KEY` is set.
    pub fn qr_code(&self) -> laravel::Result<String> {
        sign(&format!("{PREFIX}.{}.{}", self.id, self.code))
    }

    /// Give the ticket to another user. The old QR code stops working, as the code is replaced,
    /// and a ticket that was checked in, voided, or moved on since it was loaded stays put.
    ///
    /// ```no_run
    /// # async fn example(ticket: laravel_ticketing::Ticket, friend: impl laravel_ticketing::HasTickets) -> laravel::Result<()> {
    /// let ticket = ticket.transfer_to(&friend).await?;
    /// let new_payload = ticket.qr_code()?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::AlreadyCheckedIn`], [`Error::TicketVoid`] or [`Error::NotTheHolder`],
    /// or when the database can't be written.
    pub async fn transfer_to(&self, to: &impl HasTickets) -> laravel::Result<Self> {
        let to = to.ticketing_id();
        let id = self.id;
        db::transaction_with_attempts(5, async |_| {
            let holder = match self.user_id {
                Some(user) => col("user_id").eq(user),
                None => col("user_id").is_null(),
            };
            let moved = db::table(TICKETS)
                .filter(col("id").eq(id) & holder)
                .filter(col("status").eq(TicketStatus::Valid) & col("checked_in_at").is_null())
                .update(values! { user_id: to, code: laravel::str::random(32), updated_at: clock::now()? })
                .await?;
            if moved == 0 {
                let ticket = Self::find_or_fail(id).await?;
                return Err(refusal(&ticket).unwrap_or(Error::NotTheHolder { ticket: id }).into());
            }
            outbox::record(&TicketTransferred {
                id: outbox::id(),
                ticket_id: id,
                from_user_id: self.user_id,
                to_user_id: to,
            })
            .await
        })
        .await?;
        Self::find_or_fail(id).await
    }
}

/// Why a ticket can't be moved or scanned, if it's checked in or void.
fn refusal(ticket: &Ticket) -> Option<Error> {
    if let Some(at) = ticket.checked_in_at {
        return Some(Error::AlreadyCheckedIn {
            at,
            gate: ticket.checked_in_gate.clone(),
        });
    }
    (ticket.status != TicketStatus::Valid).then(|| Error::TicketVoid {
        ticket: ticket.id,
        status: format!("{:?}", ticket.status).to_lowercase(),
    })
}

/// `body`, followed by its signature: HMAC-SHA256 keyed from `TICKETING_QR_KEY`, or else
/// `APP_KEY`, as QR payloads and admission tokens are signed.
pub(crate) fn sign(body: &str) -> laravel::Result<String> {
    let signature = hex::encode(
        signer()?
            .chain_update(body.as_bytes())
            .finalize()
            .into_bytes(),
    );
    Ok(format!("{body}.{signature}"))
}

/// What [`sign`] signed, when the signature is right.
pub(crate) fn signed(payload: &str) -> laravel::Result<Option<&str>> {
    let Some((body, signature)) = payload.trim().rsplit_once('.') else {
        return Ok(None);
    };
    let Ok(signature) = hex::decode(signature) else {
        return Ok(None);
    };
    let right = signer()?
        .chain_update(body.as_bytes())
        .verify_slice(&signature)
        .is_ok();
    Ok(right.then_some(body))
}

/// The HMAC that signs, keyed with a key drawn from `TICKETING_QR_KEY`, or else `APP_KEY`, never
/// with the key itself: an HMAC the application makes with its key of what a user sends would
/// otherwise be a ticket or an admission token.
fn signer() -> laravel::Result<Hmac<Sha256>> {
    let config = laravel::config();
    let key = config
        .section::<TicketingConfig>()
        .qr_key
        .clone()
        .or_else(|| config.app.key.clone())
        .filter(|key| !key.is_empty())
        .ok_or(Error::NotConfigured(
            "set TICKETING_QR_KEY, or APP_KEY, to the same value on every server to sign QR codes",
        ))?;
    // The key as the message and a label as the HMAC's key, as HKDF extracts a key...
    let drawn = Hmac::<Sha256>::new_from_slice(b"laravel-ticketing")
        .expect("HMAC takes a key of any length")
        .chain_update(key.as_bytes())
        .finalize()
        .into_bytes();
    Ok(Hmac::new_from_slice(&drawn).expect("HMAC takes a key of any length"))
}

/// The ticket id and code in a QR payload whose signature is right.
fn verify(payload: &str) -> laravel::Result<Option<(i64, String)>> {
    let Some(body) = signed(payload)? else {
        return Ok(None);
    };
    let mut parts = body.splitn(3, '.');
    let (Some(PREFIX), Some(id), Some(code)) = (parts.next(), parts.next(), parts.next()) else {
        return Ok(None);
    };
    Ok(id.parse().ok().map(|id| (id, code.to_owned())))
}

impl Event {
    /// Start checking in the ticket in a QR payload scanned at this event's door. Awaiting it
    /// admits the ticket once: a second scan, at any gate on any server, fails with
    /// [`Error::AlreadyCheckedIn`], saying when and where, and a ticket for another event with
    /// [`Error::WrongEvent`].
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event, scanned: &str) -> laravel::Result<()> {
    /// let ticket = concert.check_in(scanned).at_gate("A").await?;
    /// # Ok(()) }
    /// ```
    pub const fn check_in<'a>(&'a self, payload: &'a str) -> CheckIn<'a> {
        CheckIn {
            payload,
            event: self.id,
            gate: None,
        }
    }
}

/// A scan at an event's door: [`Event::check_in`] starts it, and awaiting it admits the ticket
/// once, by one conditional update, however many gates and servers scan it.
///
/// ```no_run
/// use laravel_ticketing::Error;
///
/// # async fn example(scanned: &str, concert: laravel_ticketing::Event) -> laravel::Result<()> {
/// match concert.check_in(scanned).at_gate("A").await {
///     Ok(ticket) => println!("welcome, ticket {}", ticket.id),
///     Err(error) => match Error::from_laravel(&error) {
///         Some(Error::AlreadyCheckedIn { at, gate }) => println!("used at {at} at {gate:?}"),
///         _ => return Err(error),
///     },
/// }
/// # Ok(()) }
/// ```
#[must_use = "a check-in does nothing until it's awaited"]
pub struct CheckIn<'a> {
    payload: &'a str,
    event: i64,
    gate: Option<String>,
}

impl CheckIn<'_> {
    /// The gate scanning, which the ticket keeps and a second scan reports.
    ///
    /// ```no_run
    /// # async fn example(concert: laravel_ticketing::Event, scanned: &str) -> laravel::Result<()> {
    /// let ticket = concert.check_in(scanned).at_gate("North").await?;
    /// # Ok(()) }
    /// ```
    pub fn at_gate(mut self, gate: impl Into<String>) -> Self {
        self.gate = Some(gate.into());
        self
    }

    async fn run(self) -> laravel::Result<Ticket> {
        let Some((id, code)) = verify(self.payload)? else {
            return Err(Error::InvalidTicket.into());
        };
        let (gate, event) = (self.gate.as_deref(), self.event);
        db::transaction_with_attempts(5, async |_| {
            let now = clock::now()?;
            let admitted = db::table(TICKETS)
                .filter(col("id").eq(id) & col("code").eq(&code) & col("event_id").eq(event))
                .filter(col("status").eq(TicketStatus::Valid) & col("checked_in_at").is_null())
                .update(
                    values! { checked_in_at: now.clone(), checked_in_gate: gate, updated_at: now },
                )
                .await?;
            let ticket = Ticket::find(id).await?.ok_or(Error::InvalidTicket)?;
            if admitted == 0 {
                let error = if ticket.code != code {
                    Error::InvalidTicket
                } else if ticket.event_id != event {
                    Error::WrongEvent { ticket: id }
                } else {
                    refusal(&ticket).unwrap_or(Error::InvalidTicket)
                };
                return Err(error.into());
            }
            outbox::record(&TicketCheckedIn {
                id: outbox::id(),
                ticket_id: id,
                event_id: ticket.event_id,
                gate: ticket.checked_in_gate.clone(),
            })
            .await?;
            Ok(ticket)
        })
        .await
    }
}

impl<'a> IntoFuture for CheckIn<'a> {
    type Output = laravel::Result<Ticket>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.run())
    }
}

/// Issue `order`'s tickets in the caller's transaction, once: each has its place in the order,
/// which is unique, so issuing again adds none, and its seat, in seat order, those of each part
/// of a bundle's hold in turn. Records [`TicketIssued`] for each new one, and when the order's
/// tickets were issued, so [`unissued`] needn't count them. The order's row is locked and read
/// first, and an order refunded or cancelled since it was paid is refused with
/// [`Error::OrderNotPaid`], as its stock is back on sale.
pub(crate) async fn issue(order: &Order) -> laravel::Result<Vec<Ticket>> {
    let order = &crate::models::order::paid(order.id, "issued").await?;
    let parts = HoldRecord::find_or_fail(order.hold_id)
        .await?
        .parts()
        .await?;
    // Read under the order's lock, so the numbers it has are all it has...
    let had: Vec<i64> = latest(db::table(TICKETS).filter(col("order_id").eq(order.id)))?
        .pluck("number")
        .await?;
    let now = clock::now()?;
    let mut rows = Vec::new();
    let mut issued = Vec::new();
    let mut number = 0;
    for part in &parts {
        let seats = seats::sold(part.id).await?;
        let evenly = crate::money::shares(
            part.subtotal,
            &vec![1; usize::try_from(part.quantity).unwrap_or(0)],
        );
        // A bundle's tickets are numbered by bundle, as many of the part's in each as it has...
        let each = part
            .bundle_quantity
            .map(|bundles| (part.quantity / bundles.max(1)).max(1));
        for nth in 0..part.quantity {
            number += 1;
            if had.contains(&number) {
                continue;
            }
            let index = usize::try_from(nth).ok();
            let seat = index.and_then(|index| seats.get(index));
            // A seat's own price, but in a bundle, each its share of what the part cost...
            let price = seat
                .filter(|_| part.bundle_id.is_none())
                .and_then(|seat| seat.held_price)
                .or_else(|| {
                    index
                        .and_then(|index| evenly.get(index))
                        .map(|share| share.amount)
                })
                .unwrap_or(0);
            rows.push(values! {
                order_id: order.id,
                event_id: order.event_id,
                ticket_type_id: part.ticket_type_id,
                user_id: order.user_id,
                number: number,
                seat_id: seat.map(|seat| seat.seat_id),
                seat_label: seat.map(|seat| seat.label.clone()),
                price_amount: price,
                price_currency: &order.subtotal.currency,
                bundle_number: each.map(|each| nth / each + 1),
                code: laravel::str::random(32),
                status: TicketStatus::Valid,
                created_at: now.clone(),
                updated_at: now.clone(),
            });
            issued.push(number);
        }
    }
    for chunk in rows.chunks(500) {
        db::table(TICKETS).insert_or_ignore(chunk.to_vec()).await?;
    }
    db::table(crate::models::order::ORDERS)
        .filter(col("id").eq(order.id) & col("issued_at").is_null())
        .update(values! { issued_at: now })
        .await?;
    let tickets = order.tickets().order_by(Ticket::number).get().await?;
    let events: Vec<TicketIssued> = (tickets.iter())
        .filter(|ticket| issued.contains(&ticket.number))
        .map(|ticket| TicketIssued {
            id: outbox::id(),
            ticket_id: ticket.id,
            order_id: order.id,
            ticket_type_id: ticket.ticket_type_id,
            user_id: ticket.user_id,
        })
        .collect();
    if !events.is_empty() {
        outbox::record_all(&events).await?;
    }
    Ok(tickets)
}

/// The paid orders whose tickets weren't issued, such as after a crash between
/// [`Hold::pay`](crate::Hold::pay) and [`Hold::issue`](crate::Hold::issue): found by the index on
/// `(status, issued_at, id)`, as a count of every paid order's tickets read them all. It's ordered
/// as the index is: by `id` alone, PostgreSQL walks the primary key, expecting such an order among
/// the first, and reads every order when there's none.
pub(crate) async fn unissued(limit: u64) -> laravel::Result<Vec<i64>> {
    db::table(crate::models::order::ORDERS)
        .filter(col("status").eq(crate::OrderStatus::Paid) & col("issued_at").is_null())
        .order_by("issued_at")
        .order_by("id")
        .limit(limit)
        .pluck("id")
        .await
}
