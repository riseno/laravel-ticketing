use laravel::errors::Status;
use laravel::time::Timestamp;
use serde::Serialize;
use serde_json::{Value, json};

use crate::Money;

/// Why a ticketing call was refused. Its `Display` is for the developer, and says what to do
/// next in code; [`message`](Self::message) is for the buyer or staff, in plain words, and
/// [`code`](Self::code) names it for a client.
///
/// `?` turns it into `laravel::Error`, with the status each variant names. A request that expects
/// JSON gets `{"message": .., "error": .., ..}`: the plain message, the code, and the refusal's
/// fields, such as `available` for `sold_out`, and the developer's message is logged at `debug`.
/// [`TicketingError`] checks which it is, and [`Error::from_laravel`] gets it back to match on its
/// fields:
///
/// ```no_run
/// use laravel_ticketing::prelude::*;
///
/// # async fn example(ga: TicketType) -> laravel::Result<()> {
/// match ga.hold(2).await {
///     Ok(hold) => { /* check out */ }
///     Err(error) if error.is_sold_out() => { /* offer the waitlist */ }
///     Err(error) => match Error::from_laravel(&error) {
///         Some(Error::OrderLimitExceeded { max, .. }) => { /* hold `max` */ }
///         _ => return Err(error),
///     },
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Status, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Error {
    /// Fewer are left than the hold asked for.
    #[error(
        "only {available} of {ticket_type} left, and {requested} {} asked for; hold fewer, or join the waitlist with `ticket_type.waitlist().join(&user)`", was(*requested)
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
        "{event} allows {} per person, of any type, and this user already holds or bought {already}", tickets(*max)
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
    /// The order was paid for already, at its checkout session or by another payment, so the
    /// hold can't be paid for again.
    #[error(
        "order {order} has been paid for already, at its checkout session or by another payment; take no money for it"
    )]
    #[status(409)]
    PaidElsewhere { order: i64 },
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
    #[error("order {order} {}", not_paid(status, action))]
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
        "{} already held or bought by someone else; choose other seats, or hold the best left with `ticket_type.hold(n)`", seats.join(" and ")
    )]
    #[status(409)]
    SeatTaken { seats: Vec<String> },
    /// The seat isn't one the ticket type sells for its event.
    #[error("seat {seat} isn't on sale as {ticket_type}; choose a seat from the event's seat map")]
    #[status(422)]
    SeatNotForSale { ticket_type: String, seat: i64 },
    /// No block of that many seats side by side is left.
    #[error(
        "no {requested} seats side by side{} are left in {ticket_type}; hold fewer, or choose seats from the seat map with `ticket_type.hold_seats(ids)`", if *accessible { " with an accessible seat" } else { "" }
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
        "{event} sells through a waiting room: the buyer joins it, and once let in, holds or joins the waitlist with the token of their admission"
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
        "this admission allows {}, and its holds have {used}; hold no more than {}, or release a hold", tickets(*quantity), (quantity - used).max(0)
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
    /// A tax rate can't be set up like that.
    #[error("the tax rate {tax_rate} can't be set up like that: {message}")]
    #[status(422)]
    InvalidTaxRate { tax_rate: String, message: String },
    /// A fee can't be charged like that, as it's set up or as a ticket type would be.
    #[error("the fee {fee} can't be charged like that: {message}")]
    #[status(422)]
    InvalidFee { fee: String, message: String },
    /// A promo code can't be used like that, as it's set up or as a ticket type would be.
    #[error("the promo code {code} can't be used like that: {message}")]
    #[status(422)]
    InvalidPromoCode { code: String, message: String },
    /// A ticket type's pool or seats can't change while it has tickets held or sold, as their
    /// stock goes back to the pool and seats it has when they end or are refunded.
    #[error(
        "{ticket_type} has tickets held or sold, so its {change} can't change; change it before it goes on sale, or sell from another ticket type"
    )]
    #[status(409)]
    TicketTypeInUse {
        ticket_type: String,
        change: &'static str,
    },
    /// An event or a ticket type with orders can't be deleted, as their payments, refunds and
    /// tickets are kept.
    #[error(
        "{name} has orders, so it can't be deleted; keep it, as its orders' payments, refunds and tickets are kept"
    )]
    #[status(409)]
    NotDeletable { name: String },
    /// The payment gateway refused a call or couldn't be reached. Its message is kept.
    #[error(
        "the payment gateway failed: {0}; a checkout can be tried again, and the sweeper sends refunds and expiries again"
    )]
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
    /// What to tell the buyer, or staff at the door or the box office, in plain words: no code,
    /// unlike the developer's `Display`. It's the `message` a JSON client gets.
    ///
    /// ```
    /// use laravel_ticketing::Error;
    ///
    /// let sold_out = Error::SoldOut { ticket_type: "VIP".into(), requested: 3, available: 2 };
    /// assert_eq!(sold_out.message(), "Only 2 VIP tickets left.");
    /// assert!(sold_out.to_string().contains("ticket_type.waitlist().join(&user)"));
    /// ```
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::SoldOut {
                ticket_type,
                available: 0,
                ..
            } => format!("{ticket_type} is sold out."),
            Self::SoldOut {
                ticket_type,
                available,
                ..
            } => format!("Only {available} {ticket_type} {} left.", are(*available, "ticket", "tickets")),
            Self::NotOnSale { ticket_type } => format!("{ticket_type} isn't on sale right now."),
            Self::InvalidQuantity { .. } => "Choose at least one ticket.".to_owned(),
            Self::OrderLimitExceeded { ticket_type, max } => {
                format!("You can choose up to {max} {ticket_type} at a time.")
            }
            Self::UserLimitExceeded {
                ticket_type,
                max,
                already,
            } => format!("You can have up to {max} {ticket_type}, and you have {already} already."),
            Self::EventLimitExceeded { event, max, already } => format!(
                "You can have up to {} for {event}, and you have {already} already.",
                tickets(*max)
            ),
            Self::HoldExpired { .. } => {
                "Your tickets were held for you until now, and went back on sale. Choose them again."
                    .to_owned()
            }
            Self::HoldClosed { status, .. } if status == "paid" => {
                "These tickets are paid for already.".to_owned()
            }
            Self::HoldClosed { .. } => {
                "These tickets aren't held for you any more. Choose them again.".to_owned()
            }
            Self::PaidElsewhere { .. } => {
                "These tickets have been paid for already. Take no payment for them.".to_owned()
            }
            Self::PromoCodeNotFound { code } => format!("The code {code} isn't valid for this event."),
            Self::PromoCodeUsedUp { code, .. } => format!("The code {code} has been used up."),
            Self::PromoCodeExpired { code } => format!("The code {code} has expired."),
            Self::IdempotencyKeyReused { .. } => {
                "This checkout was for other tickets. Start a new checkout.".to_owned()
            }
            Self::AlreadyCheckedIn { at, gate } => format!(
                "This ticket was checked in at {at}{}.",
                gate.as_ref().map(|gate| format!(" at gate {gate}")).unwrap_or_default()
            ),
            Self::InvalidTicket => "This isn't a valid ticket.".to_owned(),
            Self::TicketVoid { status, .. } => {
                format!("This ticket was {status}, so it doesn't admit anyone.")
            }
            Self::WrongEvent { .. } => "This ticket is for another event.".to_owned(),
            Self::NotTheHolder { .. } => "This ticket belongs to someone else now.".to_owned(),
            Self::OrderNotPaid { status, action, .. } => {
                format!("This order {}.", not_paid(status, action))
            }
            Self::TicketsUsed { action, .. } => format!(
                "A ticket of this order was used at the door, so the order can't be {action}."
            ),
            Self::RefundTooLarge { refundable, .. } => {
                format!("This order has {refundable} left to refund.")
            }
            Self::InvalidRefund { message, .. } => format!("This refund can't be made: {message}."),
            Self::SeatTaken { seats } => format!(
                "{} {} taken. Choose other seats.",
                seats.join(" and "),
                if seats.len() == 1 { "is" } else { "are" }
            ),
            Self::SeatNotForSale { ticket_type, .. } => {
                format!("That seat isn't on sale as {ticket_type}. Choose a seat from the map.")
            }
            Self::NoSeatsTogether {
                ticket_type,
                requested,
                accessible,
            } => format!(
                "There aren't {requested} seats together{} left in {ticket_type}. Choose fewer, or pick seats from the map.",
                if *accessible { " with an accessible seat" } else { "" }
            ),
            Self::AccessibleSeat { seat } => format!(
                "{seat} is kept for someone who needs an accessible seat. Choose another seat."
            ),
            Self::CompanionSeat { seat } => format!(
                "{seat} is for the companion of someone in an accessible seat. Choose it with the accessible seat beside it, or choose another."
            ),
            Self::InvalidSeats { message } => format!("The seats can't be set up like that: {message}."),
            Self::NoWaitingRoom { event } => format!("{event} has no waiting room."),
            Self::AdmissionRequired { event } => format!(
                "{event} sells through a waiting room. Join it, and you can buy once you're let in."
            ),
            Self::InvalidAdmission { message } => {
                format!("This admission can't be used: {message}.")
            }
            Self::AdmissionExpired { .. } => {
                "Your time to buy ran out. Join the waiting room again.".to_owned()
            }
            Self::AdmissionUsedUp { quantity, used } => format!(
                "Your admission allows {}, and you have {used} already.",
                tickets(*quantity)
            ),
            Self::InvalidWaitingRoom { message } => {
                format!("The waiting room can't be set up like that: {message}.")
            }
            Self::InvalidBundle { bundle, message } => {
                format!("{bundle} can't be set up or held like that: {message}.")
            }
            Self::InvalidTaxRate { tax_rate, message } => {
                format!("The tax rate {tax_rate} can't be set up like that: {message}.")
            }
            Self::InvalidFee { fee, message } => {
                format!("The fee {fee} can't be charged like that: {message}.")
            }
            Self::InvalidPromoCode { code, message } => {
                format!("The promo code {code} can't be used like that: {message}.")
            }
            Self::TicketTypeInUse {
                ticket_type,
                change,
            } => format!("{ticket_type} has tickets held or sold, so its {change} can't change."),
            Self::NotDeletable { name } => format!("{name} has orders, so it can't be deleted."),
            Self::Gateway(_) => {
                "The payment provider couldn't be reached. Try again in a moment.".to_owned()
            }
            Self::InvalidSignature(_) => "The webhook's signature doesn't match.".to_owned(),
            Self::NotConfigured(_) => "Ticketing isn't set up yet.".to_owned(),
        }
    }

    /// The body a JSON client gets: the plain [`message`](Self::message), the
    /// [`code`](Self::code) as `error`, and the refusal's fields but a `message` of its own,
    /// which the plain message says.
    pub(crate) fn body(&self) -> Value {
        let mut body = json!({ "message": self.message(), "error": self.code() });
        if let Ok(Value::Object(tagged)) = serde_json::to_value(self)
            && let Some((_, Value::Object(fields))) = tagged.into_iter().next()
        {
            for (field, value) in fields {
                if field != "message" {
                    body[field] = value;
                }
            }
        }
        body
    }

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
        /// match ga.hold(2).for_user(&user).await {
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

        impl Error {
            /// The refusal's name for a client, as JSON's `error` gives it: its variant in snake
            /// case, as its check has it, such as `sold_out` for [`is_sold_out`](TicketingError::is_sold_out).
            ///
            /// ```
            /// use laravel_ticketing::Error;
            ///
            /// assert_eq!(Error::InvalidTicket.code(), "invalid_ticket");
            /// ```
            #[must_use]
            pub fn code(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => &stringify!($method)[3..],)*
                }
            }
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
    is_paid_elsewhere => PaidElsewhere,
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
    is_invalid_tax_rate => InvalidTaxRate,
    is_invalid_fee => InvalidFee,
    is_invalid_promo_code => InvalidPromoCode,
    is_ticket_type_in_use => TicketTypeInUse,
    is_not_deletable => NotDeletable,
    is_gateway => Gateway,
    is_invalid_signature => InvalidSignature,
    is_not_configured => NotConfigured,
}

