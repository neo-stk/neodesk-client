//! Printing right away stops when many jobs come from the other computer in a
//! short time: then the person here is asked first, whatever the setting says.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// So many jobs within `WITHIN` print without asking.
pub const MOST: usize = 10;
const WITHIN: Duration = Duration::from_secs(60);

/// When the last jobs came. It belongs to the session, so a new connection to
/// the same computer doesn't start the count again.
#[derive(Default)]
pub struct PrintPace(VecDeque<Instant>);

impl PrintPace {
    /// To be called for every job, also one that asks. Whether it is one too
    /// many to print without asking: `MOST` others came within the time before.
    pub fn too_many(&mut self, now: Instant) -> bool {
        let too_many = self.0.len() == MOST && now.saturating_duration_since(self.0[0]) < WITHIN;
        if self.0.len() == MOST {
            self.0.pop_front();
        }
        self.0.push_back(now);
        too_many
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_from_the_eleventh_job_within_a_minute_until_it_is_calm_again() {
        let start = Instant::now();
        let mut pace = PrintPace::default();
        let mut too_many = |ms: u64| pace.too_many(start + Duration::from_millis(ms));
        for i in 0..10 {
            assert!(!too_many(i * 1000), "job {}", i + 1);
        }
        assert!(too_many(10_000), "the eleventh");
        // The ones that asked count too, so more of them keep asking
        for i in 0..100 {
            assert!(too_many(11_000 + i * 1000), "still coming, {i}");
        }
        // The last ten came at 101 to 110 seconds
        assert!(too_many(160_999));
        assert!(!too_many(162_000));
    }

    #[test]
    fn jobs_at_a_normal_pace_never_ask() {
        let start = Instant::now();
        let mut pace = PrintPace::default();
        for i in 0..100 {
            assert!(
                !pace.too_many(start + Duration::from_secs(i * 6)),
                "job {i}"
            );
        }
    }
}
