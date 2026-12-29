//! When the automatic update may install a new version: only shortly after
//! the updater started (the computer booted, the service or app was started,
//! or an update restarted it) and shortly after someone signed in at the
//! computer. Outside those windows it leaves the running app alone, so an
//! update never replaces NeoDesk while it is in use.
//!
//! The schedule only decides when to try. The caller looks for a release,
//! skips the try while a session is open, and reports back.

use std::time::{Duration, Instant};

/// Wait after the updater started or someone signed in before the first
/// try, so the network and the session are up.
pub const FIRST_TRY_DELAY: Duration = Duration::from_secs(30);

/// How long after a start or a sign-in the update may still be installed.
pub const WINDOW: Duration = Duration::from_secs(10 * 60);

/// Wait between tries inside a window while a session is open, and after
/// the first failed check. Each further failed check doubles the wait, so a
/// release list that can't be read (GitHub limits anonymous reads per
/// address) isn't asked again every minute.
pub const RETRY_DELAY: Duration = Duration::from_secs(60);

/// How often the caller looks at who is signed in.
pub const USER_POLL: Duration = Duration::from_secs(20);

/// What came of a try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing more to do until the next start or sign-in: the update is
    /// off, there is no newer release, or the update was started.
    Done,
    /// Try again in [`RETRY_DELAY`] in this window: a session is open.
    Retry,
    /// The check failed: try again later in this window, waiting twice as
    /// long as after the failure before.
    Failed,
}

#[derive(Debug)]
pub struct Schedule {
    /// The next try, None while no window is open.
    next_try: Option<Instant>,
    /// The end of the open window.
    window_ends: Option<Instant>,
    /// Who was signed in at the last look: Some("") when nobody, None
    /// before the first look.
    last_user: Option<String>,
    /// Failed checks in a row in the open window.
    failures: u32,
}

impl Schedule {
    /// The schedule of an updater that started at `now`: its first window
    /// is open.
    pub fn started(now: Instant) -> Self {
        let mut schedule = Schedule {
            next_try: None,
            window_ends: None,
            last_user: None,
            failures: 0,
        };
        schedule.open_window(now);
        schedule
    }

    fn open_window(&mut self, now: Instant) {
        self.next_try = Some(now + FIRST_TRY_DELAY);
        self.window_ends = Some(now + FIRST_TRY_DELAY + WINDOW);
        self.failures = 0;
    }

    /// Records who is signed in at the computer now (`user`, empty for
    /// nobody). Someone signing in, or another person taking over the
    /// computer, opens a window. The first look only records the user: the
    /// start's window covers it.
    pub fn saw_user(&mut self, now: Instant, user: &str) {
        let user = signed_in_user(user);
        if let Some(last) = &self.last_user {
            if !user.is_empty() && *last != user {
                self.open_window(now);
            }
        }
        self.last_user = Some(user.to_owned());
    }

    /// Whether a try is due at `now`.
    pub fn due(&self, now: Instant) -> bool {
        self.next_try.is_some_and(|at| now >= at)
    }

    /// Records the outcome of the try made at `now`.
    pub fn tried(&mut self, now: Instant, outcome: Outcome) {
        let delay = match outcome {
            Outcome::Done => None,
            Outcome::Retry => Some(RETRY_DELAY),
            Outcome::Failed => {
                let delay = RETRY_DELAY * 2u32.saturating_pow(self.failures.min(16));
                self.failures += 1;
                Some(delay)
            }
        };
        self.next_try = match (delay, self.window_ends) {
            (Some(delay), Some(ends)) if now + delay <= ends => Some(now + delay),
            _ => None,
        };
        if self.next_try.is_none() {
            self.window_ends = None;
        }
    }

    /// How long the caller may wait before it looks again: until the next
    /// try, and at most until it should look at the signed-in user again.
    pub fn wait(&self, now: Instant) -> Duration {
        match self.next_try {
            Some(at) => at.saturating_duration_since(now).min(USER_POLL),
            None => USER_POLL,
        }
    }
}

