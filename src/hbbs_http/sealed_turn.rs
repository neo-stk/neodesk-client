//! The order of the device's sealed requests.
//!
//! Each has a number (seal_sequence.rs), and the server takes one only when it
//! is above every number it saw before. Two requests on the way at once can
//! arrive the other way round, and the server then turns the earlier one away.
//! So they go one after another: a request takes its number, goes out and has
//! its answer before the next one takes a number.
//!
//! A slow one holds the others up for [`HOLD`] at most. The next then goes
//! ahead, and if the slow one reaches the server after it, it is turned away
//! and its caller sends the content again under a new number.
//!
//! Only one of the audit records stands in line at a time (`one_record`), so
//! a heartbeat waits for one record at most, however many there are.
//!
//! This is the order within one process. One process seals for the device, its
//! server process (sealed_calls.rs). While one takes over from another at a
//! restart or an update there can be two: they never take the same number, but
//! one can overtake the other, with the same outcome as a slow request.

use hbb_common::tokio::{
    self,
    sync::{Mutex, MutexGuard},
};
use std::{future::Future, time::Duration};

/// How long a request keeps the next one waiting.
const HOLD: Duration = Duration::from_secs(5);

/// What waits here: requests, and records before they stand in line with them.
#[derive(Default)]
struct Turns {
    requests: Mutex<()>,
    records: Mutex<()>,
}

lazy_static::lazy_static! {
    static ref TURNS: Turns = Default::default();
}

/// Runs `exchange`, which seals a request, sends it and takes its answer, in
/// its turn.
pub async fn in_turn<F: Future>(exchange: F) -> F::Output {
    TURNS.run(None, HOLD, exchange).await
}

/// [`in_turn`] for an audit record.
pub async fn one_record<F: Future>(exchange: F) -> F::Output {
    let record = TURNS.records.lock().await;
    TURNS.run(Some(record), HOLD, exchange).await
}

impl Turns {
    async fn run<F: Future>(
        &self,
        record: Option<MutexGuard<'_, ()>>,
        hold: Duration,
        exchange: F,
    ) -> F::Output {
        let turn = self.requests.lock().await;
        tokio::pin!(exchange);
        if let Ok(output) = tokio::time::timeout(hold, &mut exchange).await {
            return output;
        }
        drop(turn);
        drop(record);
        exchange.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// Numbers arrive in the order they were taken, whatever each takes on the
    /// way.
    #[tokio::test]
    async fn requests_arrive_in_the_order_of_their_numbers() {
        let turns = Arc::new(Turns::default());
        let next = Arc::new(AtomicU64::new(0));
        let arrived = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for task in 0..20u64 {
            let (turns, next, arrived) = (turns.clone(), next.clone(), arrived.clone());
            tasks.push(tokio::spawn(async move {
                turns
                    .run(None, MS(5_000), async {
                        let number = next.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(MS((20 - task) % 7)).await;
                        arrived.lock().unwrap().push(number);
                    })
                    .await
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(*arrived.lock().unwrap(), (0..20).collect::<Vec<_>>());
    }

    /// With a server that answers nothing and records without end, a heartbeat
    /// still goes out after one record's time. The slow request keeps running.
    #[tokio::test]
    async fn a_slow_request_holds_the_others_up_for_a_moment_only() {
        let turns = Arc::new(Turns::default());
        let done = Arc::new(AtomicU64::new(0));
        for _ in 0..30 {
            let (turns, done) = (turns.clone(), done.clone());
            tokio::spawn(async move {
                let record = turns.records.lock().await;
                turns.run(Some(record), MS(100), tokio::time::sleep(MS(400))).await;
                done.fetch_add(1, Ordering::SeqCst);
            });
        }
        tokio::time::sleep(MS(20)).await;
        let started = std::time::Instant::now();
        turns.run(None, MS(100), async {}).await;
        // Thirty records would take three seconds
        assert!(started.elapsed() < MS(1_000), "{:?}", started.elapsed());
        tokio::time::sleep(MS(1_000)).await;
        assert!(done.load(Ordering::SeqCst) > 0, "a slow request was given up");
    }
}
