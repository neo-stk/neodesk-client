//! NeoDesk Headless updates itself: the portable install on Linux and the one
//! of install.ps1 on Windows.
//!
//! It runs in the service's `--server`, as root or SYSTEM, which has the
//! settings, the sessions and the registration at hand. Only a portable
//! install does this, and only while the setting is on ([`may`]); apt and dnf
//! update the packages. What the server says about it, the setting as well as "Update
//! now", counts only while an administrator allows it to manage this computer
//! (server_rights.rs), as for everything else it does with root's rights.
//!
//! A release comes from GitHub, else from the server the computer is joined
//! to, and either way through `release::verified_package`: only the release
//! key decides what is installed. The program is then swapped (trial.rs)
//! and the version before watches the new one (watcher.rs, judge.rs). What
//! depends on the system is in `disk` and `service`: disk_linux.rs and
//! systemd.rs, disk_windows.rs and scm.rs.

#[cfg_attr(target_os = "linux", path = "headless/disk_linux.rs")]
#[cfg_attr(windows, path = "headless/disk_windows.rs")]
mod disk;
mod judge;
#[cfg_attr(target_os = "linux", path = "headless/systemd.rs")]
#[cfg_attr(windows, path = "headless/scm.rs")]
mod service;
#[cfg(feature = "update-test")]
mod test_build;
mod trial;
mod watcher;

#[cfg(windows)]
pub(crate) use service::watch;
pub(crate) use service::WATCH_ARG;
#[cfg(target_os = "linux")]
pub(crate) use watcher::run as watch;

use super::{
    artifact::{HeadlessSource, VerifiedRelease},
    companion::joined_api,
    download::Source,
    release::{update_channel, NewRelease, UpdateChannel},
    schedule::Every,
};
use hbb_common::{
    anyhow::Context,
    bail,
    config::{keys, Config},
    log,
    rendezvous_proto::register_pk_response,
    ResultType,
};
#[cfg(target_os = "linux")]
use std::{
    os::unix::fs::MetadataExt,
    process::{Command, Stdio},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use trial::{Answer, Answered, Back, Live, NotInstalled, Place, State, Trial};

/// The command behind the console's "Update now" ([`answer_update_now`]).
pub(crate) const UPDATE_NOW: &str = "update_now";
/// The ability of a device that takes [`UPDATE_NOW`].
pub(crate) const UPDATE_NOW_CAPABILITY: &str = "headless_update_now_v1";

/// Why an update waits.
const WAITING_TEXT: &str = "a session or a task is open";
/// What a caller hears while an update has the service.
pub(crate) const UPDATING_TEXT: &str =
    "NeoDesk is being updated on this computer. Try again in a few minutes.";
#[cfg(windows)]
use service::is_portable;

/// Says how this install came here (packaging/headless/build-packages.sh).
#[cfg(target_os = "linux")]
const INSTALL_KIND: &str = "/etc/neodesk/install-kind";
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// How often a waiting update looks at the sessions.
const SESSIONS_EVERY: Duration = Duration::from_secs(20);
/// After this long the waiting update looks for a newer release first.
const WAIT_AT_MOST: Duration = Duration::from_secs(6 * 60 * 60);
/// The swap takes seconds. A hold that is older belongs to one that hangs,
/// and the computer has to stay reachable.
const HOLD_AT_MOST: Duration = Duration::from_secs(10 * 60);
/// A new version takes sessions again this long after its watcher is over at
/// the latest, whatever became of the watcher.
const HOLD_AFTER_TRIAL: Duration = Duration::from_secs(5 * 60);
/// A release that can't be put in place is downloaded again after this, in
/// seconds.
const NOT_NOW: i64 = 24 * 60 * 60;
/// The watcher has this long to start and to ask the server a few times.
const READY_AT_MOST: Duration = Duration::from_secs(120);
/// The largest file of a package, unpacked.
const UNPACKED_AT_MOST: u64 = 1024 * 1024 * 1024;

/// Since when an update has the service to itself.
static HOLD: Mutex<Option<Instant>> = Mutex::new(None);
/// The trial whose watcher waits for this process to register: as the new
/// version, or as the old one that is asked whether it can. With the start of
/// this process.
static ON_TRIAL: Mutex<Option<(Trial, Instant)>> = Mutex::new(None);
/// The release that couldn't be put in place, also when the disk takes no note.
static NOT_INSTALLED: Mutex<Option<NotInstalled>> = Mutex::new(None);
/// The release that was called off ([`call_off`]), also when the disk takes no note.
static CALLED_OFF: Mutex<Option<NotInstalled>> = Mutex::new(None);
static ASKED: AtomicBool = AtomicBool::new(false);
/// This process updates its install: the thread that looks at [`ASKED`] runs.
static RUNS: AtomicBool = AtomicBool::new(false);

fn unpoisoned<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|err| err.into_inner())
}

/// Whether new sessions and tasks are refused: from the last look at the
/// sessions until the service stops, and in a new version until the server
/// took it, since that one may have to go again. Both end by themselves.
pub(crate) fn sessions_held() -> bool {
    unpoisoned(&HOLD).map_or(false, |since| since.elapsed() < HOLD_AT_MOST)
        || unpoisoned(&ON_TRIAL).as_ref().map_or(false, |(trial, since)| {
            trial_holds(trial, trial.age(), since.elapsed(), limits().total)
        })
}

/// `age` is the trial's by the clock, `running` how long this process runs: a
/// clock that was set back doesn't keep the sessions out.
fn trial_holds(trial: &Trial, age: Duration, running: Duration, total: Duration) -> bool {
    trial.back.is_none() && age.max(running) < total + HOLD_AFTER_TRIAL
}

struct Hold;

impl Hold {
    /// First the hold, then the look at the sessions: one that comes in
    /// between sees the hold, one from before is seen.
    fn take() -> Option<Hold> {
        *unpoisoned(&HOLD) = Some(Instant::now());
        let hold = Hold;
        idle().then_some(hold)
    }

