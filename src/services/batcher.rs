//! The optional single writer per ticket type, which `TICKETING_BATCH_HOLDS` turns on. Each
//! server funnels its holds of a ticket type through one task, which writes the holds waiting for
//! it in one transaction with [`hold::reserve_all`]: one conditional update takes the stock for
//! the whole batch, the holds and their events are one insert each, and when the stock runs out
//! in the batch, what's left goes to its holds first come, first served. The ticket type's row is
//! locked for one short transaction per batch instead of one per hold, so a rush waits less on it.
//! Holds of a bundle have a writer per bundle's ticket types, with one stock update per ticket
//! type per batch.
//!
//! It's a speed-up only: a hold made without it is a batch of one, through the same function, so
//! the database enforces every limit, across servers, whether it's on or off.

use std::collections::HashMap;
use std::sync::Mutex;

use laravel::db;
use tokio::sync::{mpsc, oneshot};

use crate::database::stock::Stock;
use crate::models::hold::{self, HoldRecord, Spec};

/// The most holds one transaction writes.
const BATCH: usize = 64;

type Reply = oneshot::Sender<laravel::Result<Vec<HoldRecord>>>;

/// A hold's parts, one per ticket type, and where its answer goes.
type Request = (Vec<Spec>, Reply);

/// The server's writers, one per stock a hold takes, its ticket types' and pools', each started
/// on the first hold of it.
#[derive(Default)]
pub(crate) struct Batcher {
    lanes: Mutex<HashMap<Vec<Stock>, mpsc::UnboundedSender<Request>>>,
}

/// Make the hold, of one ticket type or a bundle's, through this server's writer for its stock,
/// and return its parts.
pub(crate) async fn hold(unit: Vec<Spec>) -> laravel::Result<Vec<HoldRecord>> {
    let batcher = laravel::resolve::<Batcher>().await?;
    let (reply, answer) = oneshot::channel();
    let mut request = (unit, reply);
    // A writer whose runtime ended is replaced...
    for _ in 0..2 {
        let stock: Vec<Stock> = request
            .0
            .iter()
            .map(|spec| Stock::of(&spec.ticket_type))
            .collect();
        match batcher.lane(stock.clone()).send(request) {
            Ok(()) => {
                return answer.await.unwrap_or_else(|_| {
                    Err(laravel::Error::msg(
                        "the hold batcher stopped before it answered; hold again",
                    ))
                });
            }
            Err(mpsc::error::SendError(returned)) => {
                batcher.forget(&stock);
                request = returned;
            }
        }
    }
    Err(laravel::Error::msg(
        "the hold batcher couldn't start; hold again",
    ))
}

impl Batcher {
    fn lane(&self, stock: Vec<Stock>) -> mpsc::UnboundedSender<Request> {
        let mut lanes = self
            .lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lanes
            .entry(stock)
            .or_insert_with(|| {
                let (sender, receiver) = mpsc::unbounded_channel();
                drop(laravel::task::spawn(write(receiver)));
                sender
            })
            .clone()
    }

    fn forget(&self, stock: &[Stock]) {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(stock);
    }
}

/// The writer: take whatever holds are waiting, up to a batch, and write them together.
async fn write(mut receiver: mpsc::UnboundedReceiver<Request>) {
    let mut batch = Vec::with_capacity(BATCH);
    while receiver.recv_many(&mut batch, BATCH).await > 0 {
        let (units, replies): (Vec<Vec<Spec>>, Vec<Reply>) = batch.drain(..).unzip();
        let units: Vec<&[Spec]> = units.iter().map(Vec::as_slice).collect();
        match db::transaction_with_attempts(5, async |_| hold::reserve_all(&units).await).await {
            Ok(results) => {
                for (reply, result) in replies.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
            // A refusal of the whole batch, such as `NotOnSale`, is each hold's...
            Err(error) => {
                let refusal = crate::Error::from_laravel(&error);
                for reply in replies {
                    let _ = reply.send(Err(refusal.clone().map_or_else(
                        || laravel::Error::msg(error.to_string()),
                        laravel::Error::from,
                    )));
                }
            }
        }
    }
}
