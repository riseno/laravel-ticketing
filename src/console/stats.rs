use laravel::console::{Console, clap};

use crate::{Event, Tickets};

/// Show an event's stock: sold, held and available, check-ins and the waitlist.
#[derive(clap::Parser)]
#[command(name = "ticketing:stats")]
pub struct StatsCommand {
    /// The event's id.
    event: i64,
}

#[laravel::console::command]
impl StatsCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        let event = Event::find_or_fail(self.event).await?;
        console.info(event.name.clone());
        let rows = Tickets::stats(&event).await?;
        console.table(
            [
                "",
                "Capacity",
                "Sold",
                "Held",
                "Available",
                "Holds",
                "Checked in",
                "Waiting",
            ],
            rows.iter().map(|row| {
                [
                    if row.pool {
                        format!("{} (pool)", row.name)
                    } else {
                        row.name.clone()
                    },
                    row.capacity.to_string(),
                    row.sold.to_string(),
                    row.held.to_string(),
                    row.available.to_string(),
                    row.active_holds.to_string(),
                    row.checked_in.to_string(),
                    row.waiting.to_string(),
                ]
            }),
        );
        Ok(())
    }
}
