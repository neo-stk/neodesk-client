//! The device response actions a NeoDesk server sends in the sealed
//! heartbeat answer (docs/response-actions.md): end sessions, lock the
//! screen and show a message as one-shot commands in
//! `telemetry_commands`; block new sessions and isolate from the network as
//! the lasting state `response_state`, reported back as `response_report`.
//!
//! Everything runs in the device's server process, the one that seals the
//! heartbeat: the Windows service's (LocalSystem), root's on Linux
//! Headless, the person's on Linux and macOS desktops. On a Mac an
//! organization manages, the isolation and the lock run in the background
//! service, which gets them over its own channel (root_channel.rs). A
//! capability is listed only where that process can carry the action out
//! ([`capabilities`]).

pub mod actions;
#[cfg(any(target_os = "linux", test))]
mod desktop_message;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) mod linux_lock;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod linux_message;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) use linux_message::account_until;
mod firewall;
mod ledger;
pub mod rules;
pub mod state;
pub mod wire;

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::Utc;
use hbb_common::{config::Config, log};
use serde_json::{json, Value};

use state::{Lasting, Now, Saved};
use wire::{code, Me, Outcome};

pub const CAP_END_SESSIONS: &str = "response_end_sessions_v1";
pub const CAP_LOCK_SCREEN: &str = "response_lock_screen_v1";
pub const CAP_MESSAGE: &str = "response_message_v1";
pub const CAP_BLOCK_SESSIONS: &str = "response_block_sessions_v1";
pub const CAP_ISOLATE: &str = "response_isolate_v1";
pub const CAP_NUDGE: &str = "heartbeat_nudge_v1";

/// The config option with the isolation note the windows show: JSON with
/// `it_name` and `until`, empty while nothing is isolated.
pub const NOTE_OPTION: &str = "nd-isolation-note";

/// The reason a caller gets when a block refuses its session: the
/// server's reason for the same refusal, which the apps translate to
/// "Blocked by your IT" (src/lang).
pub const BLOCKED_TEXT: &str = "sessions_blocked";

/// Message windows waiting behind the one on the screen, at most.
const MESSAGE_QUEUE: usize = 5;
/// How often the timers of the lasting state run.
const TICK: Duration = Duration::from_secs(15);

lazy_static::lazy_static! {
    static ref MONO_START: Instant = Instant::now();
    static ref LASTING: Mutex<Option<Lasting>> = Mutex::new(None);
    static ref FIREWALL: Mutex<firewall::System> = Mutex::new(firewall::System::default());
    static ref ONE_SHOT: Mutex<OneShot> = Mutex::new(OneShot::default());
}

static BLOCKED: AtomicBool = AtomicBool::new(false);
static ISOLATED: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
/// This process is the background service of a Mac that takes work of its
/// server ([`start_in_service`]).
static IN_SERVICE: AtomicBool = AtomicBool::new(false);
/// The lasting state changed: the report goes out with a sealed heartbeat
/// at once, not at the telemetry pace.
static REPORT_DUE: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct OneShot {
    ledger: Option<ledger::Ledger>,
    /// Actions running now, by action_id.
    running: HashSet<String>,
    /// Results for the next heartbeat.
    queue: VecDeque<Value>,
    /// Message windows waiting: transport id, action, expiry, args, it_name.
    messages: VecDeque<(i64, String, chrono::DateTime<Utc>, wire::MessageArgs, String)>,
    message_worker: bool,
}

fn now() -> Now {
    Now { mono_ms: MONO_START.elapsed().as_millis() as u64, wall: Utc::now() }
}

fn state_path() -> PathBuf {
    own_path(format!("{}_response.json", *hbb_common::config::APP_NAME.read().unwrap()))
}

/// A file of this module, next to the config. On a Mac root's is in root's
/// folder whatever HOME says: `sudo` keeps the person's.
fn own_path(name: String) -> PathBuf {
    let path = Config::path(name);
    #[cfg(target_os = "macos")]
    if crate::fleet::host_is_elevated() {
        let folder = path.parent().and_then(|dir| dir.file_name()).map(|dir| dir.to_owned());
        if let (Some(folder), Some(name)) = (folder, path.file_name()) {
            return PathBuf::from("/var/root/Library/Preferences").join(folder).join(name);
        }
    }
    path
}

fn ledger_path() -> PathBuf {
    own_path(format!("{}_response_actions.json", *hbb_common::config::APP_NAME.read().unwrap()))
}

