mod bench;
mod publish;
mod stats;
mod sweep;

use laravel::container::Registrar;

pub use bench::{BenchCommand, BenchReport, bench};
pub use publish::PublishCommand;
pub use stats::StatsCommand;
pub use sweep::SweepCommand;

/// Register the `ticketing:*` commands, and run the sweeper every minute on every server that
/// runs the scheduler: it's safe on all of them at once.
pub(crate) fn register(app: &mut Registrar) {
    app.commands()
        .add::<SweepCommand>()
        .add::<StatsCommand>()
        .add::<PublishCommand>()
        .add::<BenchCommand>();
}
