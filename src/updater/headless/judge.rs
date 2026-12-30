//! Whether a new version stays: what the watcher sees goes in, the verdict
//! comes out. Nothing here touches the computer, so it is the same on Linux and
//! Windows.

use super::trial::Back;
use std::time::Duration;

/// How long the watcher waits for what.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// The service has to keep running this long after the server took it
    pub settle: Duration,
    /// The service may be down this long in all
    pub down: Duration,
    /// The server answers this long while the service isn't registered: then
    /// the old version is asked
    pub unregistered: Duration,
    /// The old version has this long to register, for the answer
    pub probe: Duration,
    /// This long after the trial began the old version comes back, without a
    /// verdict
    pub total: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            settle: Duration::from_secs(20),
            down: Duration::from_secs(60),
            unregistered: Duration::from_secs(5 * 60),
            probe: Duration::from_secs(3 * 60),
            total: Duration::from_secs(30 * 60),
        }
    }
}

/// The system started the service again this often: it doesn't stay up.
const RESTARTS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Service {
    /// The new program runs
    Up,
    /// The system is about to start it, such as at boot before the network is up
    Starting,
    Down,
    /// An administrator stopped it, and it stays down until somebody starts
    /// it. Windows doesn't tell that from a service that ended by itself
    #[cfg_attr(windows, allow(dead_code))]
    Stopped,
}

/// One look at the computer.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Look {
    pub service: Service,
    /// How often the system restarted the service by itself
    pub restarts: u32,
    /// The service that runs now wrote that the server took it
    pub accepted: bool,
    /// It wrote that the server refused its registration in so many words
    pub rejected: bool,
    /// The server answers at its API address
    pub server: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Healthy,
    /// Back to the old version. With [`Back::AskOld`] that one then says
    /// whose fault it was ([`Probe`])
    Back(Back, &'static str),
}

pub(crate) const NOT_RUNNING: &str = "the new version did not keep running";
pub(crate) const REJECTED: &str = "the server refused the registration of the new version";
pub(crate) const SILENCE: &str = "the server answers, but the new version is not registered";
pub(crate) const REJECTED_ALONE: &str =
    "the server refused the new version, but took the one before";
pub(crate) const DEVICE_REJECTED: &str = "the server refuses this device, whatever the version";
pub(crate) const UNREGISTERED: &str = "the new version could not register, the one before could";
pub(crate) const NOBODY_REGISTERS: &str = "neither version could register with the server";
pub(crate) const SERVER_AWAY: &str = "the server could not be reached";

#[derive(Debug)]
pub(crate) struct Judge {
    limits: Limits,
    /// What this watcher has seen itself
    pub waited: Duration,
    good: Duration,
    down: Duration,
    unregistered: Duration,
}

impl Judge {
    pub fn new(limits: Limits) -> Self {
        Judge {
            limits,
            waited: Duration::ZERO,
            good: Duration::ZERO,
            down: Duration::ZERO,
            unregistered: Duration::ZERO,
        }
    }

    /// Takes the look made `passed` after the one before. `age` is how long
    /// ago the trial began by the clock: a watcher that was stopped, or can't
    /// write anything down, still comes to an end.
    pub fn look(&mut self, passed: Duration, age: Duration, look: Look) -> Option<Verdict> {
        // No word against the version. Once somebody starts the service it is
        // judged from the beginning
        if look.service == Service::Stopped {
            *self = Judge::new(self.limits);
            return None;
        }
        self.waited += passed;
        // An answer, so no clock has to run out. It says nothing about the
        // version: today's servers refuse a device that is blocked, deleted
        // or has another key. The one before is asked here too
        if look.rejected && !look.accepted {
            return Some(Verdict::Back(Back::AskOld, REJECTED));
        }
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
        self.unregistered = if up && !look.accepted && look.server {
            self.unregistered + passed
        } else {
            Duration::ZERO
        };
        // The API answers, but the way to register may be down for every
        // version. The one before knows
        if self.unregistered >= self.limits.unregistered {
            return Some(Verdict::Back(Back::AskOld, SILENCE));
        }
        // A clock that was set back must not keep it waiting for ever. After
        // a start of the computer the service gets a moment to come up, also
        // when the time ran out while the computer was off
        let over = age.max(self.waited) >= self.limits.total
            && self.waited >= self.limits.down.min(self.limits.total);
        // Not in the middle of settling
        if over && self.good.is_zero() {
            return Some(Verdict::Back(Back::NoVerdict, SERVER_AWAY));
        }
        None
    }
}

/// The old version is back and registers as it always did: whether it gets
/// in says whether the new one was at fault.
#[derive(Debug)]
pub(crate) struct Probe {
    limit: Duration,
    waited: Duration,
    /// The server had refused the new version, not just been silent
    new_rejected: bool,
}

impl Probe {
    /// `why`: the reason the new version went back for.
    pub fn new(limits: Limits, why: &str) -> Self {
        Probe {
            limit: limits.probe,
            waited: Duration::ZERO,
            new_rejected: why == REJECTED,
        }
    }

    /// Takes the look made `passed` after the one before: what the server
    /// answered the old version since it is back.
    ///
    /// One wrong mark stays possible: when the way to register was down for
    /// the new version and returns during these minutes, the old version gets
    /// in and the new one is blamed. That is rare, and "Update now" and the
    /// next release both get past the mark.
    pub fn look(
        &mut self,
        passed: Duration,
        accepted: bool,
        rejected: bool,
    ) -> Option<(Back, &'static str)> {
        self.waited += passed;
        if accepted {
            let reason = if self.new_rejected { REJECTED_ALONE } else { UNREGISTERED };
            return Some((Back::Failed, reason));
        }
        if rejected {
            return Some((Back::NoVerdict, DEVICE_REJECTED));
        }
        (self.waited >= self.limit).then_some((Back::NoVerdict, NOBODY_REGISTERS))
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
        rejected: false,
        server: true,
    };

