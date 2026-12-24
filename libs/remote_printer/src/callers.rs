//! Which caller gets a job, and what waits at one.

use crate::jobs::Job;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicI64, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// The most that waits at one caller; further jobs stay in the queue.
pub const MAX_WAITING: usize = 512 * 1024 * 1024;
/// How long a caller's app can take to ask the person there for a printer.
const OFFERED: Duration = Duration::from_secs(600);

/// What a connection notes about itself for the printer.
#[derive(Default)]
pub struct Notes {
    /// When its caller last sent mouse or keyboard input, in ms; 0: never.
    last_input: AtomicI64,
    /// The bytes of the jobs on their way to it.
    waiting: AtomicUsize,
}

impl Notes {
    pub fn input(&self, now: i64) {
        self.last_input.store(now, Ordering::Relaxed);
    }

    pub fn wait(&self, bytes: usize) {
        self.waiting.fetch_add(bytes, Ordering::SeqCst);
    }

    pub fn done(&self, bytes: usize) {
        self.waiting.fetch_sub(bytes, Ordering::SeqCst);
    }

    pub fn caller(&self, id: i32) -> Caller {
        Caller { id, last_input: self.last_input.load(Ordering::Relaxed), waiting: self.waiting.load(Ordering::SeqCst) }
    }
}

/// A connected caller whose app can print and who may.
#[derive(Clone, Debug)]
pub struct Caller {
    /// The connection; a later one has a higher number.
    pub id: i32,
    pub last_input: i64,
    pub waiting: usize,
}

/// The caller who prints: whoever last sent input, since they control the
/// computer. Without any input, whoever connected last.
pub fn who_prints(callers: &[Caller]) -> Option<i32> {
    callers.iter().max_by_key(|c| (c.last_input, c.id)).map(|c| c.id)
}

/// Remembers for whom each job was printed. It outlives an error of the
/// queue, so a job from before one doesn't go to who connected since.
#[derive(Default)]
pub struct Owners {
    jobs: HashMap<u32, i32>,
    /// Who printed at the last look.
    last: Option<i32>,
}

impl Owners {
    /// To be called with every look at the queue. A job that is new was
    /// printed since the last look, so it belongs to who printed then.
    pub fn look(&mut self, jobs: &[Job], callers: &[Caller]) {
        let now = who_prints(callers);
        self.jobs.retain(|id, _| jobs.iter().any(|job| job.id == *id));
        if let Some(owner) = self.last.or(now) {
            for job in jobs {
                self.jobs.entry(job.id).or_insert(owner);
            }
        }
        self.last = now;
    }

    /// The caller a job was printed for, if still there.
    pub fn of<'a>(&self, job: &Job, callers: &'a [Caller]) -> Option<&'a Caller> {
        let owner = self.jobs.get(&job.id)?;
        callers.iter().find(|c| c.id == *owner)
    }
}

/// The jobs offered to a caller, whose app fetches each one by its path.
pub struct Offers {
    notes: Arc<Notes>,
    offered: Vec<(Instant, String, Vec<u8>)>,
    /// The transfers under way, by their number, with their size.
    sending: Vec<(i32, usize)>,
}

impl Offers {
    pub fn new(notes: Arc<Notes>) -> Self {
        Self { notes, offered: Vec::new(), sending: Vec::new() }
    }

    pub fn add(&mut self, path: String, data: Vec<u8>, now: Instant) {
        self.offered.push((now, path, data));
    }

    /// The job behind `path` for the transfer `id`. `allowed`: whether the
    /// caller may print now. When not, everything offered goes.
    pub fn fetch(&mut self, path: &str, id: i32, allowed: bool) -> Option<Vec<u8>> {
        if !allowed {
            self.drop_where(|_| true);
            return None;
        }
        let at = self.offered.iter().position(|(_, p, _)| p == path)?;
        let (_, _, data) = self.offered.remove(at);
        self.sending.push((id, data.len()));
        Some(data)
    }

