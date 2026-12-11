//! Ticketing for Laravel Rust, where the business defines what a ticket is.
//!
//! [`Event`]s, [`TicketType`]s, shared [`Pool`]s, [`PriceTier`]s and [`PromoCode`]s are models,
//! created with the framework's builders. [`TicketType::hold`] sets stock aside for a buyer in one
//! conditional update, [`Hold::checkout`] opens a Stripe Checkout Session, Stripe's signed webhook
//! settles the [`Order`] and issues [`Ticket`]s with HMAC-signed QR codes, and
//! [`Event::check_in`] admits each ticket once. [`Venue`]s laid out in [`Section`]s and rows of
//! [`Seat`]s sell reserved seats, chosen from a [`SeatMap`] or picked best first, and [`Bundle`]s
//! sell several ticket types together at a price of their own, held all or none. [`Refund`]s of
//! whole orders, single tickets or some money, transfers, and a [`Waitlist`] that offers returned
//! stock to the next in line complete the flow. A [`WaitingRoom`] holds a rush back: a fair place
//! in line, batches let in at its rate, and signed admission tokens that holds need. Prices are
//! laravel-currency's [`Money`], in ISO 4217's minor units, which Stripe is sent in its own.
//! [`TaxRate`]s, in the prices or added to them, and booking [`Fee`]s price each order at
//! checkout, line by line, and it keeps its [`OrderLine`]s as they were priced. A [`Quote`] is
//! what a checkout would charge, before anything's held.
//!
//! Every guarantee is the database's: conditional updates, unique constraints, and transitions
//! guarded by the status they expect, timed by the database's clock. Any server can serve any
//! request, the sweeper and the outbox's publisher are safe on every server at once, and the
//! domain events are written to an outbox in the transaction that made the change.
//!
//! ```no_run
//! use laravel::prelude::*;
//! use laravel_ticketing::prelude::*;
//!
//! # async fn example(user: impl HasTickets, starts: laravel::time::Timestamp) -> laravel::Result<()> {
//! let concert = Event::create().name("Rust Fest").starts_at(starts).await?;
//! let ga = concert
//!     .ticket_types()
//!     .create()
//!     .name("General admission")
//!     .capacity(500)
//!     .price(Money::of("49.00", "USD")?)
//!     .await?;
//! let hold = ga.hold(2).for_user(&user).expires_in(10.minutes()).await?;
//! let checkout = hold.checkout().with_promo("EARLY").await?;
//! // Send the buyer to checkout.url; Stripe's webhook issues the tickets.
//! # Ok(()) }
//! ```

mod config;
mod console;
mod database;
mod error;
mod events;
mod http;
mod models;
mod money;
mod payments;
mod percent;
mod service_provider;
mod services;
pub mod testing;

pub use async_trait::async_trait;
#[cfg(feature = "stripe")]
pub use config::StripeConfig;
pub use config::TicketingConfig;
pub use console::{BenchCommand, PublishCommand, StatsCommand, SweepCommand};
#[doc(hidden)]
pub use console::{BenchReport, bench};
pub use error::{Error, TicketingError};
pub use events::{
    HoldExpired, HoldReleased, Inbox, OrderCancelled, OrderPaid, OrderRefunded, Outbox,
    RefundFailed, RefundIssued, TicketCheckedIn, TicketIssued, TicketTransferred, TicketingEvent,
    TicketsHeld, WaitingRoomAdmitted, WaitlistOffered,
};
#[cfg(feature = "stripe")]
pub use http::stripe_webhook;
// Money is laravel-currency's, so an application needs no other dependency to price tickets.
pub use laravel_currency::{Currency, Money, Rounding};
pub use models::{
    AddRow, AddSeats, AddToBundle, Bundle, BundleItem, CheckIn, Event, EventSeat, Fee, FeeCreate,
    HasTickets, Hold, HoldRecord, HoldRequest, HoldStatus, LineKind, Order, OrderLine, OrderStatus,
    Paid, Pool, PriceTier, PromoCode, PromoCodeCreate, Refund, RefundRequest, RefundStatus, Seat,
    SeatStatus, Section, TaxRate, Ticket, TicketStatus, TicketType, Unpaid, UserKey, Venue,
    WaitlistEntry, WaitlistStatus,
};
pub use money::{AmountOff, FeeAmount};
pub use payments::{
    CheckoutRequest, FakeGateway, FakeRefund, FakeSession, GatewaySession, Payment, PaymentEvent,
    PaymentGateway, Received, Webhook, Webhooks,
};
#[cfg(feature = "stripe")]
pub use payments::{
    Stripe, is_for as stripe_event_is_for, parse as parse_stripe_event,
    sign as sign_stripe_webhook, verify as verify_stripe_signature,
};
pub use percent::Percent;
pub use service_provider::TicketingServiceProvider;
#[doc(hidden)]
pub use services::tickets::consistent;
pub use services::{
    Admission, Checkout, CheckoutSession, CreateWaitingRoom, JoinWaitlist, MapRow, MapSeat,
    MapSection, Quote, QuoteRequest, SeatMap, Stats, Sweep, Tickets, WaitingRoom, Waitlist,
};

/// The types most code needs, in one import.
///
/// ```
/// use laravel_ticketing::prelude::*;
/// ```
pub mod prelude {
    pub use crate::{
        Admission, Bundle, Error, Event, Fee, HasTickets, Hold, Money, Order, Pool, PriceTier,
        PromoCode, Refund, Seat, Section, TaxRate, Ticket, TicketType, TicketingError, Tickets,
        Venue,
    };
}
