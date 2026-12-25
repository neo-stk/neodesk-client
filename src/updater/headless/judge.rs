//! Whether a new version stays: what the watcher sees goes in, the verdict
//! comes out. Nothing here touches the computer, so a Windows watcher can
//! use it as it is.

use super::trial::Back;
use std::time::Duration;

/// How long the watcher waits for what.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// The service has to keep running this long after the server took it
    pub settle: Duration,
    /// The service may be down this long in all
    pub down: Duration,
    /// The server answers this long without taking the service's registration
    pub refused: Duration,
    /// After this long without a verdict the old version comes back
    pub total: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            settle: Duration::from_secs(20),
            down: Duration::from_secs(60),
            refused: Duration::from_secs(5 * 60),
            total: Duration::from_secs(30 * 60),
        }
    }
}

/// systemd started the service again this often: it doesn't stay up.
const RESTARTS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    /// The new program runs
    Up,
    /// systemd is about to start it, such as at boot before the network is up
    Starting,
    Down,
}

/// One look at the computer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Look {
    pub service: Service,
    /// How often systemd restarted the service by itself
    pub restarts: u32,
    /// The service that runs now wrote that the server took it
    pub accepted: bool,
    /// The server answers over HTTPS
    pub server: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Healthy,
    Back(Back, &'static str),
}

pub(crate) const NOT_RUNNING: &str = "the new version did not keep running";
pub(crate) const REFUSED: &str = "the server did not take the new version";
pub(crate) const SERVER_AWAY: &str = "the server could not be reached";

#[derive(Debug)]
pub(crate) struct Judge {
    limits: Limits,
    /// Since the trial began, over restarts of the watcher
    pub waited: Duration,
    good: Duration,
    down: Duration,
    refused: Duration,
}

impl Judge {
    pub fn new(limits: Limits, waited: Duration) -> Self {
        Judge {
            limits,
            waited,
            good: Duration::ZERO,
            down: Duration::ZERO,
            refused: Duration::ZERO,
        }
    }

    /// Takes the look made `passed` after the one before.
    pub fn look(&mut self, passed: Duration, look: Look) -> Option<Verdict> {
        self.waited += passed;
        if look.restarts >= RESTARTS {
            return Some(Verdict::Back(Back::Failed, NOT_RUNNING));
        }
        if look.service == Service::Down {
            self.down += passed;
            if self.down >= self.limits.down {
                return Some(Verdict::Back(Back::Failed, NOT_RUNNING));
            }
        }
        let up = look.service == Service::Up;
        self.good = if up && look.accepted { self.good + passed } else { Duration::ZERO };
        if self.good >= self.limits.settle {
            return Some(Verdict::Healthy);
        }
        // From the start again when the server was away: the service needs
        // its time to register with a server that came back
        self.refused = if up && !look.accepted && look.server {
            self.refused + passed
        } else {
            Duration::ZERO
        };
        if self.refused >= self.limits.refused {
            return Some(Verdict::Back(Back::Failed, REFUSED));
        }
        // Not in the middle of settling
        if self.waited >= self.limits.total && self.good.is_zero() {
            return Some(Verdict::Back(Back::NoVerdict, SERVER_AWAY));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_secs(5);
    const UP: Look = Look {
        service: Service::Up,
        restarts: 0,
        accepted: false,
        server: true,
    };

    /// Shows the judge looks until it has a verdict, and after how long.
    fn judge(look: impl Fn(u64) -> Look) -> (Verdict, u64) {
        let mut judge = Judge::new(Limits::default(), Duration::ZERO);
        for n in 1..10_000 {
            let secs = n * TICK.as_secs();
            if let Some(verdict) = judge.look(TICK, look(secs)) {
                return (verdict, secs);
            }
        }
        panic!("no verdict");
    }

    #[test]
    fn a_service_the_server_took_is_healthy_once_it_settled() {
        let (verdict, secs) = judge(|at| Look { accepted: at > 10, ..UP });
        assert_eq!((verdict, secs), (Verdict::Healthy, 30));
    }

    #[test]
    fn one_that_ends_right_after_the_registration_is_not() {
        // Runs ten seconds of every fifteen, and registers each time
        let (verdict, _) = judge(|at| {
            let up = at % 15 != 0;
            Look {
                service: if up { Service::Up } else { Service::Down },
                accepted: up,
                ..UP
            }
        });
        assert_eq!(verdict, Verdict::Back(Back::Failed, NOT_RUNNING));
    }

    #[test]
    fn one_that_doesnt_stay_up_failed() {
        let failed = Verdict::Back(Back::Failed, NOT_RUNNING);
        assert_eq!(judge(|_| Look { service: Service::Down, ..UP }), (failed.clone(), 60));
        assert_eq!(judge(|_| Look { restarts: 3, ..UP }).0, failed);
        // Also while the server is away
        assert_eq!(judge(|_| Look { service: Service::Down, server: false, ..UP }).0, failed);
    }

    #[test]
    fn a_slow_boot_is_not_down() {
        let (verdict, _) = judge(|at| {
            let up = at > 120;
            Look {
                service: if up { Service::Up } else { Service::Starting },
                accepted: up,
                ..UP
            }
        });
        assert_eq!(verdict, Verdict::Healthy);
    }

    #[test]
    fn a_server_that_answers_and_doesnt_take_it_refused() {
        assert_eq!(judge(|_| UP), (Verdict::Back(Back::Failed, REFUSED), 300));
    }

    #[test]
    fn a_server_away_is_no_verdict_on_the_version() {
        let (verdict, secs) = judge(|_| Look { server: false, ..UP });
        assert_eq!((verdict, secs), (Verdict::Back(Back::NoVerdict, SERVER_AWAY), 1800));
    }

    #[test]
    fn a_server_that_comes_back_gets_the_whole_time_again() {
        // Away from minute 4 to 10: the 4 minutes before don't count
        let (verdict, secs) = judge(|at| Look { server: !(240..600).contains(&at), ..UP });
        assert_eq!((verdict, secs), (Verdict::Back(Back::Failed, REFUSED), 895));
    }

    #[test]
    fn the_time_goes_on_after_a_restart_of_the_watcher() {
        let mut judge = Judge::new(Limits::default(), Duration::from_secs(1795));
        assert!(judge.look(TICK, Look { server: false, ..UP }).is_some());
    }
}
