//! `neodesk --update-verify`: the version before an update watches the new
//! one and decides whether it stays.
//!
//! It runs as a unit of its own (systemd.rs), from the backup, so neither a
//! new version that is broken nor a restart of the computer takes the judge
//! away. It never registers with the server, whose device and sequence
//! numbers belong to the running service. It reads what that service wrote
//! down, looks whether it runs, and asks the server whether it is there.
//!
//! A new version that isn't registered doesn't say whose fault that is: the
//! way to register can be down, and a refusal can be about the device. The old
//! version then comes back first, and what the server answers it decides about
//! the new one ([`ask_old`]).
//!
//! Every step can be repeated: after a power loss systemd starts it again,
//! and it goes on from what the disk says. What it only writes down for that
//! or for the console may fail, as on a full /var: a broken version goes back
//! all the same.

use super::{
    judge::{Judge, Limits, Look, Probe, Service, Verdict},
    server_answers,
    systemd::{self, SERVICE},
    trial::{self, Answer, Back, Live, Place, State, Trial},
};
use hbb_common::{log, ResultType};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_secs(2);
/// Before the service is told to restart once more.
const RESTART_EVERY: Duration = Duration::from_secs(60);
/// How often a record that doesn't read is read again.
const READ_AGAIN: Duration = Duration::from_secs(30);
/// How often the server is asked.
const ASK_EVERY: Duration = Duration::from_secs(15);

fn ready_file(place: &Place) -> PathBuf {
    place.data.join("watching")
}

/// Whether the watcher of this trial runs: it says so itself.
pub(super) fn is_ready(place: &Place, trial: &Trial) -> bool {
    fs::read_to_string(ready_file(place)).map_or(false, |said| said == trial.number)
}

pub(super) fn forget(place: &Place) -> ResultType<()> {
    trial::remove(&ready_file(place))
}

/// What the watcher can do without.
fn may_fail(what: &str, done: ResultType<()>) {
    if let Err(err) = done {
        log::warn!("{what}: {err:#}");
    }
}

/// The record of the trial, None when it is over. While it doesn't read
/// nobody can say what to do: everything stays as it is, above all the backup,
/// which a person can put back by hand.
fn record(place: &Place) -> Option<Trial> {
    loop {
        match trial::read_trial(place) {
            Ok(trial) => return trial,
            Err(err) => trial::note_damaged(place, &err),
        }
        std::thread::sleep(READ_AGAIN);
    }
}

