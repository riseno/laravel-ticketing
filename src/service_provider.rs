use std::sync::Arc;

use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;
use laravel::prelude::*;

use crate::services::batcher::Batcher;
use crate::{FakeGateway, Outbox, PaymentGateway, WaitingRoom, console};

laravel::db::migrations!(pub(crate) fn migrations = "database/migrations");

/// Registers ticketing: the `ticketing_*` migrations, the gateway, the Stripe webhook route, the
/// `ticketing:*` commands, the sweeper every minute, and two ticks every second on every server
/// and queue worker: the outbox's publisher, and the waiting rooms' batches.
///
/// The gateway is the one [`gateway`](Self::gateway) gives, or else Stripe when `STRIPE_SECRET`
/// is set, or else [`FakeGateway`], which the application can resolve to pay its sessions. In
/// production the fake stops the application from starting.
///
/// ```no_run
/// use laravel::Application;
/// use laravel_ticketing::TicketingServiceProvider;
///
/// let app = Application::configure().with_providers(|providers| {
///     providers.add(TicketingServiceProvider::new());
/// });
/// # let _ = app;
/// ```
#[derive(Clone, Default)]
pub struct TicketingServiceProvider {
    gateway: Option<Arc<dyn PaymentGateway>>,
}

impl TicketingServiceProvider {
    /// The provider, with the gateway the environment picks.
    ///
    /// ```
    /// let provider = laravel_ticketing::TicketingServiceProvider::new();
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Use this gateway, such as a [`FakeGateway`] that every instance of a test shares, or a
    /// [`PaymentGateway`] of your own.
    ///
    /// ```
    /// use laravel_ticketing::{FakeGateway, TicketingServiceProvider};
    ///
    /// let gateway = FakeGateway::new();
    /// let provider = TicketingServiceProvider::new().gateway(gateway.clone());
    /// ```
    #[must_use]
    pub fn gateway(mut self, gateway: impl PaymentGateway) -> Self {
        self.gateway = Some(Arc::new(gateway));
        self
    }
}

impl ServiceProvider for TicketingServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        config.discover(env!("CARGO_CRATE_NAME"), env);
    }

    fn register(&self, app: &mut Registrar) {
        app.migrations().add(migrations());
        app.instance(Batcher::default());
        let gateway = self.gateway.clone().unwrap_or_else(|| default_gateway(app));
        app.instance_as::<dyn PaymentGateway>(gateway);
        console::register(app);
        app.schedule().command("ticketing:sweep").every_minute();
        app.ticks()
            .every(1.second(), async || Outbox::publish().await.map(drop))
            .name("ticketing:outbox");
        app.ticks()
            .every(1.second(), async || WaitingRoom::admit().await.map(drop))
            .name("ticketing:waiting-rooms");
        #[cfg(feature = "stripe")]
        {
            let path = app
                .config()
                .section::<crate::StripeConfig>()
                .webhook_path
                .clone();
            app.routing().routes(move |route| {
                route.post(&path, crate::stripe_webhook);
            });
        }
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        let gateway = app.resolve::<dyn PaymentGateway>().await?;
        if app.config().app.env.is_production() && gateway.name() == "fake" {
            return Err(laravel::abort_with(
                500,
                "ticketing is using the fake payment gateway in production: set STRIPE_SECRET, or give TicketingServiceProvider a gateway",
            ));
        }
        Ok(())
    }
}

/// Stripe when `STRIPE_SECRET` is set, or else a fake the application can resolve.
fn default_gateway(app: &mut Registrar) -> Arc<dyn PaymentGateway> {
    #[cfg(feature = "stripe")]
    if let Some(stripe) = crate::Stripe::from_config(app.config().section()) {
        return Arc::new(stripe);
    }
    let fake = FakeGateway::new();
    app.instance(fake.clone());
    Arc::new(fake)
}
