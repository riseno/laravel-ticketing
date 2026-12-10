use laravel::console::{Console, clap};

use crate::Outbox;

/// Publish the domain events waiting in the outbox. A tick does it every second on every server
/// and queue worker.
#[derive(clap::Parser)]
#[command(name = "ticketing:outbox:publish")]
pub struct PublishCommand;

#[laravel::console::command]
impl PublishCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let published = Outbox::publish().await?;
        console.success(format!("Published {published} events."));
        Ok(())
    }
}
