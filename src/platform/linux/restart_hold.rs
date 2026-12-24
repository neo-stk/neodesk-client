//! How long the service's restart of `--server` that isn't urgent waits for
//! audit records the server doesn't have yet. They wait in the memory of
//! `--server` only (server/audit_outbox.rs), so the restart loses them.

use std::time::{Duration, Instant};

/// How long the restart waits at most. It works around faults of a server
/// process that runs for long, so it can't wait as long as a server is away.
const MAX_HOLD: Duration = Duration::from_secs(10 * 60);

/// How often `--server` is asked again while the restart waits.
const ASK_AGAIN: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct RestartHold {
    since: Option<Instant>,
    asked: Option<Instant>,
}

#[derive(Debug, PartialEq)]
pub enum Restart {
    Now,
    /// Now, and this many records are lost with it.
    Losing(usize),
    /// Not yet. Whether the wait starts with this.
    Wait { first: bool },
}

impl RestartHold {
    /// Whether the restart that is due at `now` goes ahead. `records` asks
    /// `--server` how many records the server doesn't have yet.
    pub fn decide(&mut self, now: Instant, records: impl FnOnce() -> usize) -> Restart {
        if self.asked.is_some_and(|asked| now.duration_since(asked) < ASK_AGAIN) {
            return Restart::Wait { first: false };
        }
        let records = records();
        let first = self.since.is_none();
        let since = *self.since.get_or_insert(now);
        if records > 0 && now.duration_since(since) < MAX_HOLD {
            self.asked = Some(now);
            return Restart::Wait { first };
        }
        self.end();
        if records > 0 {
            Restart::Losing(records)
        } else {
            Restart::Now
        }
    }

    /// The restart isn't due any more; the next one gets its own time.
    pub fn end(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Restart = Restart::Wait { first: false };

    #[test]
    fn a_restart_waits_for_records_but_not_for_ever() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut hold = RestartHold::default();
        // Nothing waits
        assert_eq!(hold.decide(at(0), || 0), Restart::Now);
        // Delivered meanwhile
        assert_eq!(hold.decide(at(100), || 3), Restart::Wait { first: true });
        assert_eq!(hold.decide(at(101), || panic!("asked too soon")), WAIT);
        assert_eq!(hold.decide(at(105), || 1), WAIT);
        assert_eq!(hold.decide(at(110), || 0), Restart::Now);
        // Never delivered
        assert_eq!(hold.decide(at(1000), || 2), Restart::Wait { first: true });
        assert_eq!(hold.decide(at(1599), || 2), WAIT);
        assert_eq!(hold.decide(at(1604), || 2), Restart::Losing(2));
        // A session came in between, the next restart has its whole time
        assert_eq!(hold.decide(at(3000), || 2), Restart::Wait { first: true });
        hold.end();
        assert_eq!(hold.decide(at(4000), || 2), Restart::Wait { first: true });
    }
}
