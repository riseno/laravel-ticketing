use laravel::errors::Status;
use laravel::time::Timestamp;

use crate::Money;

/// Why a ticketing call was refused. Each message says what to do next.
///
/// `?` turns it into `laravel::Error`, with the status each variant names. [`TicketingError`]
/// checks which it is, and [`Error::from_laravel`] gets it back to match on its fields:
///
/// ```no_run
/// use laravel_ticketing::prelude::*;
///
/// # async fn example(ga: TicketType) -> laravel::Result<()> {
/// match Tickets::hold(&ga, 2).await {
///     Ok(hold) => { /* check out */ }
///     Err(error) if error.is_sold_out() => { /* offer the waitlist */ }
///     Err(error) => match Error::from_laravel(&error) {
///         Some(Error::OrderLimitExceeded { max, .. }) => { /* hold `max` */ }
///         _ => return Err(error),
///     },
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Status)]
#[non_exhaustive]
pub enum Error {
    /// Fewer are left than the hold asked for.
    #[error(
        "only {available} of {ticket_type} left, and {requested} were asked for; hold fewer, or join the waitlist with `ticket_type.waitlist().join(&user)`"
    )]
    #[status(409)]
    SoldOut {
        ticket_type: String,
        requested: i64,
        available: i64,
    },
    /// The ticket type has price tiers and none is on sale now.
    #[error("{ticket_type} isn't on sale now; its price tiers say when it is")]
    #[status(409)]
    NotOnSale { ticket_type: String },
    /// A hold must be for at least one ticket.
    #[error("a hold needs at least one ticket, not {quantity}")]
    #[status(422)]
    InvalidQuantity { quantity: i64 },
    /// The hold asks for more than one order may have.
    #[error("{ticket_type} allows {max} per order; hold {max} or fewer")]
    #[status(422)]
    OrderLimitExceeded { ticket_type: String, max: i64 },
    /// The user already holds or bought as many as they may.
    #[error(
        "{ticket_type} allows {max} per person, and this user already holds or bought {already}"
    )]
    #[status(422)]
    UserLimitExceeded {
        ticket_type: String,
        max: i64,
        already: i64,
    },
    /// The user already holds or bought as many of the event's tickets as they may.
    #[error(
        "{event} allows {max} tickets per person, of any type, and this user already holds or bought {already}"
    )]
    #[status(422)]
    EventLimitExceeded {
        event: String,
        max: i64,
        already: i64,
    },
    /// The hold ran out before checkout. Its tickets went back on sale.
    #[error("hold {hold} expired; hold the tickets again")]
    #[status(410)]
    HoldExpired { hold: i64 },
    /// The hold was released, or already paid for.
    #[error("hold {hold} is {status}, so it can't be checked out; hold the tickets again")]
    #[status(409)]
    HoldClosed { hold: i64, status: String },
    /// No promo code of this event has the code.
    #[error("there's no promo code `{code}` for this event; check the spelling")]
    #[status(422)]
    PromoCodeNotFound { code: String },
    /// Every use of the code has been taken.
    #[error("promo code `{code}` has been used {max_uses} times, its limit; check out without it")]
    #[status(422)]
    PromoCodeUsedUp { code: String, max_uses: i64 },
    /// The code's expiry has passed.
    #[error("promo code `{code}` has expired; check out without it")]
    #[status(422)]
    PromoCodeExpired { code: String },
    /// The same idempotency key came with another hold.
    #[error(
        "idempotency key `{key}` was used to check out another hold; use a new key for each hold"
    )]
    #[status(422)]
    IdempotencyKeyReused { key: String },
    /// The ticket was scanned before.
    #[error("this ticket was checked in at {at}{}; send the holder to the box office", gate.as_ref().map(|gate| format!(" at gate {gate}")).unwrap_or_default())]
    #[status(409)]
    AlreadyCheckedIn { at: Timestamp, gate: Option<String> },
    /// The payload isn't a ticket's: forged, mistyped, or from before a transfer.
    #[error(
        "this code isn't a valid ticket: it was forged, misread, or replaced by a transfer; scan it again or check the holder's latest ticket"
    )]
    #[status(422)]
    InvalidTicket,
    /// The ticket was refunded or cancelled.
    #[error("ticket {ticket} was {status}, so it doesn't admit anyone")]
    #[status(409)]
    TicketVoid { ticket: i64, status: String },
    /// The ticket is for another event than the gate's.
    #[error("ticket {ticket} is for another event; direct the holder to the right entrance")]
    #[status(409)]
    WrongEvent { ticket: i64 },
    /// The ticket changed hands since it was loaded.
    #[error("ticket {ticket} no longer belongs to this holder; load it again")]
    #[status(409)]
    NotTheHolder { ticket: i64 },
    /// The order isn't paid, so there's nothing to refund or cancel.
    #[error("order {order} is {status}, so it can't be {action}")]
    #[status(409)]
    OrderNotPaid {
        order: i64,
        status: String,
        action: &'static str,
    },
    /// A ticket of the order was used at the door, so it can't be refunded or cancelled.
    #[error(
        "order {order} has a ticket that was checked in, so it can't be {action}; leave it out with `order.refund().tickets(..)`, or refund it in Stripe's dashboard if you must"
    )]
    #[status(409)]
    TicketsUsed { order: i64, action: &'static str },
    /// The refund asks for more than the order has left to refund.
    #[error(
        "order {order} has {refundable} left to refund, and {requested} was asked for; refund {refundable} or less"
    )]
    #[status(422)]
    RefundTooLarge {
        order: i64,
        requested: Money,
        refundable: Money,
    },
    /// The refund names nothing to refund, or something that isn't the order's.
    #[error("order {order} can't be refunded like that: {message}")]
    #[status(422)]
    InvalidRefund { order: i64, message: String },
    /// Another buyer holds or bought one of the seats.
    #[error(
        "{} already held or bought by someone else; choose other seats, or hold the best left with `Tickets::hold(&ticket_type, n)`", seats.join(" and ")
    )]
    #[status(409)]
    SeatTaken { seats: Vec<String> },
    /// The seat isn't one the ticket type sells for its event.
    #[error("seat {seat} isn't on sale as {ticket_type}; choose a seat from the event's seat map")]
    #[status(422)]
    SeatNotForSale { ticket_type: String, seat: i64 },
    /// No block of that many seats side by side is left.
    #[error(
        "no {requested} seats side by side{} are left in {ticket_type}; hold fewer, or choose seats from the seat map with `Tickets::hold_seats`", if *accessible { " with an accessible seat" } else { "" }
    )]
    #[status(409)]
    NoSeatsTogether {
        ticket_type: String,
        requested: i64,
        accessible: bool,
    },
    /// The seat is kept for someone who needs an accessible seat.
    #[error(
        "{seat} is kept for someone who needs an accessible seat; hold it with `.accessible()` if they do, or choose another"
    )]
    #[status(422)]
    AccessibleSeat { seat: String },
    /// The seat is for the companion of someone in an accessible seat.
    #[error(
        "{seat} is for the companion of someone in an accessible seat; hold it with the accessible seat beside it, or choose another"
    )]
    #[status(422)]
    CompanionSeat { seat: String },
    /// Seats can't be laid out or put on sale like that.
    #[error("the seats can't be set up like that: {message}")]
    #[status(422)]
    InvalidSeats { message: String },
    /// The event has no waiting room to join.
    #[error("{event} has no waiting room; hold its tickets without joining one")]
    #[status(404)]
    NoWaitingRoom { event: String },
    /// The event sells through a waiting room, and the hold, or the waitlist join, has no
    /// admission token.
    #[error(
        "{event} sells through a waiting room; join it with `event.waiting_room().join(&user)`, and once they're let in, hold or join the waitlist with their `.admission(&token)`"
    )]
    #[status(403)]
    AdmissionRequired { event: String },
    /// The admission token isn't one this hold may use.
    #[error("this admission token can't be used: {message}")]
    #[status(403)]
    InvalidAdmission { message: String },
    /// The buyer's time to hold ran out.
    #[error(
        "this admission ran out at {expired_at}; join the waiting room again, at the back of the line"
    )]
    #[status(410)]
    AdmissionExpired { expired_at: Timestamp },
    /// The admission's holds already have as many tickets as it allows.
    #[error(
        "this admission allows {quantity} tickets, and its holds have {used}; hold no more than {}, or release a hold", (quantity - used).max(0)
    )]
    #[status(422)]
    AdmissionUsedUp { quantity: i64, used: i64 },
    /// A waiting room can't be set up like that.
    #[error("the waiting room can't be set up like that: {message}")]
    #[status(422)]
    InvalidWaitingRoom { message: String },
    /// A bundle can't be set up, or held, like that.
    #[error("{bundle} can't be set up or held like that: {message}")]
    #[status(422)]
    InvalidBundle { bundle: String, message: String },
    /// The payment gateway refused a call or couldn't be reached. Its message is kept.
    #[error("the payment gateway failed: {0}; the sweeper retries what it can")]
    #[status(502)]
    Gateway(String),
    /// A webhook's signature doesn't match its body.
    #[error("the webhook's signature doesn't match: {0}; check STRIPE_WEBHOOK_SECRET")]
    #[status(400)]
    InvalidSignature(String),
    /// A setting is missing.
    #[error("{0}")]
    NotConfigured(&'static str),
}