    /// Until the service stops.
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        *unpoisoned(&HOLD) = None;
    }
}

/// Nobody has a session, no task runs, and no result or audit record of one
/// would be lost.
fn idle() -> bool {
    waits_for().is_empty()
}

/// What an update waits for now, in the console's words for it.
fn waits_for() -> Vec<&'static str> {
    let over = [
        ("session", super::has_no_active_conns()),
        ("terminal", crate::terminal_service::get_terminal_session_count(true) == 0),
        ("task", crate::fleet::idle()),
        ("audit_record", crate::server::audit_outbox::at_risk() == 0),
    ];
    over.into_iter().filter(|(_, over)| !over).map(|(what, _)| what).collect()
}

#[cfg(target_os = "linux")]
fn is_packaged() -> bool {
    matches!(kind_in(Path::new(INSTALL_KIND)).as_deref(), Some("deb" | "rpm"))
}

#[cfg(target_os = "linux")]
fn is_portable() -> bool {
    kind_in(Path::new(INSTALL_KIND)).as_deref() == Some("portable")
}

/// What the installer wrote. Nothing when somebody else than root could
/// have: an install without the word doesn't update itself.
#[cfg(target_os = "linux")]
fn kind_in(marker: &Path) -> Option<String> {
    let found = fs::symlink_metadata(marker).ok()?;
    let me = unsafe { hbb_common::libc::geteuid() };
    if !found.is_file() || found.uid() != me || found.mode() & 0o022 != 0 {
        return None;
    }
    Some(fs::read_to_string(marker).ok()?.trim().to_owned())
}

/// Off unless the setting says Y: an administrator's own one, or the server's
/// while it is `granted`.
fn switched_on(options: &HashMap<String, String>, granted: bool) -> bool {
    let key = keys::OPTION_ALLOW_HEADLESS_AUTO_UPDATE;
    options.get(key).map_or(false, |value| value == "Y")
        && (granted || !crate::hbbs_http::sync::is_server_managed(options, key))
}

fn can_update(place: &Place) -> bool {
    crate::headless::ENABLED
        && is_portable()
        && (cfg!(windows) || Path::new("/run/systemd/system").is_dir())
        && service::runs_bin(place, std::process::id())
}

/// Whether an update may go on now. Asked again until the swap: the setting
/// and the server's permission can go meanwhile. `asked`: the server asked
/// for it ([`update_now`]).
fn may(place: &Place, asked: bool) -> bool {
    let granted = crate::server_rights::granted();
    can_update(place) && (asked && granted || switched_on(&Config::get_options(), granted))
}

/// The version to install: the newest, unless it failed here before. A
/// person who asks gets that one too.
fn wanted<'a>(newest: &'a str, failed: Option<&str>, asked: bool) -> Option<&'a str> {
    (asked || failed != Some(newest)).then_some(newest)
}

/// "Update now": looks at once, whatever the setting says and also at a
/// version that failed. Still waits for the sessions. Err is what the server
/// hears when no administrator allowed it to manage this computer.
fn update_now() -> Result<(), &'static str> {
    if crate::server_rights::withheld() {
        return Err(crate::server_rights::why_withheld());
    }
    ASKED.store(true, Ordering::SeqCst);
    Ok(())
}

/// The ability for the console's button: only where the updater runs, and only
/// for a server that is allowed to ask for it.
pub(crate) fn update_now_capability() -> Option<&'static str> {
    (RUNS.load(Ordering::SeqCst) && crate::server_rights::granted()).then_some(UPDATE_NOW_CAPABILITY)
}

/// Takes [`UPDATE_NOW`] and says how it stands. How it goes on is in the
/// heartbeat ([`report`]).
pub(crate) fn answer_update_now() -> Value {
    if !RUNS.load(Ordering::SeqCst) {
        return json!({"status": "unsupported", "code": "no_self_update"});
    }
    if let Err(why) = update_now() {
        return json!({"status": "permission_denied", "code": "not_elevated", "reason": why});
    }
    taken(&waits_for(), sessions_held())
}

/// The request counts from here on, so it is `queued` for every server: those
/// before "Update now" take a status they don't know for an error.
fn taken(waits_for: &[&str], updating: bool) -> Value {
    if !waits_for.is_empty() {
        return json!({"status": "queued", "state": "waiting", "reason": WAITING_TEXT, "waits_for": waits_for});
    }
    json!({"status": "queued", "state": if updating { "updating" } else { "started" }})
}

/// Whether the joined server answers that it is well, at the address and in
/// the way the Companion's updates use. Asks as anybody could: no device, no
/// key, no number.
fn server_answers() -> bool {
    let ask = || -> ResultType<bool> {
        let api = joined_api();
        if api.is_empty() {
            bail!("no server is set");
        }
        let url = format!("{api}/api/health");
        let answer = Source::Server
            .client(&url)?
            .get(&url)
            .timeout(Duration::from_secs(10))
            .send()?;
        Ok(answer.status().is_success()
            && answer.json::<Value>()?["status"] == "ok")
    };
    ask().unwrap_or_else(|err| {
        log::info!("The server doesn't answer: {err}");
        false
    })
}

/// Whether the ID server has this device now.
fn registered() -> bool {
    hbb_common::config::get_online_state() > 0
}

/// What the heartbeat tells the console.
pub(crate) fn report() -> Value {
    json!(trial::read_state(&Place::system()))
}

fn tell_watcher(trial: &Trial, answer: Answer) -> bool {
    let word = Answered {
        trial: trial.number.clone(),
        version: crate::VERSION.to_owned(),
        pid: std::process::id(),
        at: hbb_common::get_time() / 1000,
    };
    match trial::write_answer(&Place::system(), answer, &word) {
        Ok(()) => {
            log::info!("Registration of {}: {answer:?}, update {}", crate::VERSION, trial.number);
            true
        }
        Err(err) => {
            log::error!("The update check doesn't hear of the registration: {err}");
            false
        }
    }
}

