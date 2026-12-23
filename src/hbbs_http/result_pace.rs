//! How results of commands and tasks leave with the heartbeats: as many as
//! fit, and again when the server did not take them.
//!
//! A batch is delivered when the server's sealed answer to its heartbeat
//! opened, and only then. Anything else that comes back (an error page, a
//! refusal, an answer that is not sealed) leaves the results where they are,
//! and they go out again after [`RETRY_AFTER`]. When the server says that the
//! heartbeat was too large the next batch is half as large, down to a single
//! result. One that is too large alone is replaced by a short failure, so it
//! doesn't hold up the ones after it.

use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// The most results of one heartbeat, in bytes of JSON.
pub const FULL: usize = 300_000;

/// How long a batch waits after the server did not take it.
pub const RETRY_AFTER: Duration = Duration::from_secs(15);

/// A batch above this that fails this often for no stated reason gets
/// smaller too: something on the way may drop large requests.
const LARGE: usize = 30_000;
const FAILURES: u32 = 3;

/// What became of a heartbeat with results.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// The sealed answer opened
    Delivered,
    /// HTTP 413
    TooLarge,
    /// The server no longer has the key; the results can go at once
    KeyGone,
    Failed,
}

#[derive(Debug)]
pub struct Pace {
    budget: usize,
    failures: u32,
    hold_until: Option<Instant>,
}

impl Default for Pace {
    fn default() -> Self {
        Self { budget: FULL, failures: 0, hold_until: None }
    }
}

fn size(result: &Value) -> usize {
    result.to_string().len()
}

impl Pace {
    /// How many bytes of results may go now, 0 while a batch waits.
    pub fn budget(&self, now: Instant) -> usize {
        match self.hold_until {
            Some(until) if now < until => 0,
            _ => self.budget,
        }
    }

    /// Takes the first of `waiting` that fit next to `used` bytes, at least
    /// one when nothing else goes.
    pub fn take(&self, waiting: &mut Vec<Value>, used: usize, now: Instant) -> Vec<Value> {
        let budget = self.budget(now);
        if budget == 0 {
            return Vec::new();
        }
        let mut total = used;
        let count = waiting
            .iter()
            .take_while(|result| {
                let first = total == 0;
                total += size(result);
                first || total <= budget
            })
            .count();
        waiting.drain(..count).collect()
    }

    /// What the results of a heartbeat become: nothing after a delivery,
    /// else the ones to send again. `extras` says that the heartbeat had
    /// more than its results and the next one has not (the hourly hardware
    /// report), so that may have been too large.
    pub fn after(&mut self, outcome: Outcome, mut results: Vec<Value>, extras: bool, now: Instant) -> Vec<Value> {
        if outcome == Outcome::Delivered {
            *self = Self::default();
            return Vec::new();
        }
        if results.is_empty() {
            return results;
        }
        self.failures += 1;
        self.hold_until = (outcome != Outcome::KeyGone).then(|| now + RETRY_AFTER);
        let sent: usize = results.iter().map(size).sum();
        let too_large = outcome == Outcome::TooLarge && !extras;
        if too_large && results.len() == 1 {
            results[0] = shortened(&results[0], sent);
        } else if too_large || (sent > LARGE && self.failures % FAILURES == 0) {
            self.budget = (sent / 2).max(1);
        }
        results
    }
}

/// The failure in place of a result the server can't take.
fn shortened(result: &Value, size: usize) -> Value {
    json!({
        "id": result["id"],
        "status": "error",
        "result": {"code": "result_too_large", "size_bytes": size},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(count: i64, bytes: usize) -> Vec<Value> {
        (0..count)
            .map(|id| json!({"id": id, "status": "ok", "result": {"out": "a".repeat(bytes)}}))
            .collect()
    }

    fn ids(results: &[Value]) -> Vec<i64> {
        results.iter().map(|r| r["id"].as_i64().unwrap()).collect()
    }

    #[test]
    fn what_the_server_did_not_take_goes_again() {
        let now = Instant::now();
        let mut pace = Pace::default();
        let mut waiting = results(3, 100);
        let batch = pace.take(&mut waiting, 0, now);
        assert_eq!(ids(&batch), [0, 1, 2]);
        let back = pace.after(Outcome::Failed, batch, false, now);
        assert_eq!(ids(&back), [0, 1, 2]);
        waiting = back;
        assert!(pace.take(&mut waiting, 0, now + RETRY_AFTER / 2).is_empty());
        assert_eq!(waiting.len(), 3);
        let batch = pace.take(&mut waiting, 0, now + RETRY_AFTER);
        assert_eq!(batch.len(), 3);
        assert!(pace.after(Outcome::Delivered, batch, false, now).is_empty());

        // Another key is there: at once
        let back = pace.after(Outcome::KeyGone, results(1, 10), false, now);
        assert_eq!(pace.take(&mut back.clone(), 0, now).len(), 1);
    }

    /// A server that takes 8 kB gets everything it can take, and the one
    /// result it can't as a failure.
    #[test]
    fn a_server_with_a_small_limit_gets_smaller_batches() {
        let mut now = Instant::now();
        let mut pace = Pace::default();
        let mut waiting = results(10, 1000);
        waiting.insert(4, results(1, 20_000).remove(0));
        waiting[4]["id"] = json!(99);
        let mut taken = Vec::new();
        for _ in 0..40 {
            now += RETRY_AFTER;
            let batch = pace.take(&mut waiting, 0, now);
            if batch.is_empty() {
                break;
            }
            if batch.iter().map(size).sum::<usize>() > 8000 {
                let back = pace.after(Outcome::TooLarge, batch, false, now);
                waiting.splice(0..0, back);
            } else {
                taken.extend(batch.clone());
                pace.after(Outcome::Delivered, batch, false, now);
            }
        }
        assert_eq!(ids(&taken), [0, 1, 2, 3, 99, 4, 5, 6, 7, 8, 9]);
        assert_eq!(taken[4]["result"]["code"], "result_too_large");
        assert_eq!(taken[4]["status"], "error");
        assert!(taken.iter().filter(|r| r["status"] == "ok").count() == 10);
    }

    #[test]
    fn a_small_result_is_not_blamed_for_the_hardware_report() {
        let now = Instant::now();
        let mut pace = Pace::default();
        let back = pace.after(Outcome::TooLarge, results(1, 10), true, now);
        assert_eq!(back[0]["status"], "ok");
        assert_eq!(pace.budget(now + RETRY_AFTER), FULL);
    }

    #[test]
    fn large_batches_that_vanish_get_smaller() {
        let now = Instant::now();
        let mut pace = Pace::default();
        let mut batch = results(10, 10_000);
        for _ in 0..FAILURES {
            batch = pace.after(Outcome::Failed, batch, false, now);
        }
        assert_eq!(batch.len(), 10);
        let sent: usize = batch.iter().map(size).sum();
        assert_eq!(pace.budget(now + RETRY_AFTER), sent / 2);
        // A single one stays whole: nobody said that it is too large
        for _ in 0..FAILURES {
            let one = pace.after(Outcome::Failed, results(1, 40_000), false, now);
            assert_eq!(one[0]["status"], "ok");
        }
    }
}