    /// Lets go of offers nobody took and of transfers that ended.
    pub fn tidy(&mut self, is_sending: impl Fn(i32) -> bool, now: Instant) {
        self.drop_where(|at| now.saturating_duration_since(at) > OFFERED);
        let notes = &self.notes;
        self.sending.retain(|(id, size)| {
            let on = is_sending(*id);
            if !on {
                notes.done(*size);
            }
            on
        });
    }

    fn drop_where(&mut self, gone: impl Fn(Instant) -> bool) {
        let notes = &self.notes;
        self.offered.retain(|(at, _, data)| {
            let gone = gone(*at);
            if gone {
                notes.done(data.len());
            }
            !gone
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(id: i32, last_input: i64) -> Caller {
        Caller { id, last_input, waiting: 0 }
    }

    fn job(id: u32) -> Job {
        Job { id, user: "anna".to_owned(), document: String::new(), finished: true, size: 10, age: Duration::ZERO }
    }

    #[test]
    fn who_controls_the_computer_prints() {
        assert_eq!(who_prints(&[]), None);
        assert_eq!(who_prints(&[caller(1, 0), caller(2, 0)]), Some(2), "without input who came last");
        assert_eq!(who_prints(&[caller(1, 50), caller(2, 0)]), Some(1));
        assert_eq!(who_prints(&[caller(1, 50), caller(2, 60)]), Some(2));
    }

    #[test]
    fn a_job_stays_with_the_caller_it_was_printed_for() {
        let mut owners = Owners::default();
        let (a, b) = (caller(1, 50), caller(2, 60));
        owners.look(&[], &[a.clone()]);
        owners.look(&[job(7)], &[a.clone()]);
        // Somebody else takes the mouse: the waiting job stays with the first
        owners.look(&[job(7)], &[a.clone(), b.clone()]);
        assert_eq!(owners.of(&job(7), &[a.clone(), b.clone()]).map(|c| c.id), Some(1));
        owners.look(&[job(7), job(8)], &[a.clone(), b.clone()]);
        assert_eq!(owners.of(&job(8), &[a, b.clone()]).map(|c| c.id), Some(2));
        assert!(owners.of(&job(7), &[b]).is_none(), "the first one left");
    }

    /// The queue couldn't be read for a while. Meanwhile the first caller
    /// left and another one came.
    #[test]
    fn a_job_from_a_gap_does_not_go_to_the_next_caller() {
        let mut owners = Owners::default();
        owners.look(&[], &[caller(1, 50)]);
        let next = [caller(2, 60)];
        owners.look(&[job(7)], &next);
        assert!(owners.of(&job(7), &next).is_none());
        owners.look(&[job(7), job(8)], &next);
        assert!(owners.of(&job(7), &next).is_none());
        assert_eq!(owners.of(&job(8), &next).map(|c| c.id), Some(2));
    }

    #[test]
    fn a_job_offered_before_the_permission_was_taken_back_is_not_handed_out() {
        let notes = Arc::new(Notes::default());
        let mut offers = Offers::new(notes.clone());
        for path in ["one", "two"] {
            notes.wait(10);
            offers.add(path.to_owned(), vec![0; 10], Instant::now());
        }
        assert!(offers.fetch("one", 1, false).is_none());
        assert!(offers.fetch("two", 2, true).is_none(), "nor any other one later");
        assert_eq!(notes.caller(1).waiting, 0);
    }

    #[test]
    fn a_job_counts_until_it_is_sent_or_nobody_took_it() {
        let notes = Arc::new(Notes::default());
        let mut offers = Offers::new(notes.clone());
        let now = Instant::now();
        for path in ["one", "two"] {
            notes.wait(10);
            offers.add(path.to_owned(), vec![0; 10], now);
        }
        assert_eq!(offers.fetch("one", 5, true).map(|data| data.len()), Some(10));
        offers.tidy(|id| id == 5, now);
        assert_eq!(notes.caller(1).waiting, 20, "one on its way, one offered");
        offers.tidy(|_| false, now);
        assert_eq!(notes.caller(1).waiting, 10);
        offers.tidy(|_| false, now + OFFERED + Duration::from_secs(1));
        assert_eq!(notes.caller(1).waiting, 0);
    }
}