/// What an answer to RegisterPk says to the watcher. `asked`: this process
/// has one out that isn't answered yet, so a repeated or stray answer says
/// nothing.
fn answer_of(asked: bool, result: Option<register_pk_response::Result>) -> Option<Answer> {
    match result {
        Some(register_pk_response::Result::OK) if asked => Some(Answer::Accepted),
        // Refused in so many words, which is more than no answer
        Some(register_pk_response::Result::NOT_SUPPORT) if asked => Some(Answer::Rejected),
        _ => None,
    }
}

/// The ID server answered this device's RegisterPk. In a trial that is what
/// the watcher waits for.
pub(crate) fn note_answer(asked: bool, result: Option<register_pk_response::Result>) {
    let mut on_trial = unpoisoned(&ON_TRIAL);
    let (Some((trial, _)), Some(answer)) = (on_trial.as_ref(), answer_of(asked, result)) else {
        return;
    };
    match answer {
        Answer::Accepted if tell_watcher(trial, answer) => *on_trial = None,
        // The device registers again, and the next answer is written down
        Answer::Accepted => Config::set_key_confirmed(false),
        // The first time says it
        Answer::Rejected => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.load(Ordering::SeqCst) && tell_watcher(trial, answer) {
                SAID.store(true, Ordering::SeqCst);
            }
        }
    }
}

/// Whether the watcher of `trial` waits for the registration of `version`.
fn waited_for(trial: &Trial, version: &str) -> bool {
    match trial.back {
        None => trial.to == version,
        Some(Back::AskOld) => trial.from == version,
        Some(_) => false,
    }
}

/// Before the service registers.
pub(crate) fn start() {
    if !crate::headless::ENABLED {
        return;
    }
    let place = Place::system();
    match trial::read_trial(&place) {
        Ok(Some(trial)) if is_portable() && waited_for(&trial, crate::VERSION) => {
            // The server has to say yes to this process, not to one before
            Config::set_key_confirmed(false);
            if let Err(err) = trial::forget_answers(&place) {
                log::error!("{err}");
            }
            *unpoisoned(&ON_TRIAL) = Some((trial, Instant::now()));
        }
        Ok(_) => {}
        Err(err) => log::error!("{err}"),
    }
    let spawned = std::thread::Builder::new()
        .name("headless-update".to_owned())
        .spawn(move || run(&place));
    if let Err(err) = spawned {
        log::error!("The updater did not start: {err}");
    }
}

/// The package stopped and disabled the verifier before starting us.
#[cfg(target_os = "linux")]
fn retire_trial(place: &Place) -> ResultType<()> {
    retire_trial_in(place, is_packaged())
}

#[cfg(target_os = "linux")]
fn retire_trial_in(place: &Place, packaged: bool) -> ResultType<()> {
    if !place.data.exists() {
        return Ok(());
    }
    let Some(_lock) = disk::lock(place)? else {
        return Ok(());
    };
    if !packaged {
        return Ok(());
    }
    match trial::read_trial(place)? {
        Some(_) if !service::watcher_installed(place) => watcher::stand_down_with(place, true)?,
        Some(_) => {}
        None => {
            // The service was stopped while waiting for sessions, before
            // there was a trial or verifier. Only the download is left.
            leave(place, &["waiting", "updating"]);
            disk::remove(&place.stage())?;
        }
    }
    Ok(())
}

fn run(place: &Place) {
    if !can_update(place) {
        #[cfg(target_os = "linux")]
        if is_packaged() && service::runs_bin(place, std::process::id()) {
            if let Err(err) = retire_trial(place) {
                log::warn!("The portable update could not be retired: {err:#}");
            }
        }
        log::info!("This install doesn't update itself");
        return;
    }
    RUNS.store(true, Ordering::SeqCst);
    let (first, every) = pace();
    let mut schedule = Every::new(Instant::now(), first, every);
    log::info!(
        "The first look for a new version is in {} s, if updates are on",
        schedule.left(Instant::now()).as_secs()
    );
    let mut stuck = false;
    let mut settled = false;
    // How an update ended that the server asked for stays while updates are off
    let mut was_asked = false;
    loop {
        std::thread::sleep(LOOK_EVERY);
        // One update at a time: the one before is still on trial
        match settle(place) {
            Ok(true) if !settled => {
                settled = true;
                // Where the disk was too full to say how it ended
                leave(place, &["waiting", "updating"]);
            }
            Ok(true) => {}
            Ok(false) => {
                settled = false;
                continue;
            }
            Err(err) => {
                log::warn!("The update before isn't settled: {err}");
                continue;
            }
        }
        let asked = ASKED.swap(false, Ordering::SeqCst);
        if !may(place, asked) {
            leave(place, &["waiting", "updating"]);
            if !was_asked {
                leave(place, &["cannot_update"]);
            }
            continue;
        }
        if !asked && (stuck || !registered() || !schedule.due(Instant::now())) {
            continue;
        }
        was_asked = asked;
        if asked {
            leave(place, &["cannot_update"]);
        }
        // Said once, and not tried again before the next start: that
        // doesn't change while the computer runs
        if let Some(why) = read_only(place) {
            log::error!("This computer can't update itself: {why}");
            trial::write_state(place, &State::new("cannot_update", "", why));
            stuck = true;
            continue;
        }
        stuck = false;
        let channel = update_channel();
        let done = update(place, asked, channel);
        if done.is_ok() && channel != update_channel() && !sessions_held() {
            // Look on the new channel on the next tick, also for Update now.
            if asked {
                ASKED.store(true, Ordering::SeqCst);
            }
            schedule = Every::new(Instant::now(), Duration::ZERO, every);
            continue;
        }
        if let Err(err) = &done {
            log::error!("The update did not go through: {err:#}");
            leave(place, &["waiting", "updating"]);
            // Whoever asked hears why, unless the request still stands
            if asked && !ASKED.load(Ordering::SeqCst) {
                say_why(place, err);
            }
        }
        schedule.tried(Instant::now(), done.is_ok());
    }
}

