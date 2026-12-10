use laravel::errors::Status;
use laravel::time::Timestamp;

/// Why a ticketing call was refused. Each message says what to do next.
///
/// `?` turns it into `laravel::Error`, with the status each variant names, and
/// [`Error::from_laravel`] gets it back:
///
/// ```no_run
/// use laravel_ticketing::{Error, Tickets, TicketType};
///
/// # async fn example(ga: TicketType) -> laravel::Result<()> {
/// match Tickets::hold(&ga, 2).await {
///     Ok(hold) => { /* check out */ }
///     Err(error) if matches!(Error::from_laravel(&error), Some(Error::SoldOut { .. })) => {
///         /* offer the waitlist */
///     }
///     Err(error) => return Err(error),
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
        "order {order} has a ticket that was checked in, so it can't be {action}; refund it in Stripe's dashboard if you must"
    )]
    #[status(409)]
    TicketsUsed { order: i64, action: &'static str },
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