    /// Shows the judge looks until it has a verdict, and after how long.
    fn judge(look: impl Fn(u64) -> Look) -> (Verdict, u64) {
        let mut judge = Judge::new(Limits::default());
        for n in 1..10_000 {
            let secs = n * TICK.as_secs();
            if let Some(verdict) = judge.look(TICK, TICK * n as u32, look(secs)) {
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
    fn a_service_an_administrator_stopped_is_judged_once_it_runs_again() {
        // Far over the limit of the whole trial
        let again = 2 * 60 * 60;
        let stopped = |at| (10..again).contains(&at);
        let (verdict, secs) = judge(|at| Look {
            service: if stopped(at) { Service::Stopped } else { Service::Up },
            accepted: at >= again + 30,
            ..UP
        });
        assert_eq!((verdict, secs), (Verdict::Healthy, again + 45));
        // A new version that doesn't work still goes back then
        let (verdict, secs) = judge(|at| Look {
            service: if stopped(at) { Service::Stopped } else { Service::Down },
            ..UP
        });
        assert_eq!((verdict, secs), (Verdict::Back(Back::Failed, NOT_RUNNING), again + 55));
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
    fn a_registration_the_server_refuses_asks_the_old_version_at_once() {
        let (verdict, secs) = judge(|at| Look { rejected: at >= 10, ..UP });
        assert_eq!((verdict, secs), (Verdict::Back(Back::AskOld, REJECTED), 10));
        // The API can be away while the ID server answers
        let (verdict, _) = judge(|_| Look { rejected: true, server: false, ..UP });
        assert_eq!(verdict, Verdict::Back(Back::AskOld, REJECTED));
    }

    /// The word of a refusal stays when the loop that registers starts again.
    #[test]
    fn a_registration_taken_after_a_refusal_counts() {
        let taken = Look { accepted: true, rejected: true, ..UP };
        assert_eq!(judge(|_| taken).0, Verdict::Healthy);
        let mut probe = Probe::new(Limits::default(), REJECTED);
        assert_eq!(probe.look(TICK, true, true), Some((Back::Failed, REJECTED_ALONE)));
    }

    #[test]
    fn silence_for_five_minutes_asks_the_old_version_and_marks_nothing() {
        assert_eq!(judge(|_| UP), (Verdict::Back(Back::AskOld, SILENCE), 300));
    }

    /// The new version went back for `why`. The server takes the old one
    /// after `taken` seconds and refuses it after `refused`, or never.
    fn probe(why: &str, taken: Option<u64>, refused: Option<u64>) -> ((Back, &'static str), u64) {
        let mut probe = Probe::new(Limits::default(), why);
        for n in 1..10_000 {
            let secs = n * TICK.as_secs();
            let by = |at: Option<u64>| at.map_or(false, |at| secs >= at);
            if let Some(answer) = probe.look(TICK, by(taken), by(refused)) {
                return (answer, secs);
            }
        }
        panic!("no answer");
    }

    #[test]
    fn the_old_version_registers_so_the_new_one_failed() {
        assert_eq!(probe(SILENCE, Some(20), None), ((Back::Failed, UNREGISTERED), 20));
        // In the last moment too
        assert_eq!(probe(SILENCE, Some(180), None).0, (Back::Failed, UNREGISTERED));
    }

    #[test]
    fn a_refusal_of_the_new_version_alone_failed_it() {
        assert_eq!(probe(REJECTED, Some(20), None), ((Back::Failed, REJECTED_ALONE), 20));
    }

    #[test]
    fn a_refusal_of_both_is_about_the_device_and_ends_the_question() {
        for why in [REJECTED, SILENCE] {
            assert_eq!(probe(why, None, Some(10)), ((Back::NoVerdict, DEVICE_REJECTED), 10));
        }
    }

    #[test]
    fn the_old_version_doesnt_register_either_so_it_was_the_server() {
        for why in [REJECTED, SILENCE] {
            assert_eq!(probe(why, None, None), ((Back::NoVerdict, NOBODY_REGISTERS), 180));
        }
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
        assert_eq!((verdict, secs), (Verdict::Back(Back::AskOld, SILENCE), 895));
    }

    /// After how many seconds a new watcher ends a trial that began `age` ago.
    fn ends_after(age: u64) -> u64 {
        let mut judge = Judge::new(Limits::default());
        let away = Look { server: false, ..UP };
        (1..10_000)
            .map(|n| n * TICK.as_secs())
            .find(|at| judge.look(TICK, Duration::from_secs(age + at), away).is_some())
            .expect("an end")
    }

    #[test]
    fn the_limit_counts_from_the_start_of_the_trial_whatever_the_watcher_saw() {
        assert_eq!(ends_after(1200), 600);
        // Long over, as after a night without power: the service gets a minute
        assert_eq!(ends_after(100_000), 60);
    }

    #[test]
    fn a_clock_that_was_set_back_ends_it_too() {
        let mut judge = Judge::new(Limits::default());
        let away = Look { server: false, ..UP };
        let ends = (1..10_000).find(|_| judge.look(TICK, Duration::ZERO, away).is_some());
        assert_eq!(ends, Some(1800 / TICK.as_secs()));
    }
}