/// Tells the console why the update it asked for didn't come, unless a step of
/// it has said so already.
fn say_why(place: &Place, err: &hbb_common::anyhow::Error) {
    if trial::read_state(place).state != "cannot_update" {
        trial::write_state(place, &State::new("cannot_update", "", &err.root_cause().to_string()));
    }
}

/// Back to idle from one of `states`. How the last update ended stays.
fn leave(place: &Place, states: &[&str]) {
    if states.contains(&trial::read_state(place).state.as_str()) {
        trial::write_state(place, &State::new("idle", "", ""));
    }
}

/// Windows has no such system.
#[cfg(windows)]
fn read_only(_place: &Place) -> Option<&'static str> {
    None
}

/// The first folder of the install that nobody can write to, as on a system
/// whose /usr is an image.
#[cfg(target_os = "linux")]
fn read_only(place: &Place) -> Option<&'static str> {
    let of = |dir: &Path| {
        let Ok(dir) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
            return false;
        };
        let refused = unsafe { hbb_common::libc::access(dir.as_ptr(), hbb_common::libc::W_OK) } != 0;
        refused
            && std::io::Error::last_os_error().raw_os_error() == Some(hbb_common::libc::EROFS)
    };
    if place.bin.parent().map_or(false, of) {
        return Some("read-only /usr");
    }
    of(&place.units).then_some("read-only /etc")
}

/// Whether no update is under way. One that was interrupted before the
/// watcher was in place is cleaned up; for a later one the watcher runs. While
/// the record of one doesn't read nothing goes on: the backup in the stage may
/// be the only way back.
fn settle(place: &Place) -> ResultType<bool> {
    let trial = trial::read_trial(place);
    if matches!(trial, Ok(None)) {
        if service::has_leftovers(place) {
            // Not while a watcher that is done cleans up itself
            let Some(_lock) = disk::lock(place)? else {
                return Ok(false);
            };
            abandon(place)?;
            leave(place, &["waiting", "updating"]);
        }
        return Ok(true);
    }
    if service::watcher_installed(place) {
        service::start_watcher()?;
        return Ok(false);
    }
    let Some(_lock) = disk::lock(place)? else {
        return Ok(false);
    };
    let trial = match trial {
        Ok(Some(trial)) => trial,
        Ok(None) => return Ok(true),
        Err(err) => {
            trial::note_damaged(place, &err);
            return Ok(false);
        }
    };
    if trial::live(place, &trial)? == Live::New && place.old_bin().is_file() {
        log::warn!("The update to {} has no watcher, it gets one", trial.to);
        service::install_watcher(place)?;
        return Ok(false);
    }
    log::info!("The update to {} stopped before the swap, nothing to undo", trial.to);
    abandon(place)?;
    leave(place, &["waiting", "updating"]);
    Ok(true)
}

fn abandon(place: &Place) -> ResultType<()> {
    trial::end_trial(place)?;
    watcher::forget(place)?;
    service::remove_watcher(place)
}

/// Looks for a newer release and installs it. Ok when there is nothing to
/// do, and when the watcher has it.
fn update(place: &Place, asked: bool, channel: UpdateChannel) -> ResultType<()> {
    let Some(_lock) = disk::lock(place)? else {
        bail!("another update is running");
    };
    // The trial can only end well when the server is there and has the device
    if !registered() || !server_answers() {
        bail!("this computer is not registered with a server that answers");
    }
    let sources = sources(crate::server_rights::granted(), &joined_api());
    let mut release = None;
    for source in &sources {
        match source.newest(channel) {
            Ok(newest) => {
                release = Some(newest);
                break;
            }
            Err(err) => log::warn!("No releases from {source}: {err:#}"),
        }
    }
    let Some(newest) = release.context("no source has the list of releases")? else {
        leave(place, &["waiting", "updating", "cannot_update"]);
        return Ok(());
    };
    let failed = trial::failed_version(place);
    if wanted(&newest.version, failed.as_deref(), asked).is_none() {
        log::info!("{} failed here before, waiting for a newer version", newest.version);
        return Ok(());
    }
    let note = unpoisoned(&NOT_INSTALLED).clone().or_else(|| trial::not_installed(place));
    if !asked && not_now(note.as_ref(), &newest.version, hbb_common::get_time() / 1000) {
        log::info!("{} could not be put in place, trying again a day later", newest.version);
        return Ok(());
    }
    if !asked && not_now(called_off(place).as_ref(), &newest.version, hbb_common::get_time() / 1000) {
        // The log has it since then. The console hears it again after the
        // setting was off
        trial::write_state(place, &State::new("cannot_update", &newest.version, &unreached(place)));
        return Ok(());
    }
    // Before the download: a /usr that can't be written ends it here
    trial::fresh_stage(place)?;
    let result = fetch(place, &sources, &newest)
        .and_then(|version| wait_and_swap(place, &version, asked, channel));
    if trial::read_trial(place)?.is_none() {
        if let Err(err) = disk::remove(&place.stage()) {
            log::warn!("{err}");
        }
    }
    result
}

/// The updater's own program can't reach the server, though this one can: a
/// firewall lets only the installed program out. The watcher would hear nothing
/// during the whole trial then. A new version that can't register would look like
/// a server that is away, never be marked as failed, and be tried again and
/// again. The next looks leave this version alone for a day: somebody may have
/// opened the firewall by then. The log has the reason once a version.
fn call_off(place: &Place, version: &str) {
    let reason = unreached(place);
    if called_off(place).map_or(true, |note| note.version != version) {
        log::error!("The update to {version} is called off: {reason}");
    }
    let note = NotInstalled { version: version.to_owned(), at: hbb_common::get_time() / 1000 };
    *unpoisoned(&CALLED_OFF) = Some(note.clone());
    if let Err(err) = trial::note_called_off(place, &note) {
        log::warn!("The update that was called off isn't noted: {err:#}");
    }
    trial::write_state(place, &State::new("cannot_update", version, &reason));
}

fn called_off(place: &Place) -> Option<NotInstalled> {
    unpoisoned(&CALLED_OFF).clone().or_else(|| trial::called_off(place))
}

