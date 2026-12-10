//! The optional single writer per ticket type, which `TICKETING_BATCH_HOLDS` turns on. Each
//! server funnels its holds of a ticket type through one task, which writes the holds waiting for
//! it in one transaction, each in a savepoint of its own. The ticket type's row is locked once
//! and committed once per batch instead of once per hold, so a rush waits less on that row.
//!
//! It's a speed-up only: every hold still runs the same conditional updates, so the database
//! enforces every limit, across servers, whether it's on or off.

use std::collections::HashMap;
use std::sync::Mutex;

use laravel::db;
use tokio::sync::{mpsc, oneshot};

use crate::models::hold::{self, HoldRecord, Spec};

/// The most holds one transaction writes.
const BATCH: usize = 64;

type Reply = oneshot::Sender<laravel::Result<HoldRecord>>;

/// The server's writers, one per ticket type, each started on the first hold of its ticket type.
#[derive(Default)]
pub(crate) struct Batcher {
    lanes: Mutex<HashMap<i64, mpsc::UnboundedSender<(Spec, Reply)>>>,
}

/// Make the hold through this server's writer for its ticket type.
pub(crate) async fn hold(spec: Spec) -> laravel::Result<HoldRecord> {
    let batcher = laravel::resolve::<Batcher>().await?;
    let (reply, answer) = oneshot::channel();
    let mut request = (spec, reply);
    // A writer whose runtime ended is replaced...
    for _ in 0..2 {
        let lane = batcher.lane(request.0.ticket_type.id);
        match lane.send(request) {
            Ok(()) => {
                return answer.await.unwrap_or_else(|_| {
                    Err(laravel::Error::msg(
                        "the hold batcher stopped before it answered; hold again",
                    ))
                });
            }
            Err(mpsc::error::SendError(returned)) => {
                batcher.forget(returned.0.ticket_type.id);
                request = returned;
            }
        }
    }
    Err(laravel::Error::msg(
        "the hold batcher couldn't start; hold again",
    ))
}

impl Batcher {
    fn lane(&self, ticket_type: i64) -> mpsc::UnboundedSender<(Spec, Reply)> {
        let mut lanes = self
            .lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lanes
            .entry(ticket_type)
            .or_insert_with(|| {
                let (sender, receiver) = mpsc::unbounded_channel();
                drop(laravel::task::spawn(write(receiver)));
                sender
            })
            .clone()
    }

    fn forget(&self, ticket_type: i64) {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&ticket_type);
    }
}

/// The writer: take whatever holds are waiting, up to a batch, and write them together.
async fn write(mut receiver: mpsc::UnboundedReceiver<(Spec, Reply)>) {
    let mut batch = Vec::with_capacity(BATCH);
    while receiver.recv_many(&mut batch, BATCH).await > 0 {
        let (specs, replies): (Vec<Spec>, Vec<Reply>) = batch.drain(..).unzip();
        let written = db::transaction_with_attempts(5, async |_| {
            let mut results = Vec::with_capacity(specs.len());
            for spec in &specs {
                match db::transaction(async |_| hold::reserve(spec).await).await {
                    // A refusal stays this hold's; a database error fails the batch, to retry...
                    Err(error) if crate::Error::from_laravel(&error).is_none() => {
                        return Err(error);
                    }
                    result => results.push(result),
                }
            }
            Ok(results)
        })
        .await;
        match written {
            Ok(results) => {
                for (reply, result) in replies.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
            Err(error) => {
                let message = error.to_string();
                for reply in replies {
                    let _ = reply.send(Err(laravel::Error::msg(message.clone())));
                }
            }
        }
    }
}