/// The schedule of NeoDesk Headless, whose computer may run for months with
/// nobody signing in: at even times, each with a random part, so computers
/// that start together don't ask together.
#[cfg(any(target_os = "linux", windows))]
#[derive(Debug)]
pub struct Every {
    every: Duration,
    next: Instant,
    failures: u32,
}

#[cfg(any(target_os = "linux", windows))]
impl Every {
    /// The first try within `first` of `now`.
    pub fn new(now: Instant, first: Duration, every: Duration) -> Self {
        Every {
            every,
            next: now + part_of(first),
            failures: 0,
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        now >= self.next
    }

    /// How long it is until the next try.
    pub fn left(&self, now: Instant) -> Duration {
        self.next.saturating_duration_since(now)
    }

    /// The next try after the one at `now`: up to a sixth later than
    /// `every`. After a failed check sooner, twice as long each time.
    pub fn tried(&mut self, now: Instant, ok: bool) {
        self.failures = if ok { 0 } else { self.failures + 1 };
        let spread = part_of(self.every / 6);
        self.next = now
            + match self.failures {
                0 => self.every + spread,
                n => (RETRY_DELAY * 2u32.pow(n.min(16) - 1)).min(self.every) + spread / 6,
            };
    }
}

/// A random part of `span`.
#[cfg(any(target_os = "linux", windows))]
fn part_of(span: Duration) -> Duration {
    span.mul_f64(hbb_common::rand::random::<f64>())
}

/// The user name as the schedule counts it: empty at the login screen, where
/// macOS reports root (or loginwindow) as the console's owner.
fn signed_in_user(user: &str) -> &str {
    match user.trim() {
        "root" | "loginwindow" => "",
        user => user,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn headless_tries_every_six_hours_with_a_spread_and_sooner_after_a_failure() {
        let hour = secs(3600);
        for _ in 0..200 {
            let t0 = Instant::now();
            let mut s = Every::new(t0, hour, 6 * hour);
            assert!(s.next >= t0 && s.due(t0 + hour));
            s.tried(t0, true);
            assert!(!s.due(t0 + 6 * hour - secs(1)) && s.due(t0 + 7 * hour));
            let mut waits = vec![];
            for _ in 0..40 {
                s.tried(t0, false);
                waits.push(s.next - t0);
            }
            assert!(waits[0] >= secs(60) && waits[0] <= secs(60 + 600));
            assert!(waits[1] >= secs(120));
            assert!(waits[39] >= 6 * hour && waits[39] <= 6 * hour + secs(600));
            s.tried(t0, true);
            assert!(!s.due(t0 + 6 * hour - secs(1)));
        }
    }

    #[test]
    fn tries_once_shortly_after_the_start_and_never_again_while_running() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        s.saw_user(t0, "anna");
        assert!(!s.due(t0 + secs(29)));
        assert!(s.due(t0 + FIRST_TRY_DELAY));
        s.tried(t0 + FIRST_TRY_DELAY, Outcome::Done);
        // A day, a week later with the same person signed in: no try.
        for later in [secs(3600), secs(86_400), secs(7 * 86_400)] {
            s.saw_user(t0 + later, "anna");
            assert!(!s.due(t0 + later), "tried {later:?} after the start");
        }
    }

    #[test]
    fn retries_only_inside_the_window() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        let mut now = t0 + FIRST_TRY_DELAY;
        let mut tries = 0;
        while s.due(now) && tries < 1000 {
            tries += 1;
            s.tried(now, Outcome::Retry);
            now += RETRY_DELAY;
        }
        assert!(now <= t0 + FIRST_TRY_DELAY + WINDOW + RETRY_DELAY);
        assert_eq!(tries as u64, WINDOW.as_secs() / RETRY_DELAY.as_secs() + 1);
        assert!(!s.due(t0 + secs(86_400)));
    }