/// Why an update was called off, with what helps.
fn unreached(place: &Place) -> String {
    let rule = if cfg!(windows) { " (install.ps1 -FirewallRules 1 adds the rule)" } else { "" };
    format!(
        "the server answers NeoDesk, but not its updater: the firewall has to let {} out{rule}",
        place.old_bin().display()
    )
}

/// Where releases come from. The joined server only while an administrator
/// allows it to manage this computer: the list says which release is the
/// newest. Without that and without GitHub there is no update.
fn sources(granted: bool, api: &str) -> Vec<HeadlessSource> {
    let mut sources = vec![HeadlessSource::github()];
    if granted {
        sources.push(HeadlessSource::server(api));
    }
    sources
}

/// Whether `version` could not be put in place within the last day. What is in
/// the way, a full disk, a firewall or a program nobody may replace, rarely goes
/// sooner.
fn not_now(note: Option<&NotInstalled>, version: &str, now: i64) -> bool {
    note.map_or(false, |note| note.version == version && (now - note.at).abs() < NOT_NOW)
}

fn cant_install(place: &Place, version: &str, err: &hbb_common::anyhow::Error) {
    let now = hbb_common::get_time() / 1000;
    *unpoisoned(&NOT_INSTALLED) = Some(NotInstalled { version: version.to_owned(), at: now });
    trial::note_not_installed(place, version, now);
    trial::write_state(place, &State::new("cannot_update", version, &err.root_cause().to_string()));
}

fn out_of_space(err: &hbb_common::anyhow::Error) -> bool {
    err.chain().any(|cause| cause.downcast_ref::<std::io::Error>().map_or(false, disk::is_full))
}

/// Downloads and unpacks the package of `newest` into the stage.
fn fetch(place: &Place, sources: &[HeadlessSource], newest: &NewRelease) -> ResultType<String> {
    let tag = &newest.tag;
    let package = place.stage().join("package");
    let mut last = None;
    for source in sources {
        match source.package(tag, &package) {
            Ok(release) => {
                unpack(place, &package, &release)
                    .inspect_err(|err| cant_install(place, &release.version, err))?;
                disk::remove(&package)?;
                return Ok(release.version);
            }
            Err(err) if out_of_space(&err) => {
                cant_install(place, &newest.version, &err);
                return Err(err);
            }
            Err(err) => {
                log::warn!("{tag} from {source}: {err:#}");
                last = Some(err);
            }
        }
    }
    Err(last.context("no source")?)
}

/// Takes the program out of the checked package, by its name and as bytes: no
/// other path in it counts.
#[cfg(windows)]
fn unpack(place: &Place, package: &Path, release: &VerifiedRelease) -> ResultType<()> {
    use std::io::Read;
    // The folder is called like the zip (neodesk-headless.yml)
    let wanted = format!(
        "neodesk-headless-{}-windows-{}/{}",
        release.version,
        std::env::consts::ARCH,
        disk::PROGRAM
    );
    let mut zip = zip::ZipArchive::new(fs::File::open(package)?)?;
    // Windows' own PowerShell writes paths with a backslash
    let name = zip
        .file_names()
        .flatten()
        .find(|name| name.replace('\\', "/") == wanted)
        .map(|name| name.into_owned())
        .with_context(|| format!("the package has no {wanted}"))?;
    let mut file = fs::File::create(place.new_bin())?;
    let size = std::io::copy(&mut zip.by_name(&name)?.take(UNPACKED_AT_MOST + 1), &mut file)?;
    if size == 0 || size > UNPACKED_AT_MOST {
        bail!("the package has no usable {wanted}");
    }
    file.sync_all()?;
    disk::sync_dir(&place.stage().join("new"))
}

/// Takes the program and the units out of the checked package, each by its
/// name and as bytes: no path, link or mode in it counts.
#[cfg(target_os = "linux")]
fn unpack(place: &Place, package: &Path, release: &VerifiedRelease) -> ResultType<()> {
    let folder = format!("neodesk-headless-{}", release.version);
    let names = std::iter::once("neodesk").chain(trial::UNITS.iter().map(|(name, _)| *name));
    for name in names {
        let to = place.new_file(name);
        let file = fs::File::create(&to)?;
        let done = Command::new("tar")
            .arg("-xzOf")
            .arg(package)
            .arg(format!("{folder}/{name}"))
            .stdin(Stdio::null())
            .stdout(file.try_clone()?)
            .output()
            .context("tar doesn't start")?;
        let size = file.metadata()?.len();
        if !done.status.success() || size == 0 || size > UNPACKED_AT_MOST {
            bail!(
                "the package has no usable {name}: {}",
                String::from_utf8_lossy(&done.stderr).trim()
            );
        }
        let mode = if name == "neodesk" { 0o755 } else { 0o644 };
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode))?;
        file.sync_all()?;
    }
    disk::sync_dir(&place.stage().join("new"))
}

/// Swaps once nobody has a session. Ends without that when the setting went
/// off meanwhile, or when it took so long that there may be a newer release.
fn wait_and_swap(
    place: &Place,
    version: &str,
    asked: bool,
    channel: UpdateChannel,
) -> ResultType<()> {
    let since = Instant::now();
    loop {
        if !may(place, asked) || channel != update_channel() {
            log::info!("The update to {version} is off");
            leave(place, &["waiting", "updating"]);
            return Ok(());
        }
        if let Some(hold) = Hold::take() {
            trial::write_state(place, &State::new("updating", version, ""));
            if swap(place, version, asked, channel)
                .inspect_err(|err| cant_install(place, version, err))?
            {
                hold.keep();
            }
            return Ok(());
        }
        trial::write_state(place, &State::new("waiting", version, WAITING_TEXT));
        if since.elapsed() >= WAIT_AT_MOST {
            // The next look follows at once and goes on waiting
            if asked {
                ASKED.store(true, Ordering::SeqCst);
            }
            bail!("sessions were open all the time, looking for a newer release first");
        }
        std::thread::sleep(SESSIONS_EVERY);
    }
}

