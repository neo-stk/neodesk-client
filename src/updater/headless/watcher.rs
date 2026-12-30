//! `neodesk --update-verify`: the version before an update watches the new
//! one and decides whether it stays.
//!
//! It runs as a unit of its own (systemd.rs), on Windows as a service of its
//! own (scm.rs), from the backup, so neither a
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
//! On Windows it also puts the new version in place, once the service hands
//! over ([`hand_over`]): nobody can replace a program that runs.
//!
//! Every step can be repeated: after a power loss the system starts it again,
//! and it goes on from what the disk says. What it only writes down for that
//! or for the console may fail, as on a full /var: a broken version goes back
//! all the same.

use super::{
    disk,
    judge::{Judge, Limits, Look, Probe, Service, Verdict},
    server_answers,
    service::{self, SERVICE},
    trial::{self, Answer, Back, Live, Place, State, Trial},
};
use hbb_common::{log, ResultType};
use std::{
    fs,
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
/// How often it is asked before the swap, and the wait in between.
const REACH_TRIES: u32 = 3;
const REACH_AGAIN: Duration = Duration::from_secs(3);

fn ready_file(place: &Place) -> PathBuf {
    place.data.join("watching")
}

/// Whether the watcher of this trial runs: it says so itself.
pub(super) fn is_ready(place: &Place, trial: &Trial) -> bool {
    fs::read_to_string(ready_file(place)).map_or(false, |said| said == trial.number)
}

fn cut_off_file(place: &Place) -> PathBuf {
    place.data.join("cut-off")
}

/// Whether the watcher of this trial runs and can't reach the server.
pub(super) fn is_cut_off(place: &Place, trial: &Trial) -> bool {
    fs::read_to_string(cut_off_file(place)).map_or(false, |said| said == trial.number)
}

/// Whether the server answers this program, which runs from the backup: a
/// firewall may let only the installed one out.
fn reaches_server() -> bool {
    (0..REACH_TRIES).any(|attempt| {
        if attempt > 0 {
            std::thread::sleep(REACH_AGAIN);
        }
        server_answers()
    })
}

pub(super) fn forget(place: &Place) -> ResultType<()> {
    disk::remove(&cut_off_file(place))?;
    #[cfg(windows)]
    disk::remove(&hand_over_file(place))?;
    disk::remove(&ready_file(place))
}

#[cfg(windows)]
fn hand_over_file(place: &Place) -> PathBuf {
    place.data.join("handed-over.json")
}

/// The service's word that the swap may begin: it takes no session any more
/// and just looked whether the update is still allowed. It holds only while
/// that process runs, and not for long.
#[cfg(windows)]
pub(super) fn hand_over(place: &Place, trial: &Trial) -> ResultType<()> {
    let word = trial::Answered {
        trial: trial.number.clone(),
        version: trial.from.clone(),
        pid: std::process::id(),
        at: hbb_common::get_time() / 1000,
    };
    disk::write_durable(&hand_over_file(place), &serde_json::to_vec(&word)?, 0o600)
}

/// The word for this trial, whether it still holds or not.
#[cfg(windows)]
fn handed_over(place: &Place, trial: &Trial) -> Option<trial::Answered> {
    let word: trial::Answered = serde_json::from_slice(&disk::read(&hand_over_file(place)).ok()?).ok()?;
    (word.trial == trial.number).then_some(word)
}

/// Whether the word `at` still holds at `now` for a process that began at
/// `started`: one that has its number after a restart of the computer began
/// later.
#[cfg(windows)]
fn holds(at: i64, now: i64, started: Option<i64>) -> bool {
    /// The watcher waits for the word, so it takes it at once
    const HOLDS: i64 = 60;
    (0..HOLDS).contains(&(now - at)) && started.map_or(false, |started| started <= at)
}

/// Puts the new version in place when the service handed over. An error leaves
/// the old one there.
#[cfg(windows)]
fn swap(place: &Place, trial: &Trial, word: &trial::Answered) -> ResultType<bool> {
    let now = hbb_common::get_time() / 1000;
    if !service::runs_bin(place, word.pid) || !holds(word.at, now, service::started_at(word.pid)) {
        return Ok(false);
    }
    if trial::sha256_of(&place.new_bin())? != trial.to_sha256 {
        hbb_common::bail!("the new program is damaged");
    }
    log::info!("Putting {} in place", trial.to);
    trial::commit(place, trial)?;
    Ok(true)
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
    if !is_ready(&place, &trial) && super::is_portable() {
        // Until the swap the updater can still leave it. Afterwards the new
        // version is judged with or without the server
        let before = trial.back.is_none() && trial::live(&place, &trial)? == Live::Old;
        let file = if before && !reaches_server() {
            log::error!("The server doesn't answer the updater's program");
            cut_off_file(&place)
        } else {
            ready_file(&place)
        };
        let said = disk::write_durable(&file, trial.number.as_bytes(), 0o600);
        may_fail("The updater doesn't hear of the watcher", said);
    }
    // The updater has the lock until its swap is done, or until it is gone
    let _lock = loop {
        match disk::lock(&place)? {
            Some(lock) => break lock,
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let install = disk::install_lock(&place)?;
    if !super::is_portable() {
        drop(install);
        return stand_down(&place);
    }
    #[cfg_attr(target_os = "linux", allow(unused_mut))]
    let mut live = trial::live(&place, &trial)?;
    // First of all, also on the way back: a program that apt or a person
    // installed meanwhile is never replaced by the backup
    if live == Live::Other {
        drop(install);
        return stand_down(&place);
    }
    if let Some(back) = trial.back {
        drop(install);
        return go_back(&place, trial, back, limits);
    }
    #[cfg(windows)]
    if let Some(word) = handed_over(&place, &trial).filter(|_| live == Live::Old) {
        // Whoever stops the watcher waits until the service runs again
        let _busy = service::busy();
        let swapped = swap(&place, &trial, &word);
        if let Err(err) = &swapped {
            log::error!("{} can't be put in place: {err:#}", trial.to);
        }
        // Also after a watcher that was ended between the stop and the swap
        if seen(&place).0 != Service::Up {
            may_fail("The service doesn't start", service::restart());
        }
        live = trial::live(&place, &trial)?;
        if live == Live::Old {
            drop(install);
            match swapped {
                Err(err) => super::cant_install(&place, &trial.to, &err),
                Ok(_) => trial::write_state(&place, &State::new("idle", "", "")),
            }
            return finish(&place);
        }
        super::test_step("committed");
    }
    match live {
        Live::Old => {
            drop(install);
            log::info!("{} is installed, there is nothing to undo", trial.from);
            // Put back by a watcher that could not write that down
            if service::service(&place).map_or(false, |(_, _, outdated)| outdated) {
                service::restart()?;
            }
            trial::write_state(&place, &State::new("idle", "", ""));
            return finish(&place);
        }
        #[cfg(windows)]
        Live::Gone => {
            drop(install);
            let back = Back::Failed;
            let mut trial = trial;
            (trial.back, trial.reason) = (Some(back), super::judge::NOT_RUNNING.to_owned());
            log::error!("There is no program any more, {} goes back to {}", trial.to, trial.from);
            may_fail("The way back isn't noted", trial::write_trial(&place, &trial));
            return go_back(&place, trial, back, limits);
        }
        Live::New | Live::Other => {}
    }
    // What the updater didn't get to
    may_fail("The new units", trial::commit_units(&place, &trial));
    disk::settle_rights(&place, &trial);
    drop(install);
    may_fail("The new units", service::reload());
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

/// Whether the service is told to restart for the version on trial. `told`:
/// how long ago it was told already.
fn tells(service: Service, outdated: bool, told: Option<Duration>) -> bool {
    match told {
        // It still runs the old program, or it ended before it got here
        None => outdated || service == Service::Down,
        Some(ago) => outdated && ago >= RESTART_EVERY,
    }
}

/// Whether the version that is back has to be started. Not when an
/// administrator stopped the service.
fn starts_old(service: Service) -> bool {
    !matches!(service, Service::Up | Service::Stopped)
}

/// Whether the program is another file than `before`: every install puts
/// another one there. On Windows a scanner may also take it away, which is no
/// install: the service is down then, and the old version comes back.
fn replaced(place: &Place, before: Option<disk::Id>) -> bool {
    let now = disk::id(&place.bin);
    now != before && !(cfg!(windows) && now.is_none())
}

/// Looks until there is a verdict. None when another program was installed
/// meanwhile, by a person or by a package.
fn watch(place: &Place, trial: &Trial, limits: Limits) -> Option<Verdict> {
    let judged = disk::id(&place.bin);
    let mut judge = Judge::new(limits);
    let mut last = Instant::now();
    let mut asked: Option<(Instant, bool)> = None;
    let mut told: Option<Instant> = None;
    let mut restarts_before: Option<u32> = None;
    let mut stopped = false;
    loop {
        if replaced(place, judged) || !super::is_portable() {
            return None;
        }
        let (mut service, mut restarts, outdated) = seen(place);
        if tells(service, outdated, told.map(|at| at.elapsed())) {
            told = Some(Instant::now());
            log::info!("Restarting {SERVICE} for {}", trial.to);
            if let Err(err) = service::restart() {
                log::warn!("{err:#}");
                if cfg!(windows) {
                    // A scanner that holds the program lets it go in a moment,
                    // and Windows doesn't try again a start that failed
                    told = None;
                }
            }
            restarts_before = None;
            (service, restarts, _) = seen(place);
        }
        if stopped != (service == Service::Stopped) {
            stopped = !stopped;
            log::info!("{SERVICE} {}", if stopped { "was stopped, the check waits" } else { "is started again" });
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
            _ if stopped => false,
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
/// When the system doesn't say, that is no word against the version.
fn seen(place: &Place) -> (Service, Option<u32>, bool) {
    match service::service(place) {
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
        .map_or(false, |word| service::runs_bin(place, word.pid))
}

/// The old version runs again and registers on its own. None when another
/// program was installed meanwhile.
fn ask_old(place: &Place, trial: &Trial, limits: Limits) -> Option<(Back, &'static str)> {
    let old = disk::id(&place.bin);
    let mut probe = Probe::new(limits, &trial.reason);
    let mut last = Instant::now();
    loop {
        std::thread::sleep(TICK);
        if replaced(place, old) || !super::is_portable() {
            return None;
        }
        // The version before can't register while the service is stopped
        if seen(place).0 == Service::Stopped {
            last = Instant::now();
            continue;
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
    #[cfg(windows)]
    let busy = service::busy();
    let install = disk::install_lock(place)?;
    if !super::is_portable() {
        drop(install);
        return stand_down(place);
    }
    match trial::live(place, &trial)? {
        Live::Other => {
            drop(install);
            return stand_down(place);
        }
        Live::New => trial::restore_bin(place, &trial)?,
        #[cfg(windows)]
        Live::Gone => trial::restore_bin(place, &trial)?,
        Live::Old => {}
    }
    let units = trial::restore_units(place, &trial);
    disk::settle_rights(place, &trial);
    drop(install);
    may_fail("The old units", service::reload());
    // Before the old version starts: it tells the console
    if back != Back::AskOld {
        settle(place, &trial, back);
    }
    super::test_step("restored");
    if starts_old(seen(place).0) {
        service::restart()?;
    }
    #[cfg(windows)]
    drop(busy);
    log::info!("{} is back", trial.from);
    if units.is_err() {
        let install = disk::install_lock(place)?;
        if !super::is_portable() {
            drop(install);
            return stand_down(place);
        }
        // The program that ended gave its space back
        let restored = trial::restore_units(place, &trial);
        drop(install);
        may_fail("The old units", restored.and_then(|_| service::reload()));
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
    service::remove_watcher(place)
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
pub(super) fn stand_down(place: &Place) -> ResultType<()> {
    #[cfg(target_os = "linux")]
    let known = super::is_portable() || super::is_packaged();
    #[cfg(windows)]
    let known = true;
    stand_down_with(place, known)
}

pub(super) fn stand_down_with(place: &Place, known_owner: bool) -> ResultType<()> {
    if !known_owner {
        hbb_common::bail!("the installation's owner is unknown, keeping the backup");
    }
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
    service::remove_watcher(place)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_an_administrator_stopped_is_not_started() {
        // Right after the swap, and when the version before is back
        assert!(!tells(Service::Stopped, false, None));
        assert!(!starts_old(Service::Stopped));
        // One that ended by itself is, or nobody reaches the computer any more
        assert!(tells(Service::Down, false, None));
        assert!(starts_old(Service::Down) && starts_old(Service::Starting));
        assert!(!starts_old(Service::Up), "it keeps its sessions");
        // Still the old program
        assert!(tells(Service::Starting, true, None));
        assert!(!tells(Service::Starting, true, Some(Duration::from_secs(5))));
    }

    #[cfg(windows)]
    #[test]
    fn the_word_to_swap_ends_with_the_process_that_gave_it() {
        assert!(holds(1000, 1000, Some(900)) && holds(1000, 1059, Some(1000)));
        assert!(!holds(1000, 1060, Some(900)), "too long ago: sessions may be back");
        assert!(!holds(1000, 999, Some(900)), "the clock was set back");
        assert!(!holds(1000, 1001, None), "the process is gone");
        assert!(!holds(1000, 1030, Some(1020)), "another process with its number");
    }
}
