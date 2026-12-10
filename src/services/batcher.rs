//! The optional single writer per ticket type, which `TICKETING_BATCH_HOLDS` turns on. Each
//! server funnels its holds of a ticket type through one task, which writes the holds waiting for
//! it in one transaction with [`hold::reserve_all`]: one conditional update takes the stock for
//! the whole batch, the holds and their events are one insert each, and when the stock runs out
//! in the batch, what's left goes to its holds first come, first served. The ticket type's row is
//! locked for one short transaction per batch instead of one per hold, so a rush waits less on it.
//! Holds of a bundle have a writer per bundle, which reads the bundle's ticket types once per
//! batch, with one stock update per ticket type per batch. The buyers' counts against their limits
//! and admissions are read once per batch, shared out in memory, and written in a statement per
//! table.
//!
//! It's a speed-up only: a hold made without it is a batch of one, through the same function, so
//! the database enforces every limit, across servers, whether it's on or off.

use std::collections::HashMap;
use std::sync::Mutex;

use laravel::db;
use tokio::sync::{mpsc, oneshot};

use crate::database::stock::Stock;
use crate::models::hold::{self, HoldRecord, Spec, Unit};

/// The most holds one transaction writes.
const BATCH: usize = 64;

type Reply = oneshot::Sender<laravel::Result<Vec<HoldRecord>>>;

/// A hold, and where its answer goes.
type Request = (Unit, Reply);

/// What a writer writes holds of: the stock a hold's parts take, their ticket types' and pools',
/// or a bundle.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Stock(Vec<Stock>),
    Bundle(i64),
}

/// The server's writers, one per stock a hold takes and per bundle, each started on the first
/// hold of it.
#[derive(Default)]
pub(crate) struct Batcher {
    lanes: Mutex<HashMap<Key, mpsc::UnboundedSender<Request>>>,
}

/// Make the hold, of one ticket type or a bundle, through this server's writer for it, and return
/// its parts.
pub(crate) async fn hold(unit: Unit) -> laravel::Result<Vec<HoldRecord>> {
    let batcher = laravel::resolve::<Batcher>().await?;
    let key = match &unit {
        Unit::Parts(specs) => Key::Stock(
            specs
                .iter()
                .map(|spec| Stock::of(&spec.ticket_type))
                .collect(),
        ),
        Unit::Bundle(bundle, ..) => Key::Bundle(bundle.id),
    };
    let (reply, answer) = oneshot::channel();
    let mut request = (unit, reply);
    // A writer whose runtime ended is replaced...
    for _ in 0..2 {
        match batcher.lane(key.clone()).send(request) {
            Ok(()) => {
                return answer.await.unwrap_or_else(|_| {
                    Err(laravel::Error::msg(
                        "the hold batcher stopped before it answered; hold again",
                    ))
                });
            }
            Err(mpsc::error::SendError(returned)) => {
                batcher.forget(&key);
                request = returned;
            }
        }
    }
    Err(laravel::Error::msg(
        "the hold batcher couldn't start; hold again",
    ))
}

impl Batcher {
    fn lane(&self, key: Key) -> mpsc::UnboundedSender<Request> {
        let mut lanes = self
            .lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        lanes
            .entry(key)
            .or_insert_with(|| {
                let (sender, receiver) = mpsc::unbounded_channel();
                drop(laravel::task::spawn(write(receiver)));
                sender
            })
            .clone()
    }

    fn forget(&self, key: &Key) {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
    }
}

/// The writer: take whatever holds are waiting, up to a batch, and write them together.
async fn write(mut receiver: mpsc::UnboundedReceiver<Request>) {
    let mut batch = Vec::with_capacity(BATCH);
    while receiver.recv_many(&mut batch, BATCH).await > 0 {
        let (asked, replies): (Vec<Unit>, Vec<Reply>) = batch.drain(..).unzip();
        let parts = match hold::parts(asked).await {
            Ok(parts) => parts,
            Err(error) => {
                fail(replies, &error);
                continue;
            }
        };
        // A hold refused before it's made, such as a bundle's part over its limit per order, is
        // answered now...
        let (mut units, mut waiting) = (Vec::new(), Vec::new());
        for (parts, reply) in parts.into_iter().zip(replies) {
            match parts {
                Ok(parts) => {
                    units.push(parts);
                    waiting.push(reply);
                }
                Err(refusal) => {
                    let _ = reply.send(Err(refusal.into()));
                }
            }
        }
        if units.is_empty() {
            continue;
        }
        let units: Vec<&[Spec]> = units.iter().map(Vec::as_slice).collect();
        match db::transaction_with_attempts(5, async |_| hold::reserve_all(&units).await).await {
            Ok(results) => {
                for (reply, result) in waiting.into_iter().zip(results) {
                    let _ = reply.send(result);
                }
            }
            Err(error) => fail(waiting, &error),
        }
    }
}

/// Answer each hold with the batch's error: a refusal of the whole batch, such as `NotOnSale`, is
/// each hold's.
fn fail(replies: Vec<Reply>, error: &laravel::Error) {
    let refusal = crate::Error::from_laravel(error);
    for reply in replies {
        let _ = reply.send(Err(refusal.clone().map_or_else(
            || laravel::Error::msg(error.to_string()),
            laravel::Error::from,
        )));
    }
}