/// True when the watcher has the update now, false when it was called off.
fn swap(place: &Place, version: &str, asked: bool, channel: UpdateChannel) -> ResultType<bool> {
    let trial = Trial {
        number: uuid::Uuid::new_v4().to_string(),
        from: crate::VERSION.to_owned(),
        to: version.to_owned(),
        from_sha256: trial::sha256_of(&place.bin)?,
        to_sha256: trial::sha256_of(&place.new_bin())?,
        units: trial::changed_units(place),
        started_at: hbb_common::get_time() / 1000,
        back: None,
        reason: String::new(),
    };
    log::info!("Updating {} to {version}, update {}", trial.from, trial.number);
    disk::keep_rights(place, &place.new_bin())?;
    test_step("staged");
    let ready = prepare(place, &trial);
    if !matches!(ready, Ok(true)) {
        // BIN is the old one. The watcher must not see a half-removed trial
        service::stop_watcher();
        abandon(place)?;
        ready?;
        if server_answers() {
            call_off(place, version);
        } else {
            log::warn!("The server went away, the update to {version} waits for the next look");
            if called_off(place).map_or(false, |note| note.version == version) {
                trial::write_state(place, &State::new("cannot_update", version, &unreached(place)));
            } else {
                leave(place, &["waiting", "updating"]);
            }
        }
        return Ok(false);
    }
    take_place(place, &trial, asked, channel)
}

/// Nobody can replace a program that runs, so the watcher does it: it stops
/// the service, this process too. Whether the update is still allowed is
/// looked at right before that; the sessions are held since before the backup.
#[cfg(windows)]
fn take_place(
    place: &Place,
    trial: &Trial,
    asked: bool,
    channel: UpdateChannel,
) -> ResultType<bool> {
    let ready = service::check_watcher(place);
    let allowed = may(place, asked) && channel == update_channel();
    if ready.is_ok() && allowed {
        if let Err(err) = watcher::hand_over(place, trial) {
            service::stop_watcher();
            abandon(place)?;
            return Err(err);
        }
        // The watcher gets the lock now
        return Ok(true);
    }
    service::stop_watcher();
    abandon(place)?;
    ready?;
    log::info!("The update to {} is off", trial.to);
    leave(place, &["waiting", "updating"]);
    Ok(false)
}

#[cfg(target_os = "linux")]
fn take_place(
    place: &Place,
    trial: &Trial,
    asked: bool,
    channel: UpdateChannel,
) -> ResultType<bool> {
    let install = disk::install_lock(place)?;
    if !may(place, asked) || channel != update_channel() {
        drop(install);
        service::stop_watcher();
        abandon(place)?;
        leave(place, &["waiting", "updating"]);
        return Ok(false);
    }
    let committed = trial::commit(place, trial);
    drop(install);
    if let Err(err) = committed {
        if trial::live(place, trial)? != Live::New {
            service::stop_watcher();
            abandon(place)?;
            return Err(err);
        }
        log::warn!("The watcher brings the units along: {err:#}");
    }
    test_step("committed");
    // The watcher gets the lock now and restarts the service, this process too
    Ok(true)
}