impl Error {
    /// The ticketing error inside a `laravel::Error`, when it is one.
    ///
    /// ```
    /// use laravel_ticketing::Error;
    ///
    /// let error: laravel::Error = Error::InvalidTicket.into();
    /// assert_eq!(Error::from_laravel(&error), Some(Error::InvalidTicket));
    /// ```
    #[must_use]
    pub fn from_laravel(error: &laravel::Error) -> Option<Self> {
        error.downcast_ref::<Self>().cloned()
    }
}

/// The checks of [`TicketingError`], one per variant, each with its doc comment and example.
macro_rules! checks {
    ($($method:ident => $variant:ident,)*) => {
        /// Checks on a `laravel::Error` for each ticketing refusal, so the common case needs no
        /// `match`: `error.is_sold_out()`. It's in the prelude. [`Error::from_laravel`] gets the
        /// refusal back, to match on its fields.
        ///
        /// ```no_run
        /// use laravel_ticketing::prelude::*;
        ///
        /// # async fn example(ga: TicketType, user: impl HasTickets) -> laravel::Result<()> {
        /// match Tickets::hold(&ga, 2).for_user(&user).await {
        ///     Err(error) if error.is_sold_out() => { /* offer the waitlist */ }
        ///     Err(error) if error.is_user_limit_exceeded() || error.is_event_limit_exceeded() => {
        ///         /* say how many they have */
        ///     }
        ///     result => { /* ... */ }
        /// }
        /// # Ok(()) }
        /// ```
        pub trait TicketingError {
            $(
                #[doc = concat!("Whether this is [`Error::", stringify!($variant), "`].")]
                ///
                /// ```
                /// use laravel_ticketing::prelude::*;
                ///
                #[doc = concat!("fn refused(error: &laravel::Error) -> bool {\n    error.", stringify!($method), "()\n}")]
                /// ```
                fn $method(&self) -> bool;
            )*
        }

        impl TicketingError for laravel::Error {
            $(
                fn $method(&self) -> bool {
                    matches!(self.downcast_ref(), Some(Error::$variant { .. }))
                }
            )*
        }
    };
}

