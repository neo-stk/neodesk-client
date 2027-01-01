//! The Data protection fetch loop (neodeskapp/neodesk#1464): pulls the console's
//! Data protection policies over the device token, like `resource_policy` pulls
//! the resource rules, keeps a copy so they hold offline and after a restart,
//! and reports which types the apps can apply (POST /api/nd/dlp-events). The
//! rules themselves are turned into allow/log/block decisions in
//! `crate::dataprotection`; this module only moves them from the server to the
//! kept copy the enforcement reads.
//!
//! The kept copy is written root/SYSTEM-owned and world-readable: a person
//! without administrator rights can't change it, and the session server (a
//! separate process) can read it. "No policy fetched since the join" leaves the
//! kept copy absent, and transfers behave as today.

use super::{
    create_http_client_async_with_url, enrollment,
    poll::{self, Failed, Poll},
    sealed_rule::{self, Why},
};
use crate::dataprotection;
use hbb_common::config::Config;
use hbb_common::tokio;
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(15);

lazy_static::lazy_static! {
    static ref GATE: Mutex<Gate> = Mutex::new(Gate::default());
}
/// Events raised while offline, sent on the next reach of the server. No file
/// names by default — type, action and a count only.
static QUEUE: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// When the rules are read: every five minutes, and right after joining as soon
/// as the server takes the read, because nothing is blocked until then.
#[derive(Default)]
struct Gate {
    poll: Poll,
    /// The server, the ID and the token the poll is about.
    enrolled: Option<String>,
}

impl Gate {
    /// Whether the rules are read now. At once when the computer has joined, or
    /// has joined another server.
    fn due(&mut self, enrolled: &str, now: Instant) -> bool {
        if self.enrolled.as_deref() != Some(enrolled) {
            *self = Self { enrolled: Some(enrolled.to_owned()), ..Default::default() };
        }
        self.poll.due(now)
    }

    /// What a read means for the next one.
    fn read(&mut self, outcome: Result<(), Failed>, now: Instant, spread: f64) {
        match outcome {
            Err(Failed::NoConnection | Failed::NoKey) => self.poll.try_again(now, spread),
            Ok(()) | Err(Failed::Refused) => self.poll.settled(),
        }
    }

    /// The device registered: only a read that failed without a connection or a
    /// key waits for that.
    fn registered(&mut self, now: Instant, delay: Duration) {
        if self.poll.retries() {
            self.poll.registered(now, delay);
        }
    }
}

/// In the process that reads the rules: the ID server took a new registration
/// of this device.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn registered() {
    GATE.lock().unwrap().registered(Instant::now(), poll::random_delay());
}

fn api_base() -> String {
    crate::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    )
    .trim_end_matches('/')
    .to_owned()
}

/// Queues a file event for the next report. Call it from the enforcement when a
/// transfer is blocked or logged. `details` holds the action and a count, never
/// a file name (a name is a later, opt-in slice).
pub fn queue_event(event_type: &str, action: &str, details: Value) {
    queue_file_event(event_type, action, 0, "", details);
}

/// Queues a file event that names the policy that decided it (#1464). `policy_id`
/// 0 means none (a device-side event like an unreadable cache). One event per
/// transfer: the enforcement sums a transfer with [`Tally`] and reports once, so
/// a folder with thousands of blocked files is one line, not a flood.
pub fn queue_file_event(
    event_type: &str,
    action: &str,
    policy_id: i64,
    policy_name: &str,
    details: Value,
) {
    let event = json!({
        "event_source": "file",
        "event_type": event_type,
        "action": action,
        "policy_id": if policy_id > 0 { json!(policy_id) } else { Value::Null },
        "policy_name": policy_name,
        "details": details,
    });
    // Only the service keeps, persists and sends events (it runs the fetch loop
    // and holds the device token). On Headless the gate runs in that same
    // process, so queue it straight. In a session process (Desktop/Companion the
    // gate runs apart from the service) hand it to the service over IPC; the
    // block has already held, and the event waits here until the service takes
    // it.
    if IS_SERVICE.load(std::sync::atomic::Ordering::Relaxed) {
        push_event(event);
    } else {
        if let Ok(mut b) = SESSION_BUFFER.lock() {
            if b.len() >= 1000 {
                b.remove(0);
            }
            b.push(event);
        }
    }
}

/// Sums one transfer's blocks or logs into the single event it reports (#1464):
/// the strongest action's policy, how many files it stopped and the first names
/// when that policy shows them. A transfer reports at most one event — the
/// strongest action wins, so a folder with thousands of blocked files is one
/// line, not a flood that would run into the per-minute cap.
#[derive(Default)]
pub struct Tally {
    hit: Option<crate::dataprotection::Hit>,
    count: usize,
    names: Vec<String>,
}

/// The most file names an event carries when the policy shows them.
const MAX_NAMES: usize = 20;

impl Tally {
    /// Records one file the gate blocked or logged, by its final path. Keeps the
    /// files at the strongest action seen; a stronger action starts the count
    /// over, a weaker one is left out (the event is the strongest action).
    pub fn add(&mut self, hit: crate::dataprotection::Hit, path: &str) {
        use std::cmp::Ordering;
        match self.hit.as_ref().map(|h| hit.action.cmp(&h.action)) {
            Some(Ordering::Less) => return,
            Some(Ordering::Equal) => {} // same action: keep the first policy, add on
            _ => {
                // First, or a stronger action: name this policy, count from here.
                self.hit = Some(hit);
                self.count = 0;
                self.names.clear();
            }
        }
        if self.names.len() < MAX_NAMES {
            let base = path.rsplit(['/', '\\']).next().unwrap_or(path).to_string();
            self.names.push(base);
        }
        self.count += 1;
    }

    /// Whether nothing was blocked or logged, so there is no event to hand over.
    pub fn is_empty(&self) -> bool {
        self.hit.is_none()
    }

    /// Queues the one event for this transfer, if anything was blocked or logged.
    pub fn report(&self, direction: &str) {
        let Some(hit) = &self.hit else {
            return;
        };
        let (event_type, action) = match hit.action {
            crate::dataprotection::decision::Action::Block => ("file_transfer_blocked", "block"),
            crate::dataprotection::decision::Action::Log => ("file_transfer_logged", "log"),
            crate::dataprotection::decision::Action::Allow => return,
        };
        let mut details = json!({ "direction": direction, "count": self.count });
        if hit.show_names && !self.names.is_empty() {
            details["files"] = json!(self.names);
        }
        queue_file_event(event_type, action, hit.policy_id, &hit.policy_name, details);
    }
}

/// Puts an event in the service's queue (in memory + on disk). Called in the
/// service process only — straight from the gate on Headless, or from the IPC
/// handler for an event a session process handed over.
pub fn push_event(event: Value) {
    if let Ok(mut q) = QUEUE.lock() {
        // Bound the queue so a long offline spell can't grow it without end.
        if q.len() >= 1000 {
            q.remove(0);
        }
        q.push(event);
    }
    // Keep the queue across a restart, as resource_control keeps its drive
    // events (drives.rs): events raised offline are sent on the next reach.
    save_queue();
}