/// Writes `bytes` to `path` through a file next to it, readable by its
/// owner only. The file next to it is made new: a link planted at its name
/// is never followed (O_NOFOLLOW | O_EXCL on Unix), only removed.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(hbb_common::libc::O_NOFOLLOW | hbb_common::libc::O_CLOEXEC);
        }
        let mut file = options.open(&tmp)?;
        // On the open file: the umask can't widen it, and no path is
        // looked up again
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

fn me() -> Me {
    Me {
        device_id: Config::get_id(),
        key_fp: wire::key_fingerprint(&Config::get_key_pair().1),
    }
}

/// Whether this app takes response actions at all: not an incoming-only
/// app that isn't the installed Companion with an allowed server (its telemetry commands are
/// restricted the same way).
fn takes_actions() -> bool {
    takes_actions_in(hbb_common::config::is_incoming_only())
}

/// [`takes_actions`] for whether the app is `incoming_only`.
pub(crate) fn takes_actions_in(incoming_only: bool) -> bool {
    !incoming_only || crate::onboard::is_allowed_companion()
}

/// What decides the capabilities: the system, the rights of the process
/// that seals the heartbeat, the build.
#[derive(Clone, Copy, Debug)]
struct Host {
    os: &'static str,
    elevated: bool,
    headless: bool,
    takes_actions: bool,
    firewall: bool,
    /// The message window can be shown (actions::can_message)
    message: bool,
    /// The screen lock may be listed: the process can lock (actions::can_lock)
    /// and the server is allowed to use these rights. A non-root Linux desktop
    /// lists it for the person's own session; the elevated path sets it too.
    can_lock: bool,
    /// The background service of a Mac ([`in_service`])
    service: bool,
}

/// The capabilities a device lists (wire format section 2). A lasting
/// state is taken only where the privileged process owns it: the Windows
/// service, and root on Linux Headless. On Linux and macOS desktops the
/// server process runs as the signed-in person, who could edit the state,
/// the servers and the ledger: they list no block (the server then blocks
/// on its side alone and says so) and no isolation.
fn capabilities_of(h: Host) -> Vec<&'static str> {
    // It has no sessions, no window and no signal connection of its own
    if h.service {
        let mut out = vec![CAP_LOCK_SCREEN];
        if h.firewall {
            out.push(CAP_ISOLATE);
        }
        return if h.elevated && h.takes_actions { out } else { Vec::new() };
    }
    let mut out = vec![CAP_NUDGE];
    if !h.takes_actions {
        return out;
    }
    out.push(CAP_END_SESSIONS);
    let owner = h.elevated && (h.os == "windows" || (h.os == "linux" && h.headless));
    if owner {
        out.push(CAP_BLOCK_SESSIONS);
    }
    // The device announces the lock only for a server that is allowed
    // (h.can_lock folds in server_rights::granted). The device still runs a
    // lock it is sent whatever the server's rights (lock is on the
    // sign-in-screen list in telemetry.rs on purpose: no data, no rights, the
    // person's own password unlocks), so this narrower list is only what the
    // console offers, not a gap.
    if h.can_lock {
        out.push(CAP_LOCK_SCREEN);
    }
    if h.message {
        out.push(CAP_MESSAGE);
    }
    if owner && h.firewall {
        out.push(CAP_ISOLATE);
    }
    out
}

/// The capabilities this device lists.
pub fn capabilities() -> Vec<&'static str> {
    capabilities_of(Host {
        os: std::env::consts::OS,
        elevated: crate::fleet::host_is_elevated() && crate::server_rights::granted(),
        headless: crate::headless::ENABLED,
        takes_actions: takes_actions(),
        firewall: firewall::available(),
        message: actions::can_message(),
        can_lock: actions::can_lock_listed() && crate::server_rights::granted() && !lock_goes_to_channel(),
        service: in_service(),
    })
}

