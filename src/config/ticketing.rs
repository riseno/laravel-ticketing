use std::fmt;

use laravel::config::Section;
use laravel::time::ExactDuration;

/// How ticketing behaves, read from the environment. Every server must read the same values,
/// above all the key that signs QR codes. The `Debug` output never includes the key.
///
/// ```no_run
/// use laravel_ticketing::TicketingConfig;
///
/// let hold_for = laravel::config().section::<TicketingConfig>().hold_for;
/// ```
#[derive(Clone, Section)]
#[non_exhaustive]
pub struct TicketingConfig {
    /// How long a hold lasts when it doesn't say, read in minutes from `TICKETING_HOLD_MINUTES`.
    #[env("TICKETING_HOLD_MINUTES", minutes, default = 10)]
    pub hold_for: ExactDuration,
    /// How long a waitlist offer's hold lasts, read in minutes from
    /// `TICKETING_WAITLIST_HOLD_MINUTES`.
    #[env("TICKETING_WAITLIST_HOLD_MINUTES", minutes, default = 15)]
    pub waitlist_hold_for: ExactDuration,
    /// Whether each server funnels its holds of a ticket type through one task that writes them
    /// in batches, one stock update per batch, read from `TICKETING_BATCH_HOLDS`. It cuts the time
    /// a rush waits on the ticket type's row; the database enforces every limit either way. A hold
    /// made inside the app's own transaction is made in it, not batched.
    #[env("TICKETING_BATCH_HOLDS", default = false)]
    pub batch_holds: bool,
    /// The key that signs QR codes, read from `TICKETING_QR_KEY`. Without it, the key comes from
    /// `APP_KEY`.
    #[env("TICKETING_QR_KEY")]
    pub qr_key: Option<String>,
    /// Where Stripe sends a buyer after paying, read from `TICKETING_SUCCESS_URL`. Without it,
    /// `APP_URL` followed by `/tickets`.
    #[env("TICKETING_SUCCESS_URL")]
    pub success_url: Option<String>,
    /// Where Stripe sends a buyer who leaves checkout, read from `TICKETING_CANCEL_URL`. Without
    /// it, `APP_URL`.
    #[env("TICKETING_CANCEL_URL")]
    pub cancel_url: Option<String>,
}

impl fmt::Debug for TicketingConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TicketingConfig")
            .field("hold_for", &self.hold_for)
            .field("waitlist_hold_for", &self.waitlist_hold_for)
            .field("batch_holds", &self.batch_holds)
            .field("qr_key", &self.qr_key.as_ref().map(|_| "[redacted]"))
            .field("success_url", &self.success_url)
            .field("cancel_url", &self.cancel_url)
            .finish()
    }
}