/// True in the process that runs the fetch loop (the service): set once `sync`
/// runs. The gate reads it to decide whether to queue straight or hand over.
static IS_SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Events a session process raised but hasn't handed to the service yet.
static SESSION_BUFFER: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// Whether this Windows `--server` process may take a caller-side event handed
/// over on the main channel: an installed app, elevated (SYSTEM, started by the
/// service) and the owner of the queue (#1464). The main channel's program was
/// already checked by authorize_windows_main_ipc_connection, so this is the
/// "only the owning service takes it" gate on top of that.
#[cfg(windows)]
pub fn windows_event_owner() -> bool {
    crate::platform::is_installed()
        && crate::resource_control::is_elevated()
        && dataprotection::kept_is_managed()
        && IS_SERVICE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Hands the buffered events to the service over IPC (a session process only).
/// The service (root) is the one that keeps and sends them; the protected
/// `_service` channel it listens on already checks the caller (uid, executable,
/// pid), so an unprivileged program can't feed it events or empty its queue.
/// On failure the events go back to the buffer for a later try — the block has
/// already held, so nothing leaks meanwhile.
pub async fn hand_events_to_service() {
    if IS_SERVICE.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let events: Vec<Value> = {
            let Ok(mut b) = SESSION_BUFFER.lock() else { return };
            if b.is_empty() {
                return;
            }
            std::mem::take(&mut *b)
        };
        let handed = hand_over(&events).await;
        if handed < events.len() {
            requeue_session(events[handed..].to_vec());
        }
    }
}

/// Hands the buffered events to the process that owns the queue, returning how
/// many leading ones it took; the rest stay buffered for a later try.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn hand_over(events: &[Value]) -> usize {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // The app window is a service peer here: it reaches the root service on
        // the protected `_service` channel (that this works was never the gap —
        // the service used to refuse the event's fields, #1464). Any answer from
        // the service means the event is dealt with; no answer keeps it.
        if let Ok(conn) = crate::ipc::connect_service(1_000).await {
            return send_events(conn, events, false).await;
        }
        0
    }
    #[cfg(windows)]
    {
        // The window reaches the SYSTEM `--server` over the main channel, whose
        // program authorize_windows_main_ipc_connection has already checked. A
        // `false` answer means no owner is there, so the event is kept (#1464).
        if let Ok(conn) = crate::ipc::connect(1_000, "").await {
            return send_events(conn, events, true).await;
        }
        0
    }
}

/// Sends each event and waits for the owner's answer. `keep_on_refusal` (the
/// main channel): a `false` answer means nobody owns the queue there, so stop
/// and keep this event and the rest; on the `_service` channel any answer means
/// it was dealt with. No answer always keeps it.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn send_events(
    mut conn: crate::ipc::ConnectionTmpl<crate::ipc::ConnClient>,
    events: &[Value],
    keep_on_refusal: bool,
) -> usize {
    let mut handed = 0usize;
    for ev in events {
        if conn
            .send(&crate::ipc::Data::DataProtectionEvent(ev.to_string()))
            .await
            .is_err()
        {
            break;
        }
        match conn.next_timeout(3_000).await {
            Ok(Some(crate::ipc::Data::DataProtectionEventTaken(taken))) => {
                if keep_on_refusal && !taken {
                    break;
                }
                handed += 1;
            }
            _ => break,
        }
    }
    handed
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn requeue_session(mut events: Vec<Value>) {
    if let Ok(mut b) = SESSION_BUFFER.lock() {
        events.append(&mut b);
        *b = events;
    }
}

/// The service takes an event a session process handed over on the protected
/// `_service` channel (ipc.rs): only the fields it knows, within a size cap and
/// a per-minute rate, so a caller on that channel still can't feed it made-up
/// events or flood the queue. Returns whether it took it.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn take_service_event(json: &str) -> bool {
    // A whole handed-over event, with the policy name and up to MAX_NAMES file
    // names, is a few KB; the cap only stops a runaway, not a real event.
    if json.len() > MAX_EVENT_BYTES {
        return false;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(json) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    // Only the fields the service knows; anything else is refused. These are
    // exactly the fields queue_file_event / Tally::report put on an event.
    const KNOWN: [&str; 6] = [
        "event_source",
        "event_type",
        "action",
        "policy_id",
        "policy_name",
        "details",
    ];
    if obj.keys().any(|k| !KNOWN.contains(&k.as_str())) {
        return false;
    }
    // This slice raises file events only.
    if obj.get("event_source").and_then(Value::as_str) != Some("file") {
        return false;
    }
    if !event_rate_ok() {
        return false;
    }
    // Handed over by a session/window process, so it is the person's own side —
    // fine for a log, never a rule read or change. The receiver stamps this, not
    // the sender, so a window can't pass its event off as the other side (#1464).
    if let Some(details) = value.get_mut("details").and_then(Value::as_object_mut) {
        details.insert("side".to_owned(), Value::String("caller".to_owned()));
    }
    push_event(value);
    true
}

/// The largest handed-over event the service takes. A file event with a policy
/// name and 20 file names (up to a filesystem's 255 each) stays well under it.
const MAX_EVENT_BYTES: usize = 16 * 1024;

/// At most this many handed-over events a minute, so a session can't flood the
/// queue of the process that owns it.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn event_rate_ok() -> bool {
    const PER_MINUTE: u32 = 120;
    static WINDOW: Mutex<Option<(Instant, u32)>> = Mutex::new(None);
    let Ok(mut w) = WINDOW.lock() else { return false };
    let now = Instant::now();
    match &mut *w {
        Some((start, count)) if now.duration_since(*start) < Duration::from_secs(60) => {
            if *count >= PER_MINUTE {
                return false;
            }
            *count += 1;
        }
        _ => *w = Some((now, 1)),
    }
    true
}

/// Where the queued-but-unsent events are kept, so they survive a restart
/// before the loop sends them. The queue can hold file names, so it stays in
/// the admin-only place, never beside the world-readable kept copy. On Windows
/// the kept copy moved into its own Users-readable folder, so the queue stays
/// beside the install-time file in the admin-only parent instead (#1464).
/// Everywhere else the kept copy already sits in an admin-only or private
/// folder, so the queue sits next to it.
fn events_path() -> std::path::PathBuf {
    let name = format!(
        "{}_dataprotection_events.json",
        *hbb_common::config::APP_NAME.read().unwrap()
    );
    #[cfg(target_os = "windows")]
    if dataprotection::kept_is_managed() {
        return crate::headless::install_file_path().with_file_name(name);
    }
    dataprotection::kept_path().with_file_name(name)
}