/// On Linux, once the service says an install-time file names a server, the
/// server hands the lock to the root channel (which locks the person's session
/// as root), so the person's own process stops offering its own lock and does
/// not leave a dead button. Only the person's process drops it: the root
/// service is the one that carries the lock out, so it must keep listing it —
/// and it hears a file names a server from itself too, so it must be excluded
/// by `in_service`, not by assuming its own channel status is empty.
fn lock_goes_to_channel() -> bool {
    #[cfg(target_os = "linux")]
    {
        !in_service() && crate::root_channel::listed().names_server
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether this process is the background service of a Mac that owns the
/// isolation and the lock.
pub fn in_service() -> bool {
    IN_SERVICE.load(Ordering::SeqCst)
}

/// [`start`] in that service, before it asks its server for the first time.
pub(crate) fn start_in_service() {
    IN_SERVICE.store(true, Ordering::SeqCst);
    start();
}

/// The note of the isolation as the windows read it, for the app of the
/// signed-in person, whose process doesn't own the state.
pub(crate) fn note() -> String {
    if isolated() {
        Config::get_option(NOTE_OPTION)
    } else {
        String::new()
    }
}

/// In that app: takes the note over from the service.
pub(crate) fn note_from_service(note: &str) {
    if !lists_lasting() && Config::get_option(NOTE_OPTION) != note {
        Config::set_option(NOTE_OPTION.to_owned(), note.to_owned());
    }
}

fn lists_lasting() -> bool {
    capabilities().iter().any(|c| *c == CAP_BLOCK_SESSIONS || *c == CAP_ISOLATE)
}

/// The state as the file has it: the default when there is no file, Err
/// when the file is there and can't be read, which never counts as "not
/// isolated".
fn saved_in(path: &Path) -> Result<Saved, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|err| format!("{}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

/// The lasting state from the file, or one that knows it couldn't read it.
fn lasting_from_disk(at: Now) -> Lasting {
    match saved_in(&state_path()) {
        Ok(saved) => Lasting::load(saved, at),
        Err(err) => {
            log::error!("response: the state file can't be read: {err}");
            Lasting::unreadable(at)
        }
    }
}

fn save(lasting: &Lasting) {
    match serde_json::to_vec(&lasting.saved) {
        Ok(bytes) => {
            if let Err(err) = write_private(&state_path(), &bytes) {
                log::error!("response: the state was not saved: {err}");
            }
        }
        Err(err) => log::error!("response: the state was not saved: {err}"),
    }
}

/// Mirrors the state into what the rest of the client reads: the block
/// for new sessions, the relay-only switch, the note of the windows.
fn publish(lasting: &Lasting, at: Now) {
    BLOCKED.store(lasting.blocked(), Ordering::SeqCst);
    ISOLATED.store(lasting.isolated(), Ordering::SeqCst);
    let note = if lasting.isolated() {
        json!({
            "it_name": lasting.it_name(),
            "until": lasting.isolated_until(at).map(wire::format_time).unwrap_or_default(),
        })
        .to_string()
    } else {
        String::new()
    };
    if Config::get_option(NOTE_OPTION) != note {
        Config::set_option(NOTE_OPTION.to_owned(), note);
    }
}

/// Runs `f` on the lasting state, loading it first, and saves and
/// publishes it when `f` says it changed.
fn with_lasting<R>(f: impl FnOnce(&mut Lasting, &mut firewall::System, Now) -> (bool, R)) -> R {
    let at = now();
    let mut guard = LASTING.lock().unwrap_or_else(|e| e.into_inner());
    let lasting = guard.get_or_insert_with(|| lasting_from_disk(at));
    let mut fw = FIREWALL.lock().unwrap_or_else(|e| e.into_inner());
    let (changed, out) = f(lasting, &mut fw, at);
    if changed {
        save(lasting);
    }
    publish(lasting, at);
    out
}

/// At the start of the server process, before it opens any connection:
/// the saved state goes back in force (rules with the saved addresses),
/// then a thread runs its timers.
pub fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    with_lasting(|lasting, fw, at| {
        let was = lasting.isolated();
        lasting.restore(fw, at);
        // Saved again only when the restore failed and changed the state
        (was != lasting.isolated(), ())
    });
    let spawned = std::thread::Builder::new()
        .name("response-timers".to_owned())
        .spawn(|| {
            // Off the start: on Windows the listing takes a PowerShell
            // process. Only where the device isolates (it owns the rules)
            if capabilities().contains(&CAP_ISOLATE) {
                with_lasting(|lasting, fw, _| {
                    lasting.drop_unsaved_rules(fw);
                    (false, ())
                });
            }
            loop {
                std::thread::sleep(TICK);
                if with_lasting(|lasting, fw, at| {
                    let changed = lasting.tick(at, fw);
                    (changed, changed)
                }) {
                    REPORT_DUE.store(true, Ordering::SeqCst);
                }
            }
        });
    if let Err(err) = spawned {
        log::error!("response: the timer thread did not start: {err}");
    }
}

/// A sealed heartbeat answer arrived; `state` is its `response_state`.
pub fn on_sealed_answer(state: Option<&Value>) {
    if !lists_lasting() {
        return;
    }
    let me = me();
    let changed = with_lasting(|lasting, fw, at| {
        let changed = lasting.on_answer(state, &me, at, fw);
        (changed, changed)
    });
    if changed {
        REPORT_DUE.store(true, Ordering::SeqCst);
    }
}

/// `response_report` for the verified heartbeat; None from a device that
/// lists neither lasting capability.
pub fn report() -> Option<Value> {
    if !lists_lasting() {
        return None;
    }
    Some(with_lasting(|lasting, _, at| (false, lasting.report(at))))
}

/// Whether new incoming sessions are refused.
pub fn sessions_blocked() -> bool {
    BLOCKED.load(Ordering::SeqCst)
}

/// Blocks new sessions in a test until the guard goes; one test at a time.
#[cfg(test)]
pub(crate) fn block_for_test() -> impl Drop {
    static ONE: Mutex<()> = Mutex::new(());
    struct Unblock(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
    impl Drop for Unblock {
        fn drop(&mut self) {
            BLOCKED.store(false, Ordering::SeqCst);
        }
    }
    let guard = ONE.lock().unwrap_or_else(|e| e.into_inner());
    BLOCKED.store(true, Ordering::SeqCst);
    Unblock(guard)
}

/// Whether the device is isolated: it then takes sessions through the
/// relay only.
pub fn isolated() -> bool {
    ISOLATED.load(Ordering::SeqCst)
}

/// Whether this computer is isolated by its server, read from the state on
/// disk so a short-lived command can tell without the service running
/// (`neodesk --uninstall` warns that removing the app ends the isolation).
pub fn isolated_offline() -> bool {
    lasting_from_disk(now()).isolated()
}

/// Whether the device's servers may change only through an administrator
/// of the device: while a block or an isolation is in force.
pub fn servers_locked() -> bool {
    sessions_blocked() || isolated()
}

/// Whether the heartbeat loop owes a sealed heartbeat: inside an
/// isolation's confirmation window one goes at least every minute.
pub fn sealed_heartbeat_due(since_last_sealed: Option<Duration>) -> bool {
    // A changed state is reported at once
    if REPORT_DUE.swap(false, Ordering::SeqCst) {
        return true;
    }
    let waiting = LASTING
        .lock()
        .map(|l| l.as_ref().map_or(false, Lasting::awaiting_confirmation))
        .unwrap_or(false);
    waiting && since_last_sealed.map_or(true, |d| d >= Duration::from_secs(55))
}

/// An administrator of the device released block and isolation (wire
/// format 5.4), or changed the servers. Returns whether anything was in
/// force.
pub fn release_local(why: &str) -> bool {
    let released = with_lasting(|lasting, fw, _| {
        let was = lasting.release_local(fw);
        (true, was)
    });
    REPORT_DUE.store(true, Ordering::SeqCst);
    record_release(released, why);
    released.any()
}

/// The release by an administrator when the server process doesn't run:
/// the same, on the state file and the rules of this computer.
pub fn release_offline() -> bool {
    let at = now();
    let mut lasting = lasting_from_disk(at);
    let mut fw = firewall::System::default();
    let was = lasting.release_local(&mut fw);
    save(&lasting);
    record_release(was, "the service doesn't run");
    was.any()
}

/// The computer is with another server now, or with none, which on a Mac
/// takes an administrator (root_channel.rs): what the former one had in
/// force ends, and its revisions and actions are forgotten.
pub(crate) fn forget_former_server() {
    // The timers may hold the state already: they go on with a new one
    let mut held = LASTING.lock().unwrap_or_else(|err| err.into_inner());
    let mut lasting = held.take().unwrap_or_else(|| lasting_from_disk(now()));
    let was = {
        let mut fw = FIREWALL.lock().unwrap_or_else(|err| err.into_inner());
        lasting.release_local(&mut *fw)
    };
    for path in [state_path(), ledger_path()] {
        if let Err(err) = std::fs::remove_file(&path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                log::error!("response: {} stays: {err}", path.display());
            }
        }
    }
    BLOCKED.store(false, Ordering::SeqCst);
    ISOLATED.store(false, Ordering::SeqCst);
    Config::set_option(NOTE_OPTION.to_owned(), String::new());
    drop(held);
    record_release(was, "the computer is with another server");
}

/// A local release goes to the device audit file (wire format 5.4).
fn record_release(released: state::Released, why: &str) {
    log::info!("response: released on the device by an administrator ({why}): {released:?}");
    if released.any() {
        crate::device_audit::emit(hbb_common::audit::DeviceEvent::ResponseReleased {
            block: released.block,
            isolation: released.isolation,
        });
    }
}

/// The uninstaller: every rule of NeoDesk's goes, whatever the state says.
pub fn remove_rules() {
    let mut fw = firewall::System::default();
    if let Err(err) = state::Enforcer::release(&mut fw) {
        log::error!("response: removing the isolation rules failed: {err}");
    }
}

fn ledger_get(one: &mut OneShot) -> &mut ledger::Ledger {
    one.ledger.get_or_insert_with(|| {
        let mut l = ledger::load(&ledger_path());
        // A message that was on the screen when the process stopped
        // doesn't come back: say so instead of "running" forever
        let stale: Vec<(String, chrono::DateTime<Utc>)> = l
            .entries()
            .filter(|(_, e)| !e.outcome.is_final())
            .map(|(id, e)| (id.clone(), e.expires_at))
            .collect();
        for (id, expires_at) in stale {
            l.put(
                &id,
                expires_at,
                Outcome::failed(code::FAILED, "The NeoDesk client stopped while the window was shown."),
                Utc::now(),
            );
        }
        l
    })
}

fn record(action_id: &str, expires_at: chrono::DateTime<Utc>, outcome: &Outcome) {
    let mut one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
    let ledger = ledger_get(&mut one);
    ledger.put(action_id, expires_at, outcome.clone(), Utc::now());
    if let Err(err) = ledger::store(&ledger_path(), ledger) {
        log::error!("response: the ledger was not saved: {err}");
    }
}

fn finish(id: i64, action_id: &str, expires_at: chrono::DateTime<Utc>, outcome: Outcome) {
    record(action_id, expires_at, &outcome);
    let mut one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
    if outcome.is_final() {
        one.running.remove(action_id);
    }
    one.queue.push_back(outcome.entry(id, action_id));
    log::debug!("response: action {action_id} {} {}", outcome.outcome, outcome.code);
}

/// The results waiting for the next heartbeat.
pub fn take_results() -> Vec<Value> {
    let mut one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
    one.queue.drain(..).collect()
}

/// Whether results wait: the loop then sends a heartbeat at once.
pub fn has_results() -> bool {
    ONE_SHOT.lock().map(|one| !one.queue.is_empty()).unwrap_or(false)
}

/// What to do with an action by what the device knows of its `action_id`.
#[derive(Debug, PartialEq)]
enum Repeat {
    /// Seen before: the result it gave the first time (or "running" while
    /// its window is on the screen).
    Answer(Value),
    /// It runs now and has no result yet.
    Wait,
    /// New: run it.
    Run,
}

fn repeat(ledger: &ledger::Ledger, running: bool, id: i64, action: &str) -> Repeat {
    if let Some(entry) = ledger.get(action) {
        return Repeat::Answer(entry.outcome.entry(id, action));
    }
    if running {
        return Repeat::Wait;
    }
    Repeat::Run
}

/// What happens to a change of the device's servers while a block or an
/// isolation is in force (wire format 5, "Server settings are locked").
#[derive(Debug, PartialEq)]
pub enum ServerChange {
    /// No server changes, or nothing is in force.
    Free,
    /// An administrator of the device changes them: release both first.
    Release,
    /// Anyone else: the servers stay as they are.
    Refused,
}

/// Keeps Pause (stop accepting connections) off in `sent` while a block or
/// an isolation is in force, unless an administrator of the device pauses:
/// a paused device sends no verified heartbeats, which would roll an
/// unconfirmed isolation back. Returns whether it kept it off.
pub fn keep_unpaused(
    sent: &mut std::collections::HashMap<String, String>,
    current: &std::collections::HashMap<String, String>,
    locked: bool,
    by_admin: bool,
) -> bool {
    let paused = |o: &std::collections::HashMap<String, String>| {
        hbb_common::config::option2bool("stop-service", o.get("stop-service").map(String::as_str).unwrap_or(""))
    };
    if !locked || by_admin || !paused(sent) || paused(current) {
        return false;
    }
    match current.get("stop-service") {
        Some(v) => {
            sent.insert("stop-service".to_owned(), v.clone());
        }
        None => {
            sent.remove("stop-service");
        }
    }
    true
}

/// Decides on the options `sent` against `current` and puts the servers
/// back in `sent` when the change is refused.
pub fn server_change(
    sent: &mut std::collections::HashMap<String, String>,
    current: &std::collections::HashMap<String, String>,
    locked: bool,
    by_admin: bool,
) -> ServerChange {
    let get = |o: &std::collections::HashMap<String, String>, k: &str| {
        o.get(k).map(|v| v.trim().to_owned()).unwrap_or_default()
    };
    let changes = crate::settings_lock::SERVER_OPTIONS
        .iter()
        .any(|k| get(sent, k) != get(current, k));
    if !locked || !changes {
        return ServerChange::Free;
    }
    if by_admin {
        return ServerChange::Release;
    }
    for key in crate::settings_lock::SERVER_OPTIONS {
        match current.get(*key) {
            Some(v) => {
                sent.insert((*key).to_owned(), v.clone());
            }
            None => {
                sent.remove(*key);
            }
        }
    }
    ServerChange::Refused
}

/// Takes the one-shot command `command` (transport id `id`) from a sealed
/// answer that arrived at `arrived`. Returns the result to send at once:
/// a refusal, the result of an action run before, or "running". The
/// action itself runs on a thread; its result waits in [`take_results`].
pub fn process_command(id: i64, name: &str, command: &Value, arrived: Instant) -> Option<Value> {
    let args = command.get("args").cloned().unwrap_or_else(|| json!({}));
    let raw_action = args.get("action_id").and_then(Value::as_str).unwrap_or("").to_owned();
    let refuse = |c: &str| Some(Outcome::refused(c).entry(id, &raw_action));
    if !takes_actions() {
        return refuse(code::UNSUPPORTED_OS);
    }
    let common = match wire::check_common(
        &args,
        command.get("expires_at").and_then(Value::as_str),
        &me(),
        arrived.elapsed().as_millis() as i64,
    ) {
        Ok(common) => common,
        Err(c) => return refuse(c),
    };
    let action = common.action_id.clone();
    {
        let mut one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
        let running = one.running.contains(&action);
        match repeat(ledger_get(&mut one), running, id, &action) {
            Repeat::Answer(entry) => return Some(entry),
            Repeat::Wait => return None,
            Repeat::Run => {}
        }
    }
    let expires = common.expires_at;
    match name {
        wire::END_SESSIONS => {}
        wire::LOCK_SCREEN => {
            if !actions::can_lock() {
                let o = actions::lock_screen();
                record(&action, expires, &o);
                return Some(o.entry(id, &action));
            }
        }
        wire::MESSAGE => {
            if !actions::can_message() {
                let o = Outcome::refused(code::UNSUPPORTED_OS);
                record(&action, expires, &o);
                return Some(o.entry(id, &action));
            }
            let message = match wire::check_message(&args) {
                Ok(m) => m,
                Err(c) => {
                    let o = Outcome::refused(c);
                    record(&action, expires, &o);
                    return Some(o.entry(id, &action));
                }
            };
            let mut one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
            if one.messages.len() >= MESSAGE_QUEUE {
                // Not recorded: the server may send it again later
                return Some(Outcome::refused(code::BUSY).entry(id, &action));
            }
            one.running.insert(action.clone());
            one.messages.push_back((id, action, expires, message, common.it_name));
            if !one.message_worker {
                one.message_worker = true;
                drop(one);
                spawn_message_worker();
            }
            return None;
        }
        _ => return refuse(code::UNSUPPORTED_OS),
    }
    ONE_SHOT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .running
        .insert(action.clone());
    let name = name.to_owned();
    let spawned = std::thread::Builder::new()
        .name("response-action".to_owned())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(|| match name.as_str() {
                wire::END_SESSIONS => actions::end_sessions(),
                _ => actions::lock_screen(),
            })
            .unwrap_or_else(|_| Outcome::failed(code::FAILED, "The client failed while it ran the action."));
            finish(id, &action, expires, outcome);
        });
    if spawned.is_err() {
        return Some(Outcome::failed(code::FAILED, "The client could not start the action.").entry(id, &raw_action));
    }
    None
}

