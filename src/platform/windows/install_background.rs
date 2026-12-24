//! Work around an install that runs on threads of its own.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/windows/install_background.rs`.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

/// Work that runs on a thread of its own, never twice at once.
pub struct OneAtATime(AtomicBool);

impl OneAtATime {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// Starts `work` and returns at once. False when the last one still runs
    /// or no thread could be made. Nobody waits for it: it ends with the
    /// process.
    pub fn start(&'static self, work: impl FnOnce() + Send + 'static) -> bool {
        if self.0.swap(true, SeqCst) {
            return false;
        }
        struct Done(&'static AtomicBool);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.store(false, SeqCst);
            }
        }
        let done = Done(&self.0);
        thread::Builder::new()
            .spawn(move || {
                let _done = done;
                work();
            })
            .is_ok()
    }
}

/// Runs `prepare` and then `finish` with its result on a thread of its own.
/// None when `prepare` takes longer than `limit`: then `finish` never runs,
/// also not later. Once it has begun, it is waited for.
pub fn in_time<A, B: Send + 'static>(
    limit: Duration,
    prepare: impl FnOnce() -> A + Send + 'static,
    finish: impl FnOnce(A) -> B + Send + 'static,
) -> Option<B> {
    let decided = Arc::new(AtomicBool::new(false));
    let (sender, receiver) = mpsc::channel();
    let ours = decided.clone();
    thread::spawn(move || {
        let prepared = prepare();
        if !ours.swap(true, SeqCst) {
            sender.send(finish(prepared)).ok();
        }
    });
    match receiver.recv_timeout(limit) {
        Ok(result) => Some(result),
        Err(mpsc::RecvTimeoutError::Disconnected) => None,
        Err(mpsc::RecvTimeoutError::Timeout) if !decided.swap(true, SeqCst) => None,
        Err(mpsc::RecvTimeoutError::Timeout) => receiver.recv().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::AtomicUsize,
        time::Instant,
    };

    fn soon(mut reached: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if reached() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn work_that_hangs_holds_nobody_and_runs_once() {
        static WORK: OneAtATime = OneAtATime::new();
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        let (release, held) = mpsc::channel::<()>();
        let start = Instant::now();
        assert!(WORK.start(move || {
            RUNS.fetch_add(1, SeqCst);
            held.recv().ok();
        }));
        assert!(start.elapsed() < Duration::from_secs(2), "nobody waits for it");
        assert!(soon(|| RUNS.load(SeqCst) == 1));
        assert!(!WORK.start(|| { RUNS.fetch_add(1, SeqCst); }), "the first one still runs");
        drop(release);
        assert!(soon(|| WORK.start(|| { RUNS.fetch_add(1, SeqCst); })), "it ended, so the next may run");
        assert!(soon(|| RUNS.load(SeqCst) == 2));
    }

    #[test]
    fn what_comes_too_late_is_never_finished() {
        let finished = Arc::new(AtomicBool::new(false));
        let (release, held) = mpsc::channel::<()>();
        let (ended, end) = mpsc::channel::<()>();
        let late = finished.clone();
        let result = in_time(
            Duration::from_millis(50),
            move || {
                held.recv().ok();
                ended
            },
            move |_| late.store(true, SeqCst),
        );
        assert_eq!(result, None);
        drop(release);
        // The thread drops its end of the channel when it is through
        assert!(end.recv_timeout(Duration::from_secs(5)) == Err(mpsc::RecvTimeoutError::Disconnected));
        assert!(!finished.load(SeqCst));
    }

    #[test]
    fn what_has_begun_to_finish_is_waited_for() {
        let slow = |n: i32| {
            thread::sleep(Duration::from_millis(300));
            n + 1
        };
        assert_eq!(in_time(Duration::from_millis(100), || 1, slow), Some(2));
    }
}
