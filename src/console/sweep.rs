use laravel::console::{Console, clap};

use crate::Tickets;

/// Expire holds whose time is up, and retry failed webhooks, refunds and ticket issues.
#[derive(clap::Parser)]
#[command(name = "ticketing:sweep")]
pub struct SweepCommand;

#[laravel::console::command]
impl SweepCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let sweep = Tickets::sweep().await?;
        console.success(format!(
            "Expired {} holds, handled {} webhooks, sent {} refunds, issued tickets for {} orders.",
            sweep.expired_holds, sweep.webhooks, sweep.refunds, sweep.reissued
        ));
        if sweep.failed > 0 {
            console.warn(format!(
                "{} failed and are left for the next sweep; the log says why.",
                sweep.failed
            ));
        }
        Ok(())
    }
}