    #[test]
    fn failed_checks_wait_longer_each_time() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        let mut now = t0 + FIRST_TRY_DELAY;
        let mut tries = vec![];
        while s.due(now) && tries.len() < 1000 {
            tries.push((now - t0).as_secs());
            s.tried(now, Outcome::Failed);
            match s.next_try {
                Some(at) => now = at,
                None => break,
            }
        }
        // 1, 2 and 4 minutes after the failures before, then the window ends
        assert_eq!(tries, vec![30, 90, 210, 450]);
        // A session that is open retries every minute and doesn't count as
        // a failure
        let mut s = Schedule::started(t0);
        s.tried(t0 + secs(30), Outcome::Failed);
        s.tried(t0 + secs(90), Outcome::Failed);
        s.tried(t0 + secs(210), Outcome::Retry);
        assert_eq!(s.next_try, Some(t0 + secs(270)));
        s.tried(t0 + secs(270), Outcome::Failed);
        assert_eq!(s.next_try, Some(t0 + secs(270 + 240)));
        // A new window starts from one minute again
        s.saw_user(t0 + secs(300), "anna");
        s.saw_user(t0 + secs(3600), "ben");
        s.tried(t0 + secs(3630), Outcome::Failed);
        assert_eq!(s.next_try, Some(t0 + secs(3690)));
    }

    #[test]
    fn a_sign_in_opens_a_window() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        // Booted to the login screen.
        s.saw_user(t0, "");
        s.tried(t0 + FIRST_TRY_DELAY, Outcome::Done);
        let signed_in = t0 + secs(3 * 3600);
        s.saw_user(signed_in, "anna");
        assert!(!s.due(signed_in));
        assert!(s.due(signed_in + FIRST_TRY_DELAY));
    }

    #[test]
    fn the_macos_login_window_counts_as_nobody() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        s.saw_user(t0, "root");
        s.tried(t0 + FIRST_TRY_DELAY, Outcome::Done);
        s.saw_user(t0 + secs(600), "loginwindow");
        assert!(!s.due(t0 + secs(700)));
        let signed_in = t0 + secs(900);
        s.saw_user(signed_in, "anna");
        assert!(s.due(signed_in + FIRST_TRY_DELAY));
    }

    #[test]
    fn signing_in_again_or_as_someone_else_opens_a_window() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        s.saw_user(t0, "anna");
        s.tried(t0 + FIRST_TRY_DELAY, Outcome::Done);

        let switched = t0 + secs(3600);
        s.saw_user(switched, "ben");
        assert!(s.due(switched + FIRST_TRY_DELAY));
        s.tried(switched + FIRST_TRY_DELAY, Outcome::Done);

        let signed_out = t0 + secs(7200);
        s.saw_user(signed_out, "");
        assert!(!s.due(signed_out + FIRST_TRY_DELAY));
        let back = t0 + secs(7300);
        s.saw_user(back, "ben");
        assert!(s.due(back + FIRST_TRY_DELAY));
    }

    #[test]
    fn the_first_look_at_the_user_opens_no_extra_window() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        s.tried(t0 + FIRST_TRY_DELAY, Outcome::Done);
        s.saw_user(t0 + secs(120), "anna");
        assert!(!s.due(t0 + secs(300)));
    }

    #[test]
    fn waits_no_longer_than_the_next_try_or_the_next_look() {
        let t0 = Instant::now();
        let mut s = Schedule::started(t0);
        assert_eq!(s.wait(t0), USER_POLL);
        assert_eq!(s.wait(t0 + secs(25)), secs(5));
        assert_eq!(s.wait(t0 + secs(40)), Duration::ZERO);
        s.tried(t0 + secs(40), Outcome::Done);
        assert_eq!(s.wait(t0 + secs(40)), USER_POLL);
    }
}