/// Everything before the swap. Afterwards the judge is there and says so. False
/// when it is there and can't reach the server.
fn prepare(place: &Place, trial: &Trial) -> ResultType<bool> {
    trial::back_up(place, trial)?;
    test_step("backed_up");
    service::install_watcher(place)?;
    let since = Instant::now();
    while !watcher::is_ready(place, trial) {
        if watcher::is_cut_off(place, trial) {
            return Ok(false);
        }
        if since.elapsed() > READY_AT_MOST {
            bail!("the watcher doesn't start");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    test_step("watched");
    Ok(true)
}

#[cfg(not(feature = "update-test"))]
fn limits() -> judge::Limits {
    judge::Limits::default()
}

/// The first look within an hour of the start, then every six hours, each
/// up to an hour later: computers that boot together don't ask together.
#[cfg(not(feature = "update-test"))]
fn pace() -> (Duration, Duration) {
    (Duration::from_secs(60 * 60), Duration::from_secs(6 * 60 * 60))
}

#[cfg(not(feature = "update-test"))]
fn test_step(_name: &str) {}

#[cfg(feature = "update-test")]
pub(crate) use test_build::releases_base;
#[cfg(feature = "update-test")]
use test_build::{limits, pace, test_step};

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = keys::OPTION_ALLOW_HEADLESS_AUTO_UPDATE;

    fn options(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn only_y_switches_it_on() {
        assert!(switched_on(&options(&[(KEY, "Y")]), true));
        assert!(!switched_on(&options(&[]), true));
        for off in ["", "N", "y", "true"] {
            assert!(!switched_on(&options(&[(KEY, off)]), true), "{off:?}");
        }
    }

    #[test]
    fn the_servers_setting_counts_only_while_the_server_is_allowed() {
        let managed = options(&[(KEY, "Y"), (crate::hbbs_http::sync::OPTION_SERVER_MANAGED, KEY)]);
        assert!(switched_on(&managed, true));
        assert!(!switched_on(&managed, false));
        // What an administrator set on the computer doesn't need the server
        assert!(switched_on(&options(&[(KEY, "Y")]), false));
    }

    /// An updater that runs, for one test at a time.
    struct Updater(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl Updater {
        fn runs() -> Self {
            static TURN: Mutex<()> = Mutex::new(());
            let turn = unpoisoned(&TURN);
            ASKED.store(false, Ordering::SeqCst);
            RUNS.store(true, Ordering::SeqCst);
            Self(turn)
        }
    }

    impl Drop for Updater {
        fn drop(&mut self) {
            RUNS.store(false, Ordering::SeqCst);
            ASKED.store(false, Ordering::SeqCst);
        }
    }

    /// The answer to "Update now" as the heartbeat sends it.
    fn sent(id: i64) -> Value {
        let command = json!({"id": id, "command": "update_now", "args": {}});
        let mut results = crate::telemetry::process_commands(&[command]);
        assert_eq!(results.len(), 1);
        results.remove(0)
    }

    #[test]
    fn update_now_waits_for_an_open_session() {
        let _updater = Updater::runs();
        let _allowed = crate::server_rights::test_granted(true);
        let session = crate::server::ConnectionID::new(-1340);
        let answer = sent(900_401);
        assert!(crate::Connection::alive_conns().contains(&-1340), "the session goes on");
        assert_eq!(answer["status"], "queued");
        assert_eq!(answer["result"]["state"], "waiting");
        assert_eq!(answer["result"]["reason"], "a session or a task is open");
        assert!(answer["result"]["waits_for"].as_array().unwrap().contains(&json!("session")), "{answer}");
        // Asked for all the same, and held back by the session
        assert!(ASKED.load(Ordering::SeqCst));
        assert!(Hold::take().is_none());
        drop(session);
        // Only this test's own session must be gone; other tests in the process
        // may hold their own connections, so don't read the shared waits_for().
        assert!(!crate::Connection::alive_conns().contains(&-1340), "its own session is gone");
    }

    #[test]
    fn the_answer_says_whether_the_update_waits() {
        assert_eq!(taken(&[], false), json!({"status": "queued", "state": "started"}));
        assert_eq!(taken(&[], true), json!({"status": "queued", "state": "updating"}));
        let waiting = taken(&["terminal", "task"], false);
        assert_eq!(waiting["state"], "waiting");
        assert_eq!(waiting["waits_for"], json!(["terminal", "task"]));
    }

    #[test]
    fn only_an_allowed_server_and_an_install_that_updates_itself_have_update_now() {
        let listed = || {
            let listed = crate::hbbs_http::neodesk::device_capabilities();
            listed.iter().any(|ability| ability == "headless_update_now_v1")
        };
        {
            let _updater = Updater::runs();
            {
                let _open = crate::server_rights::test_granted(false);
                assert!(!listed());
                assert_eq!(answer_update_now()["code"], "not_elevated");
                assert!(!ASKED.load(Ordering::SeqCst));
            }
            let _allowed = crate::server_rights::test_granted(true);
            assert!(listed());
        }
        // apt's install, or a Desktop
        let _updater = Updater::runs();
        RUNS.store(false, Ordering::SeqCst);
        let _allowed = crate::server_rights::test_granted(true);
        assert!(!listed());
        let answer = sent(900_402);
        assert_eq!(answer["status"], "unsupported");
        assert_eq!(answer["result"]["code"], "no_self_update");
        assert!(!ASKED.load(Ordering::SeqCst));
    }

    #[test]
    fn only_an_answer_to_this_process_reaches_the_watcher() {
        use register_pk_response::Result as Said;
        assert_eq!(answer_of(true, Some(Said::OK)), Some(Answer::Accepted));
        assert_eq!(answer_of(true, Some(Said::NOT_SUPPORT)), Some(Answer::Rejected));
        for other in [Said::UUID_MISMATCH, Said::NOT_DEPLOYED, Said::TOO_FREQUENT, Said::SERVER_ERROR] {
            assert_eq!(answer_of(true, Some(other)), None, "{other:?}");
        }
        assert_eq!(answer_of(true, None), None);
        for said in [Said::OK, Said::NOT_SUPPORT] {
            assert_eq!(answer_of(false, Some(said)), None, "{said:?}");
        }
    }

    #[test]
    fn a_failed_version_waits_for_a_newer_one_or_a_person() {
        assert_eq!(wanted("1.7.2", None, false), Some("1.7.2"));
        assert_eq!(wanted("1.7.2", Some("1.7.2"), false), None);
        assert_eq!(wanted("1.7.3", Some("1.7.2"), false), Some("1.7.3"));
        assert_eq!(wanted("1.7.2", Some("1.7.2"), true), Some("1.7.2"));
    }

    #[test]
    fn the_new_version_is_waited_for_and_then_the_old_one_when_it_is_asked() {
        let of = |back| trial(0, back);
        for (back, old, new) in [
            (None, false, true),
            (Some(Back::AskOld), true, false),
            (Some(Back::Failed), false, false),
            (Some(Back::NoVerdict), false, false),
        ] {
            assert_eq!(waited_for(&of(back), "1.7.1"), old, "{back:?}");
            assert_eq!(waited_for(&of(back), "1.7.2"), new, "{back:?}");
        }
    }

    fn trial(started_at: i64, back: Option<Back>) -> Trial {
        Trial {
            number: "7".to_owned(),
            from: "1.7.1".to_owned(),
            to: "1.7.2".to_owned(),
            from_sha256: String::new(),
            to_sha256: String::new(),
            units: vec![],
            started_at,
            back,
            reason: String::new(),
        }
    }

    #[test]
    fn a_trial_nobody_ends_doesnt_keep_the_sessions_out_for_ever() {
        let minutes = |n: u64| Duration::from_secs(n * 60);
        let holds = |age, running| trial_holds(&trial(0, None), minutes(age), minutes(running), minutes(30));
        assert!(holds(0, 0) && holds(34, 1));
        assert!(!holds(35, 1));
        // The clock was set back
        assert!(!holds(0, 35));
        // As the service asks: a trial from an hour ago
        let hour_ago = hbb_common::get_time() / 1000 - 3600;
        *unpoisoned(&ON_TRIAL) = Some((trial(hour_ago, None), Instant::now()));
        let held = sessions_held();
        *unpoisoned(&ON_TRIAL) = None;
        assert!(!held);
    }

    #[test]
    fn a_record_that_doesnt_read_keeps_the_backup() {
        let root = std::env::temp_dir().join(format!("nd-damaged-{}", uuid::Uuid::new_v4()));
        let place = Place {
            bin: root.join("bin").join(disk::PROGRAM),
            units: root.join("units"),
            data: root.join("data"),
        };
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(&place.units).unwrap();
        fs::write(&place.bin, "new").unwrap();
        trial::fresh_stage(&place).unwrap();
        fs::write(place.old_bin(), "old").unwrap();
        for damaged in ["", "{\"number\":\"7"] {
            fs::write(place.data.join("trial.json"), damaged).unwrap();
            // Not settled, so no other update starts and empties the stage
            assert!(!settle(&place).unwrap());
            assert_eq!(fs::read_to_string(place.old_bin()).unwrap(), "old");
            let told = trial::read_state(&place);
            assert_eq!(told.state, "failed");
            assert!(told.reason.contains(&place.stage().join("old").display().to_string()), "{told:?}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_release_that_cant_be_put_in_place_waits_a_day() {
        let note = NotInstalled { version: "1.7.2".to_owned(), at: 1_000_000 };
        let wait = |version: &str, after: i64| not_now(Some(&note), version, note.at + after);
        assert!(wait("1.7.2", 0) && wait("1.7.2", NOT_NOW - 1));
        assert!(!wait("1.7.2", NOT_NOW) && !wait("1.7.3", 0));
        assert!(!wait("1.7.2", -NOT_NOW), "the clock was set back");
        assert!(!not_now(None, "1.7.2", 0));
    }

    #[test]
    fn the_server_lists_releases_only_while_it_is_allowed() {
        let of = |granted| sources(granted, "https://desk").iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(of(true), ["GitHub", "the server https://desk"]);
        assert_eq!(of(false), ["GitHub"]);
    }

    #[test]
    fn a_channel_change_cancels_a_waiting_update() {
        let root = std::env::temp_dir().join(format!("nd-channel-{}", uuid::Uuid::new_v4()));
        let place = Place {
            bin: root.join("bin").join(disk::PROGRAM),
            units: root.join("units"),
            data: root.join("data"),
        };
        fs::create_dir_all(&place.data).unwrap();
        trial::write_state(&place, &State::new("waiting", "1.8.1-rc.1", WAITING_TEXT));
        let other = if update_channel() == UpdateChannel::Stable {
            UpdateChannel::Beta
        } else {
            UpdateChannel::Stable
        };
        wait_and_swap(&place, "1.8.1-rc.1", false, other).unwrap();
        assert_eq!(trial::read_state(&place).state, "idle");
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_program_comes_out_of_the_package_whichever_slash_it_has() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("nd-unpack-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let place = Place { bin: root.join(disk::PROGRAM), units: Default::default(), data: root.join("update") };
        fs::write(&place.bin, "old").unwrap();
        trial::fresh_stage(&place).unwrap();
        let release = VerifiedRelease { version: "1.7.2".to_owned() };
        let package = root.join("package");
        let pack = |names: &[(&str, &str)]| {
            let mut zip = zip::ZipWriter::new(fs::File::create(&package).unwrap());
            for (name, content) in names {
                zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        };
        for slash in ["/", "\\"] {
            let name = |file: &str| format!("neodesk-headless-1.7.2-windows-x86_64{slash}{file}");
            pack(&[(&name("install.ps1"), "script"), (&name("neodesk.exe"), "new")]);
            unpack(&place, &package, &release).unwrap();
            assert_eq!(fs::read_to_string(place.new_bin()).unwrap(), "new");
        }
        for wrong in [
            ("neodesk-headless-1.7.1-windows-x86_64/neodesk.exe", "new"),
            ("neodesk-headless-1.7.2-windows-x86_64/neodesk.exe", ""),
        ] {
            pack(&[wrong]);
            assert!(unpack(&place, &package, &release).is_err(), "{wrong:?}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_install_kind_counts_only_from_a_file_nobody_else_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nd-kind-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let marker = dir.join("install-kind");
        assert_eq!(kind_in(&marker), None);
        fs::write(&marker, "portable\n").unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(kind_in(&marker).as_deref(), Some("portable"));
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(kind_in(&marker), None);
        let link = dir.join("link");
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&marker, &link).unwrap();
        assert_eq!(kind_in(&link), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_packaged_install_retires_an_unwatched_trial_but_unknown_owner_keeps_the_backup() {
        let root = std::env::temp_dir().join(format!("nd-retire-{}", uuid::Uuid::new_v4()));
        let place = Place {
            bin: root.join("bin").join(disk::PROGRAM),
            units: root.join("units"),
            data: root.join("data"),
        };
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(&place.units).unwrap();
        fs::write(&place.bin, "new").unwrap();
        trial::fresh_stage(&place).unwrap();
        fs::write(place.old_bin(), "old").unwrap();
        trial::write_trial(&place, &trial(0, None)).unwrap();
        trial::write_state(&place, &State::new("updating", "1.7.2", ""));
        // Unknown owner refuses to stand down and keeps the backup.
        assert!(watcher::stand_down_with(&place, false).is_err());
        assert!(place.old_bin().is_file());
        // Not packaged: retire_trial_in leaves the trial alone.
        retire_trial_in(&place, false).unwrap();
        assert!(trial::read_trial(&place).unwrap().is_some());
        // Packaged without an installed verifier: trial and stage are retired.
        retire_trial_in(&place, true).unwrap();
        assert!(trial::read_trial(&place).unwrap().is_none());
        assert!(!place.stage().exists());
        assert_eq!(trial::read_state(&place).state, "idle");
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_packaged_install_clears_an_interrupted_download_without_a_trial() {
        let root = std::env::temp_dir().join(format!("nd-interrupted-{}", uuid::Uuid::new_v4()));
        let place = Place {
            bin: root.join("bin").join(disk::PROGRAM),
            units: root.join("units"),
            data: root.join("data"),
        };
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(&place.units).unwrap();
        fs::write(&place.bin, "old").unwrap();
        trial::fresh_stage(&place).unwrap();
        fs::write(place.new_bin(), "new").unwrap();
        trial::write_state(&place, &State::new("waiting", "1.7.2", WAITING_TEXT));
        retire_trial_in(&place, true).unwrap();
        assert!(!place.stage().exists());
        assert_eq!(trial::read_state(&place).state, "idle");
        fs::remove_dir_all(&root).unwrap();
    }
}