/// Writes the queue to disk (best effort). Called whenever it changes. The
/// queue can hold file names, so only the service may read it — unlike the kept
/// policies, which stay world-readable for the session server. Windows (managed
/// SYSTEM): the admin/SYSTEM-only private writer; unix: owner-only, 0600 (#1464).
fn save_queue() {
    let Ok(q) = QUEUE.lock() else { return };
    let text = serde_json::to_string(&*q).unwrap_or_else(|_| "[]".into());
    let path = events_path();
    #[cfg(target_os = "windows")]
    if dataprotection::kept_is_managed() {
        let _ = crate::headless::windows::write_private_file(&path, text.as_bytes());
        return;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        if let Ok(mut f) = options.open(&path) {
            // An earlier run may have left it world-readable; make it owner-only.
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
            let _ = f.write_all(text.as_bytes());
        }
        return;
    }
    #[cfg(not(unix))]
    let _ = std::fs::write(&path, text);
}

/// Loads the queue from disk once at start, so events raised before a restart
/// are still sent.
pub fn load_queue() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Ok(text) = std::fs::read_to_string(events_path()) {
            if let Ok(list) = serde_json::from_str::<Vec<Value>>(&text) {
                if let Ok(mut q) = QUEUE.lock() {
                    *q = list;
                }
            }
        }
    });
}

/// Removes the kept copy and the queued events on uninstall, from the
/// admin-only shared place and the per-profile one both, so nothing of the Data
/// protection rules is left behind (#1464). Best effort — a file that isn't
/// there is fine. The cache is forgotten so a session process still running
/// stops enforcing at once. Run by `--purge-data-protection` from each
/// uninstaller (packaging scripts, the exe's and the MSI's removal on Windows,
/// Headless's install.ps1, the Mac uninstall helper, and `neodesk --uninstall`),
/// once the service is stopped, which would fetch them again.
pub fn purge() {
    let mut kept: Vec<std::path::PathBuf> = Vec::new();
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    kept.push(dataprotection::managed_kept_path());
    // On Windows the kept copy has its own Users-readable folder, while the
    // event queue stays beside the install-time file in the admin-only parent;
    // scan that folder for the queue as well (#1464). Elsewhere the queue sits
    // beside the kept copy, so the push above already covers it.
    #[cfg(target_os = "windows")]
    kept.push(crate::headless::install_file_path().with_file_name(format!(
        "{}_dataprotection_events.json",
        *hbb_common::config::APP_NAME.read().unwrap()
    )));
    kept.push(hbb_common::config::Config::path(format!(
        "{}_dataprotection.json",
        *hbb_common::config::APP_NAME.read().unwrap()
    )));
    for path in &kept {
        purge_at(path);
    }
    // Windows: the kept copy had a folder to itself under ProgramData; remove it
    // once its contents are gone so nothing of the rules is left behind (#1464).
    #[cfg(target_os = "windows")]
    if let Some(dir) = dataprotection::managed_kept_path().parent() {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => hbb_common::log::info!("[dataprotection] removed {}", dir.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                hbb_common::log::debug!("[dataprotection] {} stays: {err}", dir.display())
            }
        }
    }
    dataprotection::forget();
}

/// Removes the kept copy at `kept` and every event queue beside it. The queue's
/// name carries the app's name (Desktop, Companion, Headless), so each app's
/// queue in that folder goes — the kept copy's name is fixed. The install-time
/// file and anything else in the folder are left alone.
fn purge_at(kept: &std::path::Path) {
    remove_quietly(kept);
    if let Some(dir) = kept.parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with("_dataprotection_events.json")
                {
                    remove_quietly(&entry.path());
                }
            }
        }
    }
}

fn remove_quietly(path: &std::path::Path) {
    match std::fs::remove_file(path) {
        Ok(()) => hbb_common::log::info!("[dataprotection] removed {}", path.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => hbb_common::log::debug!("[dataprotection] {} stays: {err}", path.display()),
    }
}

/// Remembers that the kept copy was found damaged, so it is reported once and
/// not on every send; a good read clears it.
static KEPT_DAMAGE_REPORTED: Mutex<bool> = Mutex::new(false);

/// Loads the kept copy into the enforcement's cache at start, so the rules hold
/// offline and across a restart before the first fetch of this run. A missing
/// copy is "no policy kept since the join" — transfers behave as today. A copy
/// that is there but can't be read or doesn't parse is **damaged**: it is
/// reported and the cache keeps whatever it already holds, never read as "no
/// rules".
pub fn load_kept() {
    // Where an elevated service keeps the copy (a root service on Linux and
    // macOS, or the SYSTEM host process on an installed Windows app) it is read
    // with the owner-and-mode check, so a person without administrator rights
    // can neither drop the rules nor swap in weaker ones. Everywhere else one
    // process owns it in its own profile.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    let outcome = if dataprotection::kept_is_managed() {
        match dataprotection::read_managed_kept() {
            Ok(Some(text)) => kept_outcome(Ok(text)),
            Ok(None) => KeptOutcome::Absent,
            Err(why) => KeptOutcome::Damaged(why),
        }
    } else {
        kept_outcome(std::fs::read_to_string(dataprotection::kept_path()))
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let outcome = kept_outcome(std::fs::read_to_string(dataprotection::kept_path()));
    match outcome {
        KeptOutcome::Load(answer) => match dataprotection::parse(&answer) {
            Some(parsed) => {
                dataprotection::set_file_policies(parsed.file_policies);
                *KEPT_DAMAGE_REPORTED.lock().unwrap() = false;
            }
            // Valid JSON but not a policy list: damaged, keep the last rules.
            None => report_kept_damage("is not a policy list"),
        },
        // No kept copy: no server governs this computer (the fetch loop removes
        // it when the server is gone), so nothing is enforced any more.
        KeptOutcome::Absent => dataprotection::forget(),
        KeptOutcome::Damaged(why) => report_kept_damage(&why),
    }
}

/// What a read of the kept copy means.
enum KeptOutcome {
    /// A good copy: apply its policies (an empty list is a real "no rules").
    Load(Value),
    /// No copy yet — nothing kept since the join.
    Absent,
    /// There but damaged (unreadable or not JSON): report, keep the cache.
    Damaged(String),
}

fn kept_outcome(read: std::io::Result<String>) -> KeptOutcome {
    match read {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(answer) => KeptOutcome::Load(answer),
            Err(err) => KeptOutcome::Damaged(format!("doesn't parse: {err}")),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => KeptOutcome::Absent,
        Err(err) => KeptOutcome::Damaged(format!("can't be read: {err}")),
    }
}

/// Reports a kept copy that is there but damaged, once until a good read. The
/// cache keeps its last rules, so a damaged copy never switches enforcement
/// off; an administrator sees a computer that lost its rules file.
fn report_kept_damage(why: &str) {
    if !std::mem::replace(&mut *KEPT_DAMAGE_REPORTED.lock().unwrap(), true) {
        hbb_common::log::warn!("[dataprotection] the kept copy {why}; keeping the last rules");
        queue_event(
            "policy_cache_unreadable",
            "log",
            json!({ "reason": "kept_copy_unreadable" }),
        );
    }
}

/// One tick of the loop: fetch the policies, keep them, apply them, and report.
/// Called from the hbbs sync loop next to `resource_policy::sync`.
pub async fn sync() {
    if crate::onboard::is_quick_support() {
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if fetch_by_here() == FetchBy::RootService {
        // An installed desktop or Companion: the root service fetches the rules,
        // keeps the root-owned copy and sends the events (start_root_service),
        // with the device token resource_policy already hands it — no second
        // token path, and no copy a person without administrator rights can
        // change. This session process only forwards the events the gate
        // buffered, over the same protected service channel, and re-reads the
        // shared, root-owned copy each tick so its gate follows the rules the
        // service keeps — also when the service wrote them after this process
        // started (#1464).
        load_kept();
        hand_events_to_service().await;
        return;
    }
    // No root service here: Headless (which runs as the service), an app that
    // isn't installed, or an installed Windows app (whose host process is
    // SYSTEM, started by the service). This process keeps and sends, so the gate
    // in it queues straight. An app that isn't installed keeps the copy in the
    // person's own profile, so it reports the file rules "part", not "all".
    IS_SERVICE.store(true, std::sync::atomic::Ordering::Relaxed);
    load_queue();
    run_tick(own_fetch_applies(), true).await;
}

/// Marks this process as the owner of the event queue — it keeps and sends
/// events itself, so the gate in it queues straight rather than handing them to
/// a root service over IPC. True for Headless, an app that isn't installed, and
/// an installed Windows app (the SYSTEM host process does the fetch); false for
/// a unix session process that defers to its root service. Set at startup so
/// the gate never races the first fetch tick (the sync loop also sets it).
pub fn mark_owner_process() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if fetch_by_here() == FetchBy::RootService {
        return;
    }
    IS_SERVICE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// How thoroughly this computer holds the file rules, for the per-type report:
/// from a place a person without administrator rights can't change (a service),
/// or from the person's own profile where a local administrator could remove
/// them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Applies {
    Fully,
    Partly,
}

/// Whether an own fetch in this process is out of the person's reach. Headless
/// runs as the service, and an installed Windows app's host process runs as
/// SYSTEM and keeps the copy under ProgramData where a person without
/// administrator rights can't change it — both "all". An app that isn't
/// installed runs as the person, who could change or delete the kept copy in
/// their own profile — "part".
/// Who fetches and keeps the data protection rules on this computer — the one
/// place that answers "who fetches" per kind of app, so a change to the split is
/// caught by a test (#1464).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FetchBy {
    /// The root service fetches and keeps a root-owned copy (an installed
    /// desktop or Companion on Linux/macOS); the session process only forwards
    /// events over the protected channel.
    RootService,
    /// This process fetches, out of the person's reach: Headless (it is the
    /// service), or an installed Windows app (its host runs as SYSTEM with an
    /// admin-only kept copy). Reported "all".
    OwnFully,
    /// This process fetches but keeps the copy in the person's own profile, where
    /// a local administrator could remove it: an app that isn't installed.
    /// Reported "part".
    OwnPartly,
}

