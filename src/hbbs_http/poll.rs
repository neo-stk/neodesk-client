//! When the app asks the server again for something it has for this device
//! (attestation.rs, data_protection.rs, resource_policy.rs, the device policy
//! in neodesk.rs): every five minutes, and sooner after a
//! try that failed for a reason that soon passes.
//!
//! A server that can't be reached, or that has no key for this device yet, as
//! right after joining, is asked again with the device's next registration, and
//! without one after ten seconds, then twice as long each time, up to five
//! minutes. Every other failure waits for the usual time.

use std::time::{Duration, Instant};

use serde_json::Value;

/// How often the server is asked, inside a loop that ticks far more often.
pub(crate) const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The first wait after a try without a connection or a key, and the longest.
pub(crate) const RETRY_START: Duration = Duration::from_secs(10);
pub(crate) const RETRY_MAX: Duration = INTERVAL;
/// Within what time the poll after a new registration runs, and its least
/// distance to the one before.
pub(crate) const SOON: Duration = Duration::from_secs(20);
/// The code of the server's refusal while it has no key for the device: an app
/// that has just joined can be faster than its own registration. An older
/// server sends none, which counts as any other refusal.
const NO_KEY_CODE: &str = "no_device_key";

/// Why a try failed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Failed {
    /// The server can't be reached.
    NoConnection,
    /// The server has no key for this device yet.
    NoKey,
    /// Any other reason, which the next seconds don't change.
    Refused,
}

/// What an answer that is no 2xx means. 502, 503 and 504 come from a proxy
/// whose server is away, or from a server that is still starting.
pub(crate) fn refusal(status: u16, body: &str) -> Failed {
    match status {
        502..=504 => Failed::NoConnection,
        400 | 401 if says_no_key(body) => Failed::NoKey,
        _ => Failed::Refused,
    }
}

/// Whether a refusal says that the server has no key for this device yet.
pub(crate) fn says_no_key(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .map_or(false, |body| body.get("code").and_then(Value::as_str) == Some(NO_KEY_CODE))
}

/// When the next poll runs. Every decision takes `now`, so the tests can drive
/// a fake clock.
#[derive(Default)]
pub(crate) struct Poll {
    /// When it last ran.
    pub(super) last: Option<Instant>,
    /// When the next one runs that doesn't wait for INTERVAL.
    pub(super) soon: Option<Instant>,
    /// The wait after the last failure that is tried again soon; zero when the
    /// last try was none.
    pub(super) retry: Duration,
}

impl Poll {
    /// Whether the poll runs now, which it notes: the first time, then every
    /// INTERVAL, or earlier.
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        let soon = self.soon.map_or(false, |t| now >= t);
        let waits = |t| now.saturating_duration_since(t) < INTERVAL;
        if !soon && self.last.map_or(false, waits) {
            return false;
        }
        self.last = Some(now);
        self.soon = None;
        true
    }

    /// Brings the next poll forward to `at`, and never puts it off.
    fn by(&mut self, at: Instant) {
        self.soon = Some(self.soon.map_or(at, |t| t.min(at)));
    }

    /// The device registered anew: the next poll runs after `delay`, which is
    /// at most SOON, but not right after the last one. A try that failed
    /// without a connection or a key waited for just this.
    pub(crate) fn registered(&mut self, now: Instant, delay: Duration) {
        let earliest = match self.last {
            Some(t) if !self.retries() => t + SOON,
            _ => now,
        };
        self.by((now + delay).max(earliest));
    }

    /// The try failed without a connection or a key. `spread`, from 0 to 1,
    /// shortens the wait by up to a fifth, so that the devices of a server that
    /// was gone don't all come back in the same second.
    pub(crate) fn try_again(&mut self, now: Instant, spread: f64) {
        self.retry = if self.retries() {
            (self.retry * 2).min(RETRY_MAX)
        } else {
            RETRY_START
        };
        // A registration that came during the try still counts
        self.by(now + self.retry.mul_f64(1.0 - spread / 5.0));
    }

    /// The last try failed without a connection or a key.
    pub(crate) fn retries(&self) -> bool {
        !self.retry.is_zero()
    }

    /// The last try was none of those: the waits start over.
    pub(crate) fn settled(&mut self) {
        self.retry = Duration::ZERO;
    }
}

/// When the server's rules for this device are read: every INTERVAL, and right
/// after joining as soon as the server takes the read.
#[derive(Default)]
pub(crate) struct Gate {
    pub(super) poll: Poll,
    /// The server, the ID and the token the poll is about.
    enrolled: Option<String>,
}

impl Gate {
    /// Whether the rules are read now. At once when the computer has joined, or
    /// has joined another server.
    pub(crate) fn due(&mut self, enrolled: &str, now: Instant) -> bool {
        if self.enrolled.as_deref() != Some(enrolled) {
            *self = Self { enrolled: Some(enrolled.to_owned()), ..Default::default() };
        }
        self.poll.due(now)
    }

    /// What a read means for the next one.
    pub(crate) fn read(&mut self, outcome: Result<(), Failed>, now: Instant, spread: f64) {
        match outcome {
            Err(Failed::NoConnection | Failed::NoKey) => self.poll.try_again(now, spread),
            Ok(()) | Err(Failed::Refused) => self.poll.settled(),
        }
    }

    /// The device registered: only a read that failed without a connection or a
    /// key waits for that.
    pub(crate) fn registered(&mut self, now: Instant, delay: Duration) {
        if self.poll.retries() {
            self.poll.registered(now, delay);
        }
    }
}

/// What a [`Gate`] is about.
pub(crate) fn enrolled(api: &str, device_id: &str, token: &str) -> String {
    format!("{api} {device_id} {token}")
}

/// How long the poll after a new registration waits, at random, so that the
/// devices of a restarted server don't all come at once.
pub(crate) fn random_delay() -> Duration {
    SOON.mul_f64(random())
}

/// From 0 to 1.
pub(crate) fn random() -> f64 {
    hbb_common::rand::random()
}