checks! {
    is_sold_out => SoldOut,
    is_not_on_sale => NotOnSale,
    is_invalid_quantity => InvalidQuantity,
    is_order_limit_exceeded => OrderLimitExceeded,
    is_user_limit_exceeded => UserLimitExceeded,
    is_event_limit_exceeded => EventLimitExceeded,
    is_hold_expired => HoldExpired,
    is_hold_closed => HoldClosed,
    is_promo_code_not_found => PromoCodeNotFound,
    is_promo_code_used_up => PromoCodeUsedUp,
    is_promo_code_expired => PromoCodeExpired,
    is_idempotency_key_reused => IdempotencyKeyReused,
    is_already_checked_in => AlreadyCheckedIn,
    is_invalid_ticket => InvalidTicket,
    is_ticket_void => TicketVoid,
    is_wrong_event => WrongEvent,
    is_not_the_holder => NotTheHolder,
    is_order_not_paid => OrderNotPaid,
    is_tickets_used => TicketsUsed,
    is_refund_too_large => RefundTooLarge,
    is_invalid_refund => InvalidRefund,
    is_seat_taken => SeatTaken,
    is_seat_not_for_sale => SeatNotForSale,
    is_no_seats_together => NoSeatsTogether,
    is_accessible_seat => AccessibleSeat,
    is_companion_seat => CompanionSeat,
    is_invalid_seats => InvalidSeats,
    is_no_waiting_room => NoWaitingRoom,
    is_admission_required => AdmissionRequired,
    is_invalid_admission => InvalidAdmission,
    is_admission_expired => AdmissionExpired,
    is_admission_used_up => AdmissionUsedUp,
    is_invalid_waiting_room => InvalidWaitingRoom,
    is_invalid_bundle => InvalidBundle,
    is_gateway => Gateway,
    is_invalid_signature => InvalidSignature,
    is_not_configured => NotConfigured,
}
