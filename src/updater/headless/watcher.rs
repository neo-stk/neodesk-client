//! `neodesk --update-verify`: the version before an update watches the new
//! one and decides whether it stays.
//!
//! It runs as a unit of its own (systemd.rs), from the backup, so neither a
//! new version that is broken nor a restart of the computer takes the judge
//! away. It never registers with the server, whose device and sequence
//! numbers belong to the running service. It reads what that service wrote
//! down, looks whether it runs, and asks the server whether it is there.
//!
//! Every step can be repeated: after a power loss systemd starts it again,
//! and it goes on from what the disk says.

use super::{
    judge::{Judge, Limits, Look, Service, Verdict},
    server_answers,
    systemd::{self, SERVICE},
    trial::{self, Back, Live, Place, State, Trial},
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
/// How often the server is asked.
const ASK_EVERY: Duration = Duration::from_secs(15);

fn ready_file(place: &Place) -> PathBuf {
    place.data.join("watching")
}

fn waited_file(place: &Place) -> PathBuf {
    place.data.join("waited")
}

/// Whether the watcher of this trial runs: it says so itself.
pub(super) fn is_ready(place: &Place, trial: &Trial) -> bool {
    fs::read_to_string(ready_file(place)).map_or(false, |said| said == trial.number)
}

pub(super) fn forget(place: &Place) -> ResultType<()> {
    trial::remove(&ready_file(place))?;
    trial::remove(&waited_file(place))
}

pub fn run() -> ResultType<()> {
    let place = Place::system();
    let limits = super::limits();
    let trial = match trial::read_trial(&place) {
        Ok(Some(trial)) => trial,
        Ok(None) => return clean_up(&place),
        Err(err) => {
            // Every version at BIN is whole, but which one it is can't be told
            log::error!("{err}. The installed version stays.");
            trial::write_state(&place, &State::new("failed", "", "the update's record was damaged"));
            return finish(&place);
        }
    };
    if !is_ready(&place, &trial) {
        trial::write_durable(&ready_file(&place), trial.number.as_bytes(), 0o600)?;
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
        return go_back(&place, trial, back);
    }
    match live {
        Live::Old => {
            log::info!("The update to {} stopped before the swap, nothing to undo", trial.to);
            trial::write_state(&place, &State::new("idle", "", ""));
            return finish(&place);
        }
        Live::New | Live::Other => {}
    }
    // What the updater didn't get to
    trial::commit_units(&place, &trial)?;
    trial::restore_labels(&place, &trial);
    systemd::systemctl(&["daemon-reload"])?;
    match watch(&place, &trial, limits)? {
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
            // From here on a restart goes on with the way back
            trial::write_trial(&place, &trial)?;
            go_back(&place, trial, back)
        }
        None => stand_down(&place),
    }
}

/// Looks until there is a verdict. None when another program was installed
/// meanwhile, by a person or by a package.
fn watch(place: &Place, trial: &Trial, limits: Limits) -> ResultType<Option<Verdict>> {
    let file = |place: &Place| {
        fs::metadata(&place.bin).map(|found| (found.dev(), found.ino())).ok()
    };
    let judged = file(place);
    let waited = fs::read_to_string(waited_file(place))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    let mut judge = Judge::new(limits, Duration::from_secs(waited));
    let mut last = Instant::now();
    let mut asked: Option<(Instant, bool)> = None;
    let mut noted = Instant::now();
    let mut told: Option<Instant> = None;
    let mut restarts_before: Option<u32> = None;
    loop {
        if file(place) != judged || !super::is_portable() {
            return Ok(None);
        }
        let (mut service, mut restarts, outdated) = systemd::service(place)?;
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
            (service, restarts, _) = systemd::service(place)?;
        }
        // Counted from the first look: the old version may have had some
        let before = restarts_before.map_or(restarts, |before| before.min(restarts));
        restarts_before = Some(before);
        let accepted = service == Service::Up
            && trial::read_accepted(place, trial)
                .map_or(false, |accepted| systemd::runs_bin(place, accepted.pid));
        let server = match asked {
            Some((at, answer)) if at.elapsed() < ASK_EVERY => answer,
            _ if accepted => true,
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
            restarts: restarts - before,
            accepted,
            server,
        };
        if let Some(verdict) = judge.look(passed, look) {
            log::info!("{look:?} after {:?}", judge.waited);
            return Ok(Some(verdict));
        }
        if noted.elapsed() >= ASK_EVERY {
            noted = Instant::now();
            let waited = judge.waited.as_secs().to_string();
            trial::write_durable(&waited_file(place), waited.as_bytes(), 0o600)?;
        }
        std::thread::sleep(TICK);
    }
}

fn go_back(place: &Place, trial: Trial, back: Back) -> ResultType<()> {
    if back == Back::Failed {
        trial::note_failed(place, &trial.to)?;
    }
    trial::roll_back(place, &trial)?;
    trial::restore_labels(place, &trial);
    systemd::systemctl(&["daemon-reload"])?;
    // Before the old version starts: it tells the console
    let state = match back {
        Back::Failed => "failed",
        Back::NoVerdict => "rolled_back",
    };
    trial::write_state(place, &State::new(state, &trial.to, &trial.reason));
    super::test_step("restored");
    systemd::systemctl(&["restart", SERVICE])?;
    log::info!("{} is back", trial.from);
    finish(place)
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