/// The fetch owner from the facts that decide it. Pure, so the matrix is tested
/// without a machine of each kind. On Linux/macOS an installed, non-Headless app
/// defers to the root service (same split as resource_policy::uses_root_service);
/// otherwise this process fetches, fully when it is out of the person's reach.
fn fetch_by(
    installed: bool,
    headless: bool,
    windows: bool,
    kept_managed: bool,
    elevated: bool,
) -> FetchBy {
    if installed && !headless && !windows {
        FetchBy::RootService
    } else if headless || (windows && kept_managed && elevated) {
        // Fully only when this process can actually write the admin-only copy:
        // the Windows SYSTEM service, not the person's own non-elevated app
        // window, which applies to its own calls ("part"), not to all (#1464).
        FetchBy::OwnFully
    } else {
        FetchBy::OwnPartly
    }
}

/// Whether an installed service (or daemon) is present, by platform.
fn installed_service() -> bool {
    #[cfg(target_os = "linux")]
    {
        return crate::platform::linux::has_installed_service();
    }
    #[cfg(target_os = "macos")]
    {
        return crate::platform::macos::is_installed_daemon(false);
    }
    #[cfg(target_os = "windows")]
    {
        return crate::platform::is_installed();
    }
    #[allow(unreachable_code)]
    false
}

/// Whether the kept copy sits in the admin-only place (an installed Windows app,
/// SYSTEM). Only Windows keeps it out of the person's reach from an own fetch.
fn kept_managed_here() -> bool {
    #[cfg(target_os = "windows")]
    {
        return crate::dataprotection::kept_is_managed();
    }
    #[allow(unreachable_code)]
    false
}

/// The fetch owner on this computer now.
fn fetch_by_here() -> FetchBy {
    fetch_by(
        installed_service(),
        crate::headless::ENABLED,
        cfg!(windows),
        kept_managed_here(),
        crate::resource_control::is_elevated(),
    )
}

fn own_fetch_applies() -> Applies {
    match fetch_by_here() {
        FetchBy::OwnPartly => Applies::Partly,
        _ => Applies::Fully,
    }
}

/// One turn of the fetch: read the policies, keep them, apply them, report which
/// types hold and how far, and send any queued events. Runs in whichever process
/// owns the queue — the root service, or the own-fetch process (Headless,
/// not-installed, or Windows). `lift_when_unenrolled` drops the rules when no
/// server governs this computer (the own-fetch process is the device's own
/// identity, so no token means unenrolled); the root service keeps the last
/// rules instead, since its token arrives from the session over IPC and a
/// transient miss must not lift them (mirrors resource_policy's service loop).
async fn run_tick(applies: Applies, lift_when_unenrolled: bool) {
    let base = api_base();
    let device_id = Config::get_id();
    let Some(token) = usable_token(&base, &device_id) else {
        if lift_when_unenrolled {
            dataprotection::forget();
            let _ = std::fs::remove_file(dataprotection::kept_path());
        }
        return;
    };
    let enrolled = format!("{base} {device_id} {token}");
    let due = GATE.lock().unwrap().due(&enrolled, Instant::now());
    if due {
        let outcome = fetch_and_apply(&base, &device_id, &token, applies).await;
        // The read itself can take a while
        GATE.lock().unwrap().read(outcome, Instant::now(), poll::random());
    }
    // Send anything queued while offline, even between polls.
    flush_events(&base, &device_id, &token).await;
}

/// The device token for the server in this process's config, usable for this
/// device, unless an administrator's word for the server is withheld.
fn usable_token(base: &str, device_id: &str) -> Option<String> {
    let stored = enrollment::StoredToken::load();
    (!base.is_empty() && !device_id.is_empty())
        .then(|| stored.usable_for(device_id, base).map(str::to_owned))
        .flatten()
        .filter(|_| !crate::server_rights::withheld())
}