pub fn run() -> ResultType<()> {
    let place = Place::system();
    let limits = super::limits();
    let Some(trial) = record(&place) else {
        return clean_up(&place);
    };
    if !is_ready(&place, &trial) {
        let said = trial::write_durable(&ready_file(&place), trial.number.as_bytes(), 0o600);
        may_fail("The updater doesn't hear of the watcher", said);
    }
    // The updater has the lock until its swap is done, or until it is gone
    let _lock = loop {
        match trial::lock(&place)? {
            Some(lock) => break lock,
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let live = trial::live(&place, &trial)?;
    // First of all, also on the way back: a program that apt or a person
    // installed meanwhile is never replaced by the backup
    if live == Live::Other || !super::is_portable() {
        return stand_down(&place);
    }
    if let Some(back) = trial.back {
        return go_back(&place, trial, back, limits);
    }
    match live {
        Live::Old => {
            log::info!("{} is installed, there is nothing to undo", trial.from);
            // Put back by a watcher that could not write that down
            if systemd::service(&place).map_or(false, |(_, _, outdated)| outdated) {
                systemd::systemctl(&["restart", SERVICE])?;
            }
            trial::write_state(&place, &State::new("idle", "", ""));
            return finish(&place);
        }
        Live::New | Live::Other => {}
    }
    // What the updater didn't get to
    may_fail("The new units", trial::commit_units(&place, &trial));
    trial::restore_labels(&place, &trial);
    may_fail("The new units", systemd::reload());
    match watch(&place, &trial, limits) {
        Some(Verdict::Healthy) => {
            log::info!("{} runs and the server took it", trial.to);
            trial::write_state(&place, &State::new("idle", "", ""));
            finish(&place)
        }
        Some(Verdict::Back(back, reason)) => {
            log::error!("{} goes back to {}: {reason}", trial.to, trial.from);
            let mut trial = trial;
            trial.back = Some(back);
            trial.reason = reason.to_owned();
            // From here on a restart goes on with the way back. Without the
            // note it judges once more
            may_fail("The way back isn't noted", trial::write_trial(&place, &trial));
            go_back(&place, trial, back, limits)
        }
        None => stand_down(&place),
    }
}

/// Which file is at `BIN`: every install puts another one there.
fn installed(place: &Place) -> Option<(u64, u64)> {
    fs::metadata(&place.bin).map(|found| (found.dev(), found.ino())).ok()
}

/// Looks until there is a verdict. None when another program was installed
/// meanwhile, by a person or by a package.
fn watch(place: &Place, trial: &Trial, limits: Limits) -> Option<Verdict> {
    let judged = installed(place);
    let mut judge = Judge::new(limits);
    let mut last = Instant::now();
    let mut asked: Option<(Instant, bool)> = None;
    let mut told: Option<Instant> = None;
    let mut restarts_before: Option<u32> = None;
    loop {
        if installed(place) != judged || !super::is_portable() {
            return None;
        }
        let (mut service, mut restarts, outdated) = seen(place);
        let tell = match told {
            // It still runs the old program, or it ended before it got here
            None => outdated || service == Service::Down,
            Some(at) => outdated && at.elapsed() >= RESTART_EVERY,
        };
        if tell {
            told = Some(Instant::now());
            log::info!("Restarting {SERVICE} for {}", trial.to);
            if let Err(err) = systemd::systemctl(&["restart", SERVICE]) {
                log::warn!("{err}");
            }
            restarts_before = None;
            (service, restarts, _) = seen(place);
        }
        // Counted from the first look: the old version may have had some
        let restarts = restarts.map_or(0, |now| {
            let before = restarts_before.map_or(now, |before| before.min(now));
            restarts_before = Some(before);
            now - before
        });
        let said = |answer| service == Service::Up && says(place, trial, &trial.to, answer);
        let (accepted, rejected) = (said(Answer::Accepted), said(Answer::Rejected));
        let server = match asked {
            Some((at, answer)) if at.elapsed() < ASK_EVERY => answer,
            _ if accepted || rejected => true,
            _ => {
                let answer = server_answers();
                asked = Some((Instant::now(), answer));
                answer
            }
        };
        let passed = last.elapsed();
        last = Instant::now();
        let look = Look {
            service,
            restarts,
            accepted,
            rejected,
            server,
        };
        if let Some(verdict) = judge.look(passed, trial.age(), look) {
            log::info!("{look:?} after {:?}, the trial began {:?} ago", judge.waited, trial.age());
            return Some(verdict);
        }
        std::thread::sleep(TICK);
    }
}

/// The service, its restarts and whether it runs another program than `BIN`.
/// When systemd doesn't say, that is no word against the version.
fn seen(place: &Place) -> (Service, Option<u32>, bool) {
    match systemd::service(place) {
        Ok((service, restarts, outdated)) => (service, Some(restarts), outdated),
        Err(err) => {
            log::warn!("{err:#}");
            (Service::Starting, None, false)
        }
    }
}

/// Whether the service that runs now, of `version`, wrote this answer.
fn says(place: &Place, trial: &Trial, version: &str, answer: Answer) -> bool {
    trial::read_answer(place, trial, version, answer)
        .map_or(false, |word| systemd::runs_bin(place, word.pid))
}

/// The old version runs again and registers on its own. None when another
/// program was installed meanwhile.
fn ask_old(place: &Place, trial: &Trial, limits: Limits) -> Option<(Back, &'static str)> {
    let old = installed(place);
    let mut probe = Probe::new(limits, &trial.reason);
    let mut last = Instant::now();
    loop {
        std::thread::sleep(TICK);
        if installed(place) != old || !super::is_portable() {
            return None;
        }
        let said = |answer| says(place, trial, &trial.from, answer);
        let (accepted, rejected) = (said(Answer::Accepted), said(Answer::Rejected));
        let passed = last.elapsed();
        last = Instant::now();
        if let Some(answer) = probe.look(passed, accepted, rejected) {
            return Some(answer);
        }
    }
}

/// Also after an interruption: what is done already isn't done again, and an
/// old version that runs again keeps its sessions.
fn go_back(place: &Place, mut trial: Trial, mut back: Back, limits: Limits) -> ResultType<()> {
    if trial::live(place, &trial)? != Live::Old {
        trial::restore_bin(place, &trial)?;
    }
    let units = trial::restore_units(place, &trial);
    trial::restore_labels(place, &trial);
    may_fail("The old units", systemd::reload());
    // Before the old version starts: it tells the console
    if back != Back::AskOld {
        settle(place, &trial, back);
    }
    super::test_step("restored");
    if seen(place).0 != Service::Up {
        systemd::systemctl(&["restart", SERVICE])?;
    }
    log::info!("{} is back", trial.from);
    if units.is_err() {
        // The program that ended gave its space back
        may_fail("The old units", trial::restore_units(place, &trial).and_then(|_| systemd::reload()));
    }
    if back == Back::AskOld {
        let Some((answer, reason)) = ask_old(place, &trial, limits) else {
            return stand_down(place);
        };
        log::info!("Asked {}: {reason}", trial.from);
        (back, trial.back, trial.reason) = (answer, Some(answer), reason.to_owned());
        may_fail("The answer isn't noted", trial::write_trial(place, &trial));
        settle(place, &trial, back);
    }
    trial::end_trial(place)?;
    forget(place)?;
    // Once more: on a full disk only the files that just went made room
    settle(place, &trial, back);
    systemd::remove_watcher(place)
}

/// Keeps how it ended, for the next look and for the console.
fn settle(place: &Place, trial: &Trial, back: Back) {
    let state = if back == Back::Failed {
        may_fail("The failed version isn't noted", trial::note_failed(place, &trial.to));
        "failed"
    } else {
        "rolled_back"
    };
    trial::write_state(place, &State::new(state, &trial.to, &trial.reason));
}

/// Somebody else looks after the program now, such as apt after a deb was
/// installed: nothing of the update may touch it any more.
fn stand_down(place: &Place) -> ResultType<()> {
    log::info!("Another program was installed meanwhile, the update check ends");
    trial::write_state(place, &State::new("idle", "", ""));
    finish(place)
}

fn finish(place: &Place) -> ResultType<()> {
    trial::end_trial(place)?;
    clean_up(place)
}

fn clean_up(place: &Place) -> ResultType<()> {
    forget(place)?;
    systemd::remove_watcher(place)
}
