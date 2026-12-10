use laravel::config::Section;
use laravel::time::ExactDuration;

/// Stripe's keys and the webhook's route, read from the environment.
///
/// ```no_run
/// use laravel_ticketing::StripeConfig;
///
/// let webhook = laravel::config().section::<StripeConfig>().webhook_path.clone();
/// ```
#[derive(Debug, Clone, Section)]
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
}