/// Shows the waiting message windows one after the other.
fn spawn_message_worker() {
    let spawned = std::thread::Builder::new()
        .name("response-message".to_owned())
        .spawn(|| loop {
            let next = {
                let mut one = ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner());
                match one.messages.pop_front() {
                    Some(next) => next,
                    None => {
                        one.message_worker = false;
                        return;
                    }
                }
            };
            let (id, action, expires, args, it_name) = next;
            let shown_at = std::cell::RefCell::new(String::new());
            let pressed = actions::show_message(&args, &it_name, || {
                let at = wire::format_time(Utc::now());
                *shown_at.borrow_mut() = at.clone();
                finish(id, &action, expires, Outcome::running(actions::message_data(&at, None)));
            });
            let shown = shown_at.into_inner();
            let outcome = match pressed {
                actions::Pressed::Ok => Outcome::done(actions::message_data(
                    &shown,
                    Some(&wire::format_time(Utc::now())),
                )),
                actions::Pressed::TimedOut => Outcome::timeout(actions::message_data(&shown, None)),
                actions::Pressed::NoUser => Outcome::refused(code::NO_USER_SESSION),
                actions::Pressed::Failed(message) => Outcome::failed(code::FAILED, &message),
            };
            finish(id, &action, expires, outcome);
        });
    if let Err(err) = spawned {
        log::error!("response: the message thread did not start: {err}");
        ONE_SHOT.lock().unwrap_or_else(|e| e.into_inner()).message_worker = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_commands_expiry_counts_from_when_its_answer_arrived() {
        let _config = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let me = me();
        let server_time = Utc::now();
        let command = |action_id: String| {
            json!({"id": 4711, "command": wire::MESSAGE, "args": {
                "v": 1, "action_id": action_id, "device_id": me.device_id, "key_fp": me.key_fp,
                "issued_at": wire::format_time(server_time),
                "expires_at": wire::format_time(server_time + chrono::Duration::seconds(60)),
                "server_time": wire::format_time(server_time),
                "title": "", "text": "",
            }})
        };
        let fresh_id = || hex::encode(hbb_common::rand::random::<[u8; 16]>());
        let code_of = |results: Vec<Value>| results[0]["result"]["code"].as_str().unwrap_or("").to_owned();
        // The answer came two minutes ago; the rest of it (a lasting state)
        // took that long: the command's minute is over
        let Some(arrived) = Instant::now().checked_sub(Duration::from_secs(120)) else { return };
        let results = crate::telemetry::process_commands_at(&[command(fresh_id())], arrived, "");
        assert_eq!(code_of(results), code::EXPIRED);
        // Arrived now: not expired (refused for its empty title instead)
        let results = crate::telemetry::process_commands_at(&[command(fresh_id())], Instant::now(), "");
        assert_ne!(code_of(results), code::EXPIRED);
    }

    #[test]
    fn a_state_file_that_cant_be_read_is_never_taken_for_none() {
        let dir = std::env::temp_dir().join(format!("nd-response-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let _ = std::fs::remove_file(&path);
        // No file: nothing was ever in force
        assert_eq!(saved_in(&path), Ok(Saved::default()));
        // A file cut short or written by something else
        std::fs::write(&path, b"{\"revision\": 4, \"isolation\": {\"confirm").unwrap();
        assert!(saved_in(&path).is_err());
        std::fs::write(&path, br#"{"revision": 4}"#).unwrap();
        assert_eq!(saved_in(&path).map(|s| s.revision), Ok(4));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_private_write_never_follows_a_link_at_its_temporary_name() {
        let dir = std::env::temp_dir().join(format!("nd-response-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, b"keep me").unwrap();
        let path = dir.join("isolation.nft");
        std::os::unix::fs::symlink(&victim, path.with_extension("tmp")).unwrap();
        write_private(&path, b"table inet x {}").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me", "the link was followed");
        assert_eq!(std::fs::read(&path).unwrap(), b"table inet x {}");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777 != 0o600, true);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_repeated_action_gets_its_first_result_and_doesnt_run_again() {
        let mut ledger = ledger::Ledger::default();
        let at = wire::parse_time("2026-12-07T10:15:00.000Z").unwrap();
        assert_eq!(repeat(&ledger, false, 7, "a"), Repeat::Run);
        assert_eq!(repeat(&ledger, true, 7, "a"), Repeat::Wait);
        ledger.put("a", at, Outcome::done(json!({"locked": 1})), at);
        // Under another transport id too: the server hands it out again
        // until it has a result
        let Repeat::Answer(entry) = repeat(&ledger, false, 9, "a") else {
            panic!("a seen action must not run again");
        };
        assert_eq!(entry["id"], 9);
        assert_eq!(entry["status"], "ok");
        assert_eq!(entry["result"]["data"]["locked"], 1);
        assert_eq!(entry["result"]["action_id"], "a");
    }

    fn options(server: &str) -> HashMap<String, String> {
        [("custom-rendezvous-server".to_owned(), server.to_owned()), ("whitelist".to_owned(), "".to_owned())]
            .into_iter()
            .collect()
    }

    #[test]
    fn the_servers_are_locked_while_a_state_is_in_force() {
        let current = options("desk.example.com");
        // Nothing in force: anyone changes them
        let mut sent = options("other.example.net");
        assert_eq!(server_change(&mut sent, &current, false, false), ServerChange::Free);
        assert_eq!(sent["custom-rendezvous-server"], "other.example.net");
        // In force, the signed-in person: refused, the server stays
        let mut sent = options("other.example.net");
        sent.insert("whitelist".into(), "10.0.0.0/8".into());
        assert_eq!(server_change(&mut sent, &current, true, false), ServerChange::Refused);
        assert_eq!(sent["custom-rendezvous-server"], "desk.example.com");
        assert_eq!(sent["whitelist"], "10.0.0.0/8");
        // In force, an administrator of the device: released first
        let mut sent = options("other.example.net");
        assert_eq!(server_change(&mut sent, &current, true, true), ServerChange::Release);
        assert_eq!(sent["custom-rendezvous-server"], "other.example.net");
        // Other settings change freely
        let mut sent = options("desk.example.com");
        sent.insert("whitelist".into(), "x".into());
        assert_eq!(server_change(&mut sent, &current, true, false), ServerChange::Free);
    }

    #[test]
    fn pause_is_locked_while_a_state_is_in_force() {
        let current: HashMap<String, String> = HashMap::new();
        let paused = || -> HashMap<String, String> { [("stop-service".to_owned(), "Y".to_owned())].into_iter().collect() };
        // In force, the signed-in person: Pause stays off
        let mut sent = paused();
        assert!(keep_unpaused(&mut sent, &current, true, false));
        assert!(sent.get("stop-service").is_none());
        // An administrator of the device pauses
        let mut sent = paused();
        assert!(!keep_unpaused(&mut sent, &current, true, true));
        assert_eq!(sent["stop-service"], "Y");
        // Nothing in force: anyone pauses
        let mut sent = paused();
        assert!(!keep_unpaused(&mut sent, &current, false, false));
        assert_eq!(sent["stop-service"], "Y");
        // Accepting connections again is never refused
        let mut sent = HashMap::new();
        assert!(!keep_unpaused(&mut sent, &paused(), true, false));
    }

    #[test]
    fn capabilities_follow_who_owns_the_state() {
        let host = |os, elevated, headless| Host {
            os,
            elevated,
            headless,
            takes_actions: true,
            firewall: true,
            message: os == "windows" && elevated,
            can_lock: elevated && matches!(os, "windows" | "linux"),
            service: false,
        };
        let all = vec![CAP_NUDGE, CAP_END_SESSIONS, CAP_BLOCK_SESSIONS, CAP_LOCK_SCREEN, CAP_MESSAGE, CAP_ISOLATE];
        // The Windows service (Desktop, Companion, Headless)
        assert_eq!(capabilities_of(host("windows", true, false)), all);
        // Linux Headless as root: all but the message
        assert_eq!(
            capabilities_of(host("linux", true, true)),
            vec![CAP_NUDGE, CAP_END_SESSIONS, CAP_BLOCK_SESSIONS, CAP_LOCK_SCREEN, CAP_ISOLATE]
        );
        // Linux and macOS desktops: the person owns the state, no block
        assert_eq!(capabilities_of(host("linux", false, false)), vec![CAP_NUDGE, CAP_END_SESSIONS]);
        // A Linux desktop as the person with their own graphical session
        // lists the lock (#977); without one it doesn't, and a Mac's app never
        // does (its service lists it instead).
        let mut person = host("linux", false, false);
        person.can_lock = true;
        assert!(capabilities_of(person).contains(&CAP_LOCK_SCREEN));
        assert!(!capabilities_of(host("linux", false, false)).contains(&CAP_LOCK_SCREEN));
        assert!(!capabilities_of(host("macos", false, false)).contains(&CAP_LOCK_SCREEN));
        // A Linux desktop with zenity or kdialog shows the message
        // window (#977), whether its server process runs as the person or
        // as root
        for elevated in [false, true] {
            let mut h = host("linux", elevated, false);
            h.message = true;
            assert!(capabilities_of(h).contains(&CAP_MESSAGE), "elevated {elevated}");
        }
        assert_eq!(capabilities_of(host("macos", false, false)), vec![CAP_NUDGE, CAP_END_SESSIONS]);
        // A Linux desktop at the sign-in screen runs as root with another
        // config: it locks, but takes no lasting state
        assert_eq!(
            capabilities_of(host("linux", true, false)),
            vec![CAP_NUDGE, CAP_END_SESSIONS, CAP_LOCK_SCREEN]
        );
        // Without working nftables Linux Headless doesn't isolate
        let mut h = host("linux", true, true);
        h.firewall = false;
        assert!(!capabilities_of(h).contains(&CAP_ISOLATE));
        // The background service of a managed Mac isolates and locks; the
        // app in the person's session keeps the rest
        let mut h = host("macos", true, false);
        h.service = true;
        assert_eq!(capabilities_of(h), vec![CAP_LOCK_SCREEN, CAP_ISOLATE]);
        h.firewall = false;
        assert_eq!(capabilities_of(h), vec![CAP_LOCK_SCREEN]);
        h.elevated = false;
        assert!(capabilities_of(h).is_empty());
        let mut h = host("macos", false, false);
        h.message = true;
        assert_eq!(capabilities_of(h), vec![CAP_NUDGE, CAP_END_SESSIONS, CAP_MESSAGE]);
        // An incoming-only app that isn't the installed Companion: nudge only
        let mut h = host("windows", true, false);
        h.takes_actions = false;
        assert_eq!(capabilities_of(h), vec![CAP_NUDGE]);
    }
}
