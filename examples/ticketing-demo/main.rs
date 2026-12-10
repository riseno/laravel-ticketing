//! A small box office on laravel-ticketing, as the README's "Trying it out" runs it: an event page,
//! holding tickets, Stripe Checkout in test mode (the fake without `STRIPE_SECRET`), the webhook,
//! my tickets with QR codes, and a check-in page.
//!
//! It keeps its data in `ticketing-demo.sqlite`, and `tests/demo.rs` walks through it.

mod app;

use std::process::ExitCode;

fn main() -> ExitCode {
    app::configure().run()
}
