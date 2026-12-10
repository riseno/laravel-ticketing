use std::fmt;

use laravel::config::Section;
use laravel::time::ExactDuration;

/// Stripe's keys and the webhook's route, read from the environment. The `Debug` output never
/// includes a secret.
///
/// ```no_run
/// use laravel_ticketing::StripeConfig;
///
/// let webhook = laravel::config().section::<StripeConfig>().webhook_path.clone();
/// ```
#[derive(Clone, Section)]
#[non_exhaustive]
pub struct StripeConfig {
    /// The secret key, `sk_test_...` in test mode, read from `STRIPE_SECRET`. Without it, the
    /// application uses [`FakeGateway`](crate::FakeGateway).
    #[env("STRIPE_SECRET")]
    pub secret: Option<String>,
    /// The webhook endpoint's signing secret, `whsec_...`, read from `STRIPE_WEBHOOK_SECRET`.
    #[env("STRIPE_WEBHOOK_SECRET")]
    pub webhook_secret: Option<String>,
    /// The path Stripe posts webhooks to, read from `STRIPE_WEBHOOK_PATH`.
    #[env("STRIPE_WEBHOOK_PATH", default = "/stripe/webhook")]
    pub webhook_path: String,
    /// How old a webhook's signature may be, read in seconds from `STRIPE_WEBHOOK_TOLERANCE`.
    #[env("STRIPE_WEBHOOK_TOLERANCE", seconds, default = 300)]
    pub webhook_tolerance: ExactDuration,
    /// Stripe's API, read from `STRIPE_API_BASE`, for a mock server.
    #[env("STRIPE_API_BASE", default = "https://api.stripe.com")]
    pub api_base: String,
    /// The application's own name on a Stripe account it shares with others, read from
    /// `STRIPE_PREFIX`, such as `shop`: it starts every idempotency key the package sends, as
    /// `shop-ticketing-order-7-checkout`, and the package's sessions, payments and refunds carry
    /// it as `metadata[ticketing_prefix]`, so the webhook route ignores the others' events. Without
    /// it, the keys are `ticketing-order-7-checkout` and the like, and nothing is tagged.
    #[env("STRIPE_PREFIX")]
    pub prefix: Option<String>,
}

impl StripeConfig {
    /// The prefix, unless it's unset or empty.
    pub(crate) fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref().filter(|prefix| !prefix.is_empty())
    }
}

impl fmt::Debug for StripeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeConfig")
            .field("secret", &self.secret.as_ref().map(|_| "[redacted]"))
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[redacted]"),
            )
            .field("webhook_path", &self.webhook_path)
            .field("webhook_tolerance", &self.webhook_tolerance)
            .field("api_base", &self.api_base)
            .field("prefix", &self.prefix)
            .finish()
    }
}