/// "was" for one, "were" for more.
const fn was(n: i64) -> &'static str {
    if n == 1 { "was" } else { "were" }
}

/// `singular` for one, `plural` for more.
const fn are(n: i64, singular: &'static str, plural: &'static str) -> &'static str {
    if n == 1 { singular } else { plural }
}

/// "1 ticket", "2 tickets".
fn tickets(n: i64) -> String {
    format!("{n} {}", are(n, "ticket", "tickets"))
}

/// Why an order in `status` can't be `action`, after "order 12 " or "This order ".
fn not_paid(status: &str, action: &str) -> String {
    match status {
        _ if status == action => format!("is {status} already"),
        "refunding" => format!("is being refunded, so it can't be {action}"),
        _ => format!("is {status}, so it can't be {action}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One of each refusal.
    fn every() -> Vec<Error> {
        let at: Timestamp = "2026-12-10T19:30:00Z".parse().unwrap();
        let text = || "it can't".to_owned();
        vec![
            Error::SoldOut {
                ticket_type: "VIP".into(),
                requested: 1,
                available: 0,
            },
            Error::SoldOut {
                ticket_type: "VIP".into(),
                requested: 3,
                available: 1,
            },
            Error::NotOnSale {
                ticket_type: "VIP".into(),
            },
            Error::InvalidQuantity { quantity: 0 },
            Error::OrderLimitExceeded {
                ticket_type: "VIP".into(),
                max: 4,
            },
            Error::UserLimitExceeded {
                ticket_type: "VIP".into(),
                max: 4,
                already: 4,
            },
            Error::EventLimitExceeded {
                event: "Rust Fest".into(),
                max: 1,
                already: 1,
            },
            Error::HoldExpired { hold: 1 },
            Error::HoldClosed {
                hold: 1,
                status: "paid".into(),
            },
            Error::HoldClosed {
                hold: 1,
                status: "released".into(),
            },
            Error::PaidElsewhere { order: 2 },
            Error::PromoCodeNotFound {
                code: "EARLY".into(),
            },
            Error::PromoCodeUsedUp {
                code: "EARLY".into(),
                max_uses: 1,
            },
            Error::PromoCodeExpired {
                code: "EARLY".into(),
            },
            Error::IdempotencyKeyReused { key: "k".into() },
            Error::AlreadyCheckedIn {
                at,
                gate: Some("North".into()),
            },
            Error::InvalidTicket,
            Error::TicketVoid {
                ticket: 1,
                status: "refunded".into(),
            },
            Error::WrongEvent { ticket: 1 },
            Error::NotTheHolder { ticket: 1 },
            Error::OrderNotPaid {
                order: 2,
                status: "refunded".into(),
                action: "refunded",
            },
            Error::OrderNotPaid {
                order: 2,
                status: "refunding".into(),
                action: "cancelled",
            },
            Error::TicketsUsed {
                order: 2,
                action: "refunded",
            },
            Error::RefundTooLarge {
                order: 2,
                requested: Money::of_minor(2, "USD").unwrap(),
                refundable: Money::of_minor(1, "USD").unwrap(),
            },
            Error::InvalidRefund {
                order: 2,
                message: text(),
            },
            Error::SeatTaken {
                seats: vec!["Stalls, row A, seat 1".into()],
            },
            Error::SeatNotForSale {
                ticket_type: "VIP".into(),
                seat: 1,
            },
            Error::NoSeatsTogether {
                ticket_type: "VIP".into(),
                requested: 2,
                accessible: true,
            },
            Error::AccessibleSeat { seat: "A1".into() },
            Error::CompanionSeat { seat: "A2".into() },
            Error::InvalidSeats { message: text() },
            Error::NoWaitingRoom {
                event: "Rust Fest".into(),
            },
            Error::AdmissionRequired {
                event: "Rust Fest".into(),
            },
            Error::InvalidAdmission { message: text() },
            Error::AdmissionExpired { expired_at: at },
            Error::AdmissionUsedUp {
                quantity: 1,
                used: 1,
            },
            Error::InvalidWaitingRoom { message: text() },
            Error::InvalidBundle {
                bundle: "Weekend".into(),
                message: text(),
            },
            Error::InvalidTaxRate {
                tax_rate: "VAT".into(),
                message: text(),
            },
            Error::InvalidFee {
                fee: "Booking fee".into(),
                message: text(),
            },
            Error::InvalidPromoCode {
                code: "EARLY".into(),
                message: text(),
            },
            Error::TicketTypeInUse {
                ticket_type: "VIP".into(),
                change: "pool",
            },
            Error::NotDeletable {
                name: "Rust Fest".into(),
            },
            Error::Gateway("card_declined".into()),
            Error::InvalidSignature("no v1".into()),
            Error::NotConfigured("set APP_KEY"),
        ]
    }

    #[test]
    fn tells_buyers_in_plain_words_and_names_each_refusal() {
        for error in every() {
            let message = error.message();
            assert!(
                !message.contains(['`', '(', '&', ';']) && message.ends_with('.'),
                "{message}"
            );
            assert!(
                error
                    .code()
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_')
            );
            assert!(
                !error.to_string().contains("1 were") && !error.to_string().contains("1 tickets")
            );
        }
        assert_eq!(
            Error::OrderNotPaid {
                order: 2,
                status: "refunded".into(),
                action: "refunded"
            }
            .to_string(),
            "order 2 is refunded already"
        );
    }

    #[test]
    fn gives_json_clients_the_code_and_the_fields() {
        let body = Error::AlreadyCheckedIn {
            at: "2026-12-10T19:30:00Z".parse().unwrap(),
            gate: Some("North".into()),
        }
        .body();
        assert_eq!(body["error"], "already_checked_in");
        assert_eq!(body["gate"], "North");
        assert_eq!(body["at"], "2026-12-10T19:30:00Z");
        assert_eq!(
            body["message"],
            "This ticket was checked in at 2026-12-10T19:30:00Z at gate North."
        );
        let body = Error::InvalidAdmission {
            message: "it's for another event".into(),
        }
        .body();
        assert_eq!(
            body["message"],
            "This admission can't be used: it's for another event."
        );
        assert_eq!(Error::InvalidTicket.body()["error"], "invalid_ticket");
    }
}