/// Starts the root service's own fetch loop, mirroring
/// `resource_policy::start_root_service`: only the elevated service keeps the
/// root-owned copy and owns the event queue, so a person without administrator
/// rights can change neither the rules nor the events. The session process hands
/// it the device token through resource_policy and its blocked/logged events
/// over IPC.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn start_root_service() {
    if !crate::resource_control::is_elevated() {
        return;
    }
    std::thread::spawn(service_loop);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
async fn service_loop() {
    // This process owns the queue and keeps the root-owned copy, so a gate in a
    // session process hands its events here (IS_SERVICE true → the service takes
    // them). The token arrives from the session via resource_policy.
    IS_SERVICE.store(true, std::sync::atomic::Ordering::Relaxed);
    load_queue();
    load_kept();
    loop {
        if service_should_lift(crate::server_rights::withheld(), crate::server_rights::undecided()) {
            // The computer has left this server's management (an administrator
            // withdrew it, or it moved servers), so drop the rules and the kept
            // copy — as resource_policy stops applying its rules. A token missing
            // for a moment at start is `undecided`, not this, so a brief gap never
            // lifts them; and a server change re-fetches the new server's rules.
            dataprotection::forget();
            let _ = std::fs::remove_file(dataprotection::kept_path());
        } else {
            run_tick(Applies::Fully, false).await;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// Whether the root service drops the rules now. It lifts only when the computer
/// is settled as not managed by a server (`withheld` and no longer `undecided`):
/// a token merely missing for a moment at start is still `undecided`, so a brief
/// gap keeps the rules. A server change is not a lift — the next fetch replaces
/// them with the new server's. Mirrors resource_policy's "the server, not a
/// local gap, lifts".
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn service_should_lift(withheld: bool, undecided: bool) -> bool {
    withheld && !undecided
}

async fn fetch_and_apply(base: &str, device_id: &str, token: &str, applies: Applies) -> Result<(), Failed> {
    // Unsigned, badly signed, replayed, foreign or unreachable: keep the last
    // rules in force, never switch enforcement off on an unsigned answer.
    let text = read_policies(base, token).await.map_err(|why| {
        note_unread(Some(&why.text));
        why.failed
    })?;
    note_unread(None);
    let Ok(answer) = serde_json::from_str::<Value>(&text) else {
        hbb_common::log::warn!("[dataprotection] the signed answer is not JSON; keeping the last rules");
        return Err(Failed::Refused);
    };
    let Some(parsed) = dataprotection::parse(&answer) else {
        // Signed, but not a policy list (valid JSON, not an array): damaged.
        // Keep the last rules in force, never read as "no rules".
        hbb_common::log::warn!(
            "[dataprotection] the signed answer is not a policy list; keeping the last rules"
        );
        return Err(Failed::Refused);
    };
    dataprotection::set_file_policies(parsed.file_policies.clone());
    // Keep the raw answer, root-owned and world-readable, for offline + restart
    // and for the session server to read.
    if let Err(err) = dataprotection::write_kept(text.as_bytes()) {
        hbb_common::log::debug!("[dataprotection] keeping the policies: {err}");
    }
    dataprotection::log_support(&parsed.support);
    report_support(base, device_id, token, &parsed.support, applies).await;
    Ok(())
}

/// Reads the policies sealed and signed the same way `resource_policy` reads
/// its rules (#1297): the answer is authenticated by the server's seal before
/// it is acted on. Only a signed answer is taken; there is no unsigned
/// fallback, since no released app reads these rules yet.
async fn read_policies(base: &str, token: &str) -> Result<String, Why> {
    use super::signed_answer::{self, Kind};
    let (_, nonce_text) = signed_answer::nonce();
    let url = format!("{base}/api/nd/dlp-policies?nonce={nonce_text}");
    policy_read_outcome(
        sealed_rule::read_or_why(Kind::DlpPolicies, &url, "GET", None, token, TIMEOUT).await,
    )
}

/// What to do with a sealed DLP read. Only a signed `2xx` answer is acted on;
/// everything else keeps the rules already in force, and says why: the server
/// doesn't seal these or refused the read (`Unsealed`), a badly signed, replayed
/// or foreign answer (the seal won't open, so the read holds), and an
/// unreachable server. An empty list counts only on a signed answer.
fn policy_read_outcome((read, why): (sealed_rule::Read, Option<Why>)) -> Result<String, Why> {
    match read {
        sealed_rule::Read::Opened { status, body } if (200..300).contains(&status) => Ok(body),
        sealed_rule::Read::Opened { status, body } => Err(Why {
            failed: poll::refusal(status, &body),
            text: format!("the server answered HTTP {status}"),
        }),
        _ => Err(why.unwrap_or(Why {
            failed: Failed::Refused,
            text: "the server gave no sealed answer".to_owned(),
        })),
    }
}

/// Says why the rules could not be read, once per reason until they are read
/// again. Without the rules nothing new applies: the last ones stay, and right
/// after joining there are none yet.
fn note_unread(why: Option<&str>) {
    static SAID: Mutex<Option<String>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap();
    if said.as_deref() == why {
        return;
    }
    if let Some(why) = why {
        hbb_common::log::warn!("[dataprotection] the rules could not be read: {why}; what was there stays");
    }
    *said = why.map(str::to_owned);
}

/// The report last accepted by the server, as (server + token identity, body),
/// so it is sent when it changes and again on a new join or server change (when
/// the stored report may be gone), but not every tick.
static LAST_SUPPORT: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Reports which types this device applies, so the page can show, per device,
/// which rules it carries and since when. Stored on the server like
/// resource-policy's report (POST /api/nd/dlp-policies/report), not as an event.
async fn report_support(
    base: &str,
    device_id: &str,
    token: &str,
    support: &[dataprotection::TypeSupport],
    applies: Applies,
) {
    // Trim each field to the server's limit and drop control characters, so one
    // long reason can't 400 the whole report. An empty list clears the report.
    let types: Vec<Value> = support.iter().map(|t| support_type_report(t, applies)).collect();
    let body = json!({ "types": types }).to_string();
    let ident = format!("{base}\n{token}");
    if LAST_SUPPORT.lock().map(|l| l.as_ref() == Some(&(ident.clone(), body.clone()))).unwrap_or(false) {
        return;
    }
    let url = format!("{base}/api/nd/dlp-policies/report");
    if post_sealed(&url, device_id, token, &body).await {
        if let Ok(mut l) = LAST_SUPPORT.lock() {
            *l = Some((ident, body));
        }
    }
}

/// One type's line in the per-type report: whether the app applies this type,
/// and when it does, whether it holds it fully (from a service out of the
/// person's reach) or only in part (an app that isn't installed keeps the copy
/// in the person's own profile, where a local administrator could remove it).
/// The Devices tab rolls these up to "applies all / part / not yet".
fn support_type_report(t: &dataprotection::TypeSupport, applies: Applies) -> Value {
    let partial = t.supported && applies == Applies::Partly;
    // A short code the console says in the reader's language, with the English
    // wording as a fallback. The person at the computer — not only an
    // administrator — can remove rules kept in their own profile.
    let (reason_code, reason): (&str, String) = if !t.supported {
        (t.reason_code.as_str(), t.reason.clone())
    } else if partial {
        (
            "removable",
            "The rules are kept in the person's own folder, so somebody at the computer could remove them."
                .to_string(),
        )
    } else {
        ("", String::new())
    };
    json!({
        "policy_type": clip(&t.policy_type, 100),
        "supported": t.supported,
        "partial": partial,
        "reason_code": reason_code,
        "reason": clip(&reason, 200),
    })
}

/// Trims a field to the server's character limit and drops control characters.
fn clip(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// Sends the queued events to POST /api/nd/dlp-events, oldest first. One the
/// server accepts (2xx) is gone; one it refuses for good (400, 413, 422) is
/// dropped with a log line so it can't block the rest; anything else (held,
/// unreachable, busy, a 5xx) keeps this one and the rest for the next tick.
/// Each event is sealed the same way resource-policy's reports are (#1297).
async fn flush_events(base: &str, device_id: &str, token: &str) {
    let events: Vec<Value> = {
        let Ok(mut q) = QUEUE.lock() else { return };
        if q.is_empty() {
            return;
        }
        std::mem::take(&mut *q)
    };
    for (i, event) in events.iter().enumerate() {
        match send_event(base, device_id, token, event).await {
            SendOutcome::Sent => {}
            SendOutcome::Dropped => {
                hbb_common::log::warn!("[dataprotection] dropping an event the server refused for good");
            }
            SendOutcome::Retry => {
                // Keep this one and the rest for the next tick, in order.
                requeue(events[i..].to_vec());
                save_queue();
                return;
            }
        }
    }
    save_queue();
}

/// What became of one event send.
enum SendOutcome {
    /// The server took it (2xx).
    Sent,
    /// The server refused it for good (400, 413, 422): drop it.
    Dropped,
    /// A held, unreachable, busy or 5xx answer: keep it for the next tick.
    Retry,
}

/// Maps an inner HTTP status to what to do with the event.
fn event_outcome(status: u16) -> SendOutcome {
    match status {
        200..=299 => SendOutcome::Sent,
        400 | 413 | 422 => SendOutcome::Dropped,
        _ => SendOutcome::Retry,
    }
}

/// Sends one event, sealed when the server seals these calls, else over https.
async fn send_event(base: &str, device_id: &str, token: &str, event: &Value) -> SendOutcome {
    use super::signed_answer::Kind;
    let url = format!("{base}/api/nd/dlp-events");
    let body = event.to_string();
    match super::sealed_rule::read(Kind::DlpPolicies, &url, "POST", Some(body.clone()), token, TIMEOUT)
        .await
    {
        super::sealed_rule::Read::Opened { status, .. } => event_outcome(status),
        // Held or unreachable: keep the event for the next tick.
        super::sealed_rule::Read::Hold | super::sealed_rule::Read::Unreachable => SendOutcome::Retry,
        // The server doesn't seal these: send it over https as before.
        super::sealed_rule::Read::Unsealed => post_event_https(&url, device_id, token, &body).await,
    }
}

/// POSTs a body sealed like resource-policy's report; true on a 2xx. Used for
/// the per-type report, where there is nothing to keep for a retry.
async fn post_sealed(url: &str, device_id: &str, token: &str, body: &str) -> bool {
    use super::signed_answer::Kind;
    match super::sealed_rule::read(Kind::DlpPolicies, url, "POST", Some(body.to_owned()), token, TIMEOUT)
        .await
    {
        super::sealed_rule::Read::Opened { status, .. } => (200..300).contains(&status),
        super::sealed_rule::Read::Hold | super::sealed_rule::Read::Unreachable => false,
        super::sealed_rule::Read::Unsealed => {
            matches!(post_event_https(url, device_id, token, body).await, SendOutcome::Sent)
        }
    }
}

async fn post_event_https(url: &str, device_id: &str, token: &str, body: &str) -> SendOutcome {
    let Some(client) = http_client(url).await else {
        return SendOutcome::Retry;
    };
    match client
        .post(url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_owned())
        .timeout(TIMEOUT)
        .send()
        .await
    {
        Ok(resp) => event_outcome(resp.status().as_u16()),
        Err(_) => SendOutcome::Retry,
    }
}

fn requeue(mut events: Vec<Value>) {
    if let Ok(mut q) = QUEUE.lock() {
        events.append(&mut q);
        *q = events;
    }
}

/// Takes and clears the queued events, for tests that drive the enforcement and
/// check the (nameless) events it raised. Drains both the service queue and the
/// session hand-over buffer, so the test sees the event whichever path it took.
#[cfg(test)]
pub(crate) fn take_queued_for_test() -> Vec<Value> {
    let mut out = std::mem::take(&mut *QUEUE.lock().unwrap());
    out.append(&mut std::mem::take(&mut *SESSION_BUFFER.lock().unwrap()));
    out
}

/// The event queue for one test alone, emptied: a test that reads the queue
/// holds this, or a test beside it takes its events.
#[cfg(test)]
pub(crate) fn queue_for_test() -> std::sync::MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let guard = ONE_AT_A_TIME.lock().unwrap_or_else(|failed| failed.into_inner());
    let _ = take_queued_for_test();
    guard
}

async fn http_client(url: &str) -> Option<reqwest::Client> {
    if url.to_ascii_lowercase().starts_with("https://") {
        super::create_http_client_async_with_url_strict(url)
            .await
            .map_err(|err| hbb_common::log::warn!("[dataprotection] TLS: {err}"))
            .ok()
    } else {
        Some(create_http_client_async_with_url(url).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_fetches_the_rules_per_kind_of_app() {
        use FetchBy::*;
        // (installed, headless, windows, kept_managed, elevated)
        // Headless is the service, so it fetches in its own process, fully,
        // on every system (it is elevated).
        assert_eq!(fetch_by(true, true, false, false, true), OwnFully, "Linux/macOS Headless");
        assert_eq!(fetch_by(true, true, true, false, true), OwnFully, "Windows Headless");
        assert_eq!(fetch_by(false, true, false, false, true), OwnFully, "Headless build, service not yet registered");
        // An installed desktop or Companion on Linux/macOS defers to the root
        // service (the only path out of the person's reach there).
        assert_eq!(fetch_by(true, false, false, false, true), RootService, "installed Linux/macOS desktop or Companion");
        // On Windows an installed app reports "all" only from the elevated
        // SYSTEM service that actually writes the admin-only copy. The person's
        // own non-elevated app window applies to its own calls ("part"), and
        // without the copy yet it is "part" too.
        assert_eq!(fetch_by(true, false, true, true, true), OwnFully, "installed Windows, SYSTEM service");
        assert_eq!(fetch_by(true, false, true, true, false), OwnPartly, "installed Windows, non-elevated app window");
        assert_eq!(fetch_by(true, false, true, false, true), OwnPartly, "installed Windows, no admin-only copy yet");
        // Not installed on any system: the copy sits in the person's profile,
        // which a local administrator could remove — "part".
        assert_eq!(fetch_by(false, false, false, false, false), OwnPartly, "Linux/macOS not installed");
        assert_eq!(fetch_by(false, false, true, false, false), OwnPartly, "Windows not installed");
        // The root-service split is exactly resource_policy's on Linux/macOS:
        // the root service owns it when installed and not Headless.
        for installed in [false, true] {
            for headless in [false, true] {
                assert_eq!(
                    fetch_by(installed, headless, false, false, true) == RootService,
                    installed && !headless,
                    "unix root-service split: installed={installed} headless={headless}"
                );
            }
        }
    }

    #[test]
    fn purge_removes_the_kept_copy_and_every_event_queue_beside_it() {
        // On uninstall the kept copy and every app's event queue in its folder
        // go, while the install-time file and other files stay (#1464).
        let dir = std::env::temp_dir().join(format!("nd-dlp-purge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("neodesk-dataprotection.json");
        let q_desktop = dir.join("NeoDesk Desktop_dataprotection_events.json");
        let q_companion = dir.join("NeoDesk Companion_dataprotection_events.json");
        let install = dir.join("neodesk-install.txt");
        for (p, c) in [(&kept, "[]"), (&q_desktop, "[]"), (&q_companion, "[]"), (&install, "x")] {
            std::fs::write(p, c).unwrap();
        }
        purge_at(&kept);
        let gone = (kept.exists(), q_desktop.exists(), q_companion.exists());
        let install_stays = install.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(gone, (false, false, false), "kept copy and both queues must go");
        assert!(install_stays, "purge must not touch the install-time file");
    }

    #[test]
    fn a_not_installed_app_reports_the_file_rules_as_part() {
        use dataprotection::TypeSupport;
        let supported = TypeSupport {
            policy_type: "file_transfer".into(),
            supported: true,
            reason_code: String::new(),
            reason: String::new(),
        };
        let unsupported = TypeSupport {
            policy_type: "usb".into(),
            supported: false,
            reason_code: "unsupported_type".into(),
            reason: "This rule type isn't supported yet.".into(),
        };
        // From a service (root service / Headless), the file rules hold fully.
        let full = support_type_report(&supported, Applies::Fully);
        assert_eq!(full["supported"], true);
        assert_eq!(full["partial"], false);
        assert_eq!(full["reason"], "");
        assert_eq!(full["reason_code"], "");
        // An app that isn't installed: supported, but only in part. The code lets
        // the console say it in the reader's language; the English names the
        // person at the computer, not an administrator.
        let part = support_type_report(&supported, Applies::Partly);
        assert_eq!(part["supported"], true);
        assert_eq!(part["partial"], true);
        assert_eq!(part["reason_code"], "removable");
        assert!(part["reason"].as_str().unwrap().contains("somebody at the computer"));
        // An unsupported type stays unsupported whichever way, keeping its code.
        let uns = support_type_report(&unsupported, Applies::Partly);
        assert_eq!(uns["supported"], false);
        assert_eq!(uns["partial"], false);
        assert_eq!(uns["reason_code"], "unsupported_type");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_lifts_on_leaving_but_not_on_a_momentary_miss() {
        // Settled as not managed (the computer left its server): lift.
        assert!(service_should_lift(true, false));
        // A token missing for a moment at start (still undecided): keep.
        assert!(!service_should_lift(true, true));
        // Managed: keep (a server change is a re-fetch, handled by the fetch,
        // not a lift here).
        assert!(!service_should_lift(false, false));
        assert!(!service_should_lift(false, true));
    }

    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn the_policies_are_read_at_start_and_every_five_minutes() {
        let t0 = Instant::now();
        let mut gate = Gate::default();
        assert!(gate.due("server", t0));
        gate.read(Ok(()), t0, 0.0);
        // Another registration doesn't matter then
        gate.registered(at(t0, 30), Duration::ZERO);
        assert!(!gate.due("server", at(t0, 299)));
        assert!(gate.due("server", at(t0, 300)));
        // Nor after a refusal, which the next seconds don't change
        gate.read(Err(Failed::Refused), at(t0, 300), 0.0);
        gate.registered(at(t0, 301), Duration::ZERO);
        assert!(!gate.due("server", at(t0, 599)));
        assert!(gate.due("server", at(t0, 600)));
        // Another server has other rules
        gate.read(Ok(()), at(t0, 600), 0.0);
        assert!(gate.due("another", at(t0, 603)));
    }

    /// The first read after joining can be faster than the registration of the
    /// device's key, and the network can come late (#662).
    #[test]
    fn a_read_before_the_key_or_the_network_is_there_is_repeated_soon() {
        let t0 = Instant::now();
        for why in [Failed::NoKey, Failed::NoConnection] {
            let mut gate = Gate::default();
            assert!(gate.due("server", t0));
            let mut now = 0;
            for wait in [10, 20, 40, 80, 160, 300, 300] {
                gate.read(Err(why), at(t0, now), 0.0);
                assert!(!gate.due("server", at(t0, now + wait - 1)), "{why:?} {wait}");
                now += wait;
                assert!(gate.due("server", at(t0, now)), "{why:?} {wait}");
            }
            // The registration it waits for brings the next one
            gate.read(Err(why), at(t0, now), 0.0);
            gate.registered(at(t0, now + 1), Duration::from_secs(2));
            assert!(!gate.due("server", at(t0, now + 2)));
            assert!(gate.due("server", at(t0, now + 3)), "{why:?}");
            gate.read(Ok(()), at(t0, now + 3), 0.0);
            assert!(!gate.due("server", at(t0, now + 302)));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_takes_the_real_event_the_gate_makes() {
        let _queue = queue_for_test();
        // The real event is what Tally::report / queue_file_event build: it
        // carries policy_id and policy_name and, when the policy shows them, the
        // file names. Before the #1464 review the service refused exactly this
        // (unknown keys policy_id/policy_name) and the caller dropped it. Prove
        // a real event with a full set of 20 long names is taken.
        let names: Vec<String> = (0..MAX_NAMES)
            .map(|i| format!("{}{i}.exe", "n".repeat(240)))
            .collect();
        let real = json!({
            "event_source": "file",
            "event_type": "file_transfer_blocked",
            "action": "block",
            "policy_id": 5,
            "policy_name": "Block executables",
            "details": { "direction": "outgoing", "count": 20, "files": names },
        })
        .to_string();
        assert!(real.len() > 4096, "20 long names overflow the old 4 KB cap");
        assert!(take_service_event(&real), "a real event with policy and names is taken");
        assert_eq!(take_queued_for_test().len(), 1);
        // A field the service doesn't know (a top-level file_name) is refused.
        assert!(!take_service_event(
            r#"{"event_source":"file","action":"block","file_name":"secret.exe"}"#
        ));
        // A source other than file, a non-object, bad JSON, and a runaway body
        // past the cap are all refused.
        assert!(!take_service_event(r#"{"event_source":"usb","action":"block"}"#));
        assert!(!take_service_event("[]"));
        assert!(!take_service_event("not json"));
        assert!(!take_service_event(&format!(
            r#"{{"event_source":"file","details":"{}"}}"#,
            "x".repeat(MAX_EVENT_BYTES + 1000)
        )));
        // None of the refused ones reached the queue.
        assert!(take_queued_for_test().is_empty());
    }

    #[test]
    fn the_receiver_stamps_a_handed_over_event_as_the_caller_side() {
        let _queue = queue_for_test();
        // The window's event carries no "side"; the receiver stamps side:caller
        // so a window can't pass its event off as the other side (#1464).
        let ev = json!({
            "event_source": "file",
            "event_type": "file_transfer_blocked",
            "action": "block",
            "policy_id": 1,
            "policy_name": "Block executables",
            "details": { "direction": "outgoing", "count": 1 },
        })
        .to_string();
        assert!(take_service_event(&ev));
        let q = take_queued_for_test();
        assert_eq!(q[0]["details"]["side"], "caller");
    }

    #[test]
    fn an_event_is_queued_with_the_action_and_no_file_name() {
        // In a test this process isn't the service, so the event waits in the
        // session buffer; take_queued_for_test drains both paths.
        let _queue = queue_for_test();
        queue_event("transfer_blocked", "block", json!({"count": 1}));
        let q = take_queued_for_test();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0]["event_source"], "file");
        assert_eq!(q[0]["action"], "block");
        assert!(q[0].get("file_name").is_none() && q[0]["details"].get("name").is_none());
    }

    #[test]
    fn a_transfer_reports_one_event_with_the_strongest_policy_and_a_count() {
        use crate::dataprotection::{decision::Action, Hit};
        let hit = |action, id, name: &str, show| Hit {
            action,
            policy_id: id,
            policy_name: name.to_string(),
            show_names: show,
        };
        let _queue = queue_for_test();
        // A folder: a logged file, then two blocked by different policies. Block
        // beats log, and the first blocking policy names the event.
        let mut t = Tally::default();
        t.add(hit(Action::Log, 9, "Log pdfs", true), "/a/notes.pdf");
        t.add(hit(Action::Block, 5, "Block exe", true), "/a/setup.exe");
        t.add(hit(Action::Block, 7, "Other", false), "/a/tool.exe");
        t.report("outgoing");
        let q = take_queued_for_test();
        assert_eq!(q.len(), 1, "one event per transfer, not one per file");
        assert_eq!(q[0]["event_type"], "file_transfer_blocked");
        assert_eq!(q[0]["policy_id"], 5);
        assert_eq!(q[0]["policy_name"], "Block exe");
        assert_eq!(q[0]["details"]["direction"], "outgoing");
        // The log is dropped (block is stronger); the two blocked are counted.
        assert_eq!(q[0]["details"]["count"], 2);
        // The naming policy shows names, so the blocked files are listed by base name.
        assert_eq!(q[0]["details"]["files"], json!(["setup.exe", "tool.exe"]));

        // A policy that does not show names carries no file list.
        let _ = take_queued_for_test();
        let mut t2 = Tally::default();
        t2.add(hit(Action::Block, 7, "Other", false), "/a/secret.exe");
        t2.report("incoming");
        let q2 = take_queued_for_test();
        assert_eq!(q2[0]["details"]["count"], 1);
        assert!(q2[0]["details"].get("files").is_none());
    }

    /// The four ways a policy answer can be wrong are all taken for "no answer",
    /// so the rules already in force are kept. Only a signed 2xx answer is
    /// acted on, and then an empty list is a real "no rules". Mirrors how
    /// resource-policy reads its rules, minus the unsigned fallback.
    #[test]
    fn only_a_signed_answer_is_acted_on() {
        use super::super::sealed_rule::Read;
        let opened = |status, body: &str| (Read::Opened { status, body: body.to_owned() }, None);
        let failed = |read, failed, text: &str| {
            let why = Why { failed, text: text.to_owned() };
            policy_read_outcome((read, Some(why))).unwrap_err()
        };
        // A signed 2xx answer is acted on, an empty list included.
        for list in ["[{\"policy_type\":\"file_transfer\"}]", "[]"] {
            assert_eq!(policy_read_outcome(opened(200, list)).unwrap(), list);
        }
        // A signed non-2xx answer (e.g. the device was removed) keeps the rules.
        for (status, why) in [(403, Failed::Refused), (503, Failed::NoConnection)] {
            assert_eq!(policy_read_outcome(opened(status, "")).unwrap_err().failed, why);
        }
        // Unsigned (the server doesn't seal these), badly signed, replayed or
        // foreign (the seal won't open, so the read holds), refused, or an
        // unreachable server -> keep, and the reason is the one of the read.
        for (read, why, text) in [
            (Read::Unsealed, Failed::Refused, "the server doesn't seal them"),
            (Read::Unsealed, Failed::NoKey, "the server has no key for this device yet"),
            (Read::Hold, Failed::Refused, "the server refused the sealed request"),
            (Read::Unreachable, Failed::NoConnection, "the server can't be reached"),
        ] {
            assert_eq!(failed(read, why, text), Why { failed: why, text: text.to_owned() });
        }
    }

    /// The kept copy: a good one loads (an empty list is a real "no rules"); a
    /// missing one is nothing kept yet; one that is there but damaged or
    /// unreadable is reported and never taken for "no rules".
    #[test]
    fn a_damaged_kept_copy_is_reported_not_taken_for_no_rules() {
        use std::io::{Error, ErrorKind};
        assert!(matches!(kept_outcome(Ok("[]".into())), KeptOutcome::Load(_)));
        assert!(matches!(
            kept_outcome(Ok("[{\"policy_type\":\"file_transfer\"}]".into())),
            KeptOutcome::Load(_)
        ));
        assert!(matches!(
            kept_outcome(Err(Error::from(ErrorKind::NotFound))),
            KeptOutcome::Absent
        ));
        // There but can't be read, or there but not JSON: damaged, reported.
        assert!(matches!(
            kept_outcome(Err(Error::from(ErrorKind::PermissionDenied))),
            KeptOutcome::Damaged(_)
        ));
        assert!(matches!(kept_outcome(Ok("not json".into())), KeptOutcome::Damaged(_)));

        // The report is queued once and carries no file name.
        let _queue = queue_for_test();
        *KEPT_DAMAGE_REPORTED.lock().unwrap() = false;
        report_kept_damage("doesn't parse");
        report_kept_damage("doesn't parse");
        let events = take_queued_for_test();
        assert_eq!(events.len(), 1, "reported once: {events:?}");
        assert_eq!(events[0]["event_source"], "file");
        assert!(events[0]["details"].get("name").is_none());
    }
}
