use std::time::Instant;

use laravel::console::{Console, clap};
use laravel::prelude::*;

use crate::services::tickets;
use crate::{Error, Event, Money, TicketType};

/// Race buyers for a new event's tickets, report holds tried and held per second, and check none
/// were oversold. It writes to the database it runs on, then deletes its event.
#[derive(clap::Parser)]
#[command(name = "ticketing:bench")]
pub struct BenchCommand {
    /// How many tickets there are.
    #[arg(long, default_value_t = 1000)]
    tickets: i64,
    /// How many holds of one ticket to try.
    #[arg(long, default_value_t = 2000)]
    buyers: usize,
    /// How many holds run at once.
    #[arg(long, default_value_t = 50)]
    concurrency: usize,
    /// Run in production too.
    #[arg(long)]
    force: bool,
}

#[laravel::console::command]
impl BenchCommand {
    async fn handle(self, console: &mut Console) -> laravel::Result<u8> {
        if laravel::config().app.env.is_production() && !self.force {
            console.error(
                "ticketing:bench writes to the database; pass --force to run it in production.",
            );
            return Ok(1);
        }
        let event = Event::create()
            .name(format!("ticketing:bench {}", laravel::str::ulid()))
            .await?;
        let ticket_type = event
            .ticket_types()
            .create()
            .name("Bench")
            .capacity(self.tickets)
            .price(Money::of("1.00", "USD")?)
            .await?;
        let report = bench(&ticket_type, self.buyers, self.concurrency).await?;
        let consistent = tickets::consistent(&ticket_type).await?;
        // Its holds' events would be published like any others...
        let pattern = format!("%\"ticket_type_id\":{},%", ticket_type.id);
        laravel::db::table("ticketing_outbox")
            .filter(
                laravel::db::col("name").eq("TicketsHeld")
                    & laravel::db::col("payload").like(pattern),
            )
            .delete()
            .await?;
        event.delete().await?;
        console.line(report.to_string());
        match consistent {
            Ok(()) if report.held == self.tickets.min(self.buyers as i64) => {
                console.success("No ticket was oversold.");
                Ok(0)
            }
            Ok(()) => {
                console.error(format!(
                    "{} holds succeeded for {} tickets.",
                    report.held, self.tickets
                ));
                Ok(1)
            }
            Err(problem) => {
                console.error(problem);
                Ok(1)
            }
        }
    }
}

/// What [`bench`] measured.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct BenchReport {
    pub attempts: usize,
    pub held: i64,
    pub sold_out: usize,
    pub failed: usize,
    pub seconds: f64,
}

impl std::fmt::Display for BenchReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Most tries of a rush are sold out, which costs little, so what's held gets its own rate.
        let seconds = self.seconds.max(f64::EPSILON);
        write!(
            f,
            "{} holds tried in {:.2}s: {:.0} tried/s, {} held, {:.0} held/s, {} sold out, {} failed",
            self.attempts,
            self.seconds,
            self.attempts as f64 / seconds,
            self.held,
            self.held as f64 / seconds,
            self.sold_out,
            self.failed
        )
    }
}

/// Try `buyers` holds of one ticket, `concurrency` at a time.
#[doc(hidden)]
pub async fn bench(
    ticket_type: &TicketType,
    buyers: usize,
    concurrency: usize,
) -> laravel::Result<BenchReport> {
    let started = Instant::now();
    let outcomes = laravel::task::map(0..buyers, concurrency.max(1), async |_| {
        Ok::<_, laravel::Error>(match ticket_type.hold(1).expires_in(10.minutes()).await {
            Ok(_hold) => 0,
            Err(error) if matches!(Error::from_laravel(&error), Some(Error::SoldOut { .. })) => 1,
            Err(error) => {
                tracing::warn!(%error, "A bench hold failed");
                2
            }
        })
    })
    .await?;
    Ok(BenchReport {
        attempts: buyers,
        held: outcomes.iter().filter(|outcome| **outcome == 0).count() as i64,
        sold_out: outcomes.iter().filter(|outcome| **outcome == 1).count(),
        failed: outcomes.iter().filter(|outcome| **outcome == 2).count(),
        seconds: started.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_gives_the_holds_held_per_second_beside_those_tried() {
        let report = BenchReport {
            attempts: 10_000,
            held: 2_000,
            sold_out: 8_000,
            failed: 0,
            seconds: 2.0,
        };
        assert_eq!(
            report.to_string(),
            "10000 holds tried in 2.00s: 5000 tried/s, 2000 held, 1000 held/s, 8000 sold out, 0 failed"
        );
    }
}
