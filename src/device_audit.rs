//! The device audit file in the app (hbb_common::audit): which process
//! writes it, the switches that turn it on, and the events only this app
//! knows of (its settings, its service, the session hosts it hears from).
//!
//! # Switches
//!
//! Two config options, off unless set to `Y`. The server sets them in a
//! strategy's `config_options` (hbbs_http/sync.rs), where they are managed
//! options: while the strategy sets them, nobody changes them on the
//! device. Locally only an administrator sets them (`--option`, or a
//! process unlocked like for the other locked settings, settings_lock.rs).
//!
//! # One authority
//!
//! Only the privileged process of an installed client writes the file
//! (root, or LocalSystem on Windows), and its writer decides, under the
//! folder's lock, whether a line is written: it reads the switch then,
//! writes the "on" line first and the "off" line last, and nothing after
//! "off" (hbb_common audit `FileDeliver`).
//!
//! - Windows: the service and the server process it starts, both
//!   LocalSystem. The service has no live copy of the settings, so its
//!   writer reads the switch from the config file.
//! - Linux and macOS: sessions are handled by the session host, which runs
//!   as the signed-in person. It forwards what it observed, whatever its own
//!   copy of the switch says, over an audit channel of the root service's
//!   own (`_service_audit`): frames of at most 64 KiB, one connection per
//!   session host, and only from the session host the service started
//!   (peer credentials at accept). The root service marks the records as
//!   observed by the session host, and when that connection closes it ends
//!   the sessions it took a start of from it.
//! - NeoDesk Headless: its server process runs as root and writes itself;
//!   its service reads the switch from the config file.
//! - A client that isn't installed writes nothing, also as root.

use hbb_common::{
    audit::{
        self, AccessChange, ApproveMode, AuditSetting, Context, DeviceEvent, Direction, Elevation,
        EndReason, Pipeline, Product, Record, Refusal, ServerSetting, Session, StateMode,
        TransferResult, VerificationMethod,
    },
    config::{self, keys, Config},
    log,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub use crate::hbbs_http::sync::{OPTION_AUDIT_FILE, OPTION_AUDIT_FILE_NAMES};

/// This process is the service (`--service`), not its server process.
static SERVICE_PROCESS: AtomicBool = AtomicBool::new(false);

/// The largest frame on the audit channel.
pub const MAX_AUDIT_FRAME: usize = 64 * 1024;

/// The switch as this process's copy of the settings has it.
pub fn enabled() -> bool {
    Config::get_option(OPTION_AUDIT_FILE) == "Y"
}

pub fn file_names() -> bool {
    Config::get_option(OPTION_AUDIT_FILE_NAMES) == "Y"
}

/// Whether this process's copy of the settings is never updated by the
/// process that changes them: the service on Windows and in NeoDesk
/// Headless, whose server process takes the changes (on Linux and macOS
/// desktops the session host syncs every change to the root service).
pub fn reads_settings_from_disk(windows: bool, headless: bool, service_process: bool) -> bool {
    service_process && (windows || headless)
}

/// The switch as the writer reads it under its lock: the live settings,
/// or the config file where this process's copy is stale.
fn switch_now() -> bool {
    if reads_settings_from_disk(cfg!(windows), crate::headless::ENABLED, SERVICE_PROCESS.load(Ordering::SeqCst)) {
        return Config::get_option_from_disk(OPTION_AUDIT_FILE) == "Y";
    }
    enabled()
}

/// Whether this process records anything now: the cheap check every hook
/// makes before it builds an event, clones a value or scans a file list.
/// A session host forwards whatever its copy of the switch says; a writer
/// looks at the switch; anything else records nothing.
#[inline]
pub fn recording() -> bool {
    match mode() {
        Mode::Forward => true,
        Mode::Write => switch_now(),
        Mode::Off => false,
    }
}

/// Where this process's events go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// This process writes the file.
    Write,
    /// This process hands its events to the root service.
    Forward,
    /// Nobody here can write the file.
    Off,
}

/// The mode of a process: `privileged` (root, LocalSystem), `installed`
/// (the client is installed, a service runs) on `os`. Only the privileged
/// process of an installed client writes; an uninstalled one writes
/// nothing, also as root or elevated.
pub fn mode_for(os: &str, privileged: bool, installed: bool) -> Mode {
    match (os, privileged, installed) {
        (_, _, false) => Mode::Off,
        (_, true, true) => Mode::Write,
        ("linux" | "macos", false, true) => Mode::Forward,
        _ => Mode::Off,
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        mode_for(
            std::env::consts::OS,
            crate::platform::is_root(),
            crate::platform::is_installed(),
        )
    })
}

/// Whether the settings watcher runs in this process: in the process that
/// holds the device's settings as they change. On Linux and macOS that is
/// the root service, which the session host keeps in sync; on Windows and
/// in NeoDesk Headless it is the server process.
pub fn watcher_here(os: &str, headless: bool, service_process: bool, privileged: bool) -> bool {
    if !privileged {
        return false;
    }
    match os {
        "linux" if headless => !service_process,
        "linux" | "macos" => service_process,
        "windows" => !service_process,
        _ => false,
    }
}

static PIPELINE: OnceLock<Option<Pipeline>> = OnceLock::new();

fn pipeline() -> Option<&'static Pipeline> {
    PIPELINE
        .get_or_init(|| match mode() {
            Mode::Write => Some(Pipeline::start(
                audit::FileDeliver::new(audit::FileSink::new(audit::file::dir()), context, switch_now),
                audit::pipeline::DEFAULT_CAPACITY,
            )),
            Mode::Forward => Some(Pipeline::start(Forward::default(), audit::pipeline::DEFAULT_CAPACITY)),
            Mode::Off => None,
        })
        .as_ref()
}

/// Records `event` when this process records anything. Never waits.
pub fn emit(event: DeviceEvent) {
    #[cfg(test)]
    TEST_EMITTED.with(|emitted| emitted.borrow_mut().push(event.clone()));
    if recording() {
        submit(event);
    }
}

#[cfg(test)]
thread_local! {
    static TEST_EMITTED: std::cell::RefCell<Vec<DeviceEvent>> = std::cell::RefCell::new(Vec::new());
}

/// The events this thread emitted since the last call, for tests.
#[cfg(test)]
pub fn take_test_emitted() -> Vec<DeviceEvent> {
    TEST_EMITTED.with(|emitted| std::mem::take(&mut *emitted.borrow_mut()))
}

fn submit(event: DeviceEvent) -> bool {
    pipeline().map_or(false, |p| p.submit(Record::now(event)))
}

/// Why the audit file is unavailable in this process, for the service to
/// report ("audit file unavailable: <reason>"); None while it is usable.
pub fn status() -> Option<String> {
    audit::file::status()
}

/// The envelope of every line, read when it is written.
pub fn context() -> Context {
    let os = match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    };
    Context {
        device_id: Config::get_id(),
        host_name: crate::common::whoami_hostname(),
        os: os.to_owned(),
        product: product(),
        version: crate::VERSION.to_owned(),
        rendezvous: Config::get_rendezvous_server(),
        relay: Config::get_option(keys::OPTION_RELAY_SERVER),
        api: crate::common::get_api_server(
            Config::get_option(keys::OPTION_API_SERVER),
            Config::get_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
        ),
        file_names: file_names(),
    }
}

/// Which app this is: Headless, the installed Companion (`companion=Y`),
/// another incoming-only build, or NeoDesk Desktop.
pub fn product() -> Product {
    product_of(
        crate::headless::ENABLED,
        config::is_permanent_incoming_only(),
        crate::onboard::is_installed_companion(),
    )
}

pub fn product_of(headless: bool, incoming_only: bool, companion: bool) -> Product {
    match (headless, incoming_only, companion) {
        (true, _, _) => Product::Headless,
        (false, _, true) => Product::Companion,
        (false, true, false) => Product::Support,
        (false, false, false) => Product::Desktop,
    }
}

/// Starts what this process does for the audit file. `service_process` is
/// the service (`--service`), not the server process. Call it before the
/// first event.
pub fn start(service_process: bool) {
    SERVICE_PROCESS.store(service_process, Ordering::SeqCst);
    let privileged = mode() == Mode::Write;
    if watcher_here(std::env::consts::OS, crate::headless::ENABLED, service_process, privileged) {
        watch_settings();
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if service_process && privileged && !crate::headless::ENABLED {
        serve_audit_channel();
    }
}

/// The service started: written by the service process.
pub fn service_started() {
    emit(DeviceEvent::ServiceStarted);
}

/// The service stops: written and waited for (up to two seconds), once.
pub fn service_stopped() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if recording() {
            submit(DeviceEvent::ServiceStopped);
            if let Some(p) = pipeline() {
                p.flush(Duration::from_secs(2));
            }
        }
    });
}

/// On Linux and macOS a service is stopped with SIGTERM, which ends the
/// process before any code of its own runs. This writes the stop first,
/// then ends the process as SIGTERM would. Headless ends by the signal
/// itself: its update check tells a stop from a service that ended on its own
/// by that (updater/headless/systemd.rs).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn stop_on_sigterm() {
    static TERM: AtomicBool = AtomicBool::new(false);
    extern "C" fn on_term(_: hbb_common::libc::c_int) {
        TERM.store(true, Ordering::SeqCst);
    }
    unsafe {
        hbb_common::libc::signal(
            hbb_common::libc::SIGTERM,
            on_term as extern "C" fn(hbb_common::libc::c_int) as hbb_common::libc::sighandler_t,
        );
    }
    std::thread::Builder::new()
        .name("device-audit-term".to_owned())
        .spawn(|| loop {
            if TERM.load(Ordering::SeqCst) {
                service_stopped();
                if crate::headless::ENABLED {
                    end_by_sigterm();
                }
                std::process::exit(0);
            }
            std::thread::sleep(Duration::from_millis(100));
        })
        .ok();
}

/// Ends the process by SIGTERM, whatever handles that signal so far. Returns
/// only for the first process of a container, which the signal can't end.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn end_by_sigterm() {
    unsafe {
        hbb_common::libc::signal(hbb_common::libc::SIGTERM, hbb_common::libc::SIG_DFL);
        hbb_common::libc::raise(hbb_common::libc::SIGTERM);
    }
}

/// The settings the watcher compares, as parsed values: servers as
/// written in lines, modes by name, the password only as a keyed digest
/// (HMAC-SHA256 with a random key kept in the audit folder, [`KEY_NAME`],
/// mode 0600): enough to tell a change, nothing to test a guess against
/// without that key. `key` names the key the digest was made with; with
/// another key the state is a new baseline, not a change.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde_derive::Serialize, serde_derive::Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub key: String,
    pub password: String,
    pub approve_mode: Option<ApproveMode>,
    pub verification_method: Option<VerificationMethod>,
    pub rendezvous: String,
    pub relay: String,
    pub api: String,
    pub audit_file_names: bool,
}

/// The watcher's last settings, in the audit folder.
const STATE_NAME: &str = "device-audit.state";
/// The key of the password digest, in the audit folder.
const KEY_NAME: &str = "device-audit.key";

/// A server setting as parsed: the host, or a marker for a value that
/// isn't one (the line then says changed, without values).
fn parsed_server(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    audit::endpoint(raw).unwrap_or_else(|| "(unparsed)".to_owned())
}

impl Settings {
    fn read(key: &[u8]) -> Self {
        let (storage, _) = Config::get_local_permanent_password_storage_and_salt();
        Self {
            key: key_id(key),
            password: if storage.is_empty() {
                String::new()
            } else {
                hex(&hmac_sha256(key, storage.as_bytes()))
            },
            approve_mode: ApproveMode::parse(&Config::get_option(keys::OPTION_APPROVE_MODE)),
            verification_method: VerificationMethod::parse(&Config::get_option(keys::OPTION_VERIFICATION_METHOD)),
            rendezvous: parsed_server(&Config::get_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)),
            relay: parsed_server(&Config::get_option(keys::OPTION_RELAY_SERVER)),
            api: parsed_server(&Config::get_option(keys::OPTION_API_SERVER)),
            audit_file_names: file_names(),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A name for a key: the first bytes of its SHA-256.
fn key_id(key: &[u8]) -> String {
    use hbb_common::sha2::{Digest, Sha256};
    hex(&Sha256::digest(key)[..8])
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use hbb_common::sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |b: u8| k.iter().map(|x| x ^ b).collect::<Vec<u8>>();
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize();
    outer.into()
}

/// What changed from `old` to `new`, as events. The audit file's own
/// switch is not among them: the writer orders that transition. A state
/// made with another key is a new baseline: nothing.
pub fn diff(old: &Settings, new: &Settings) -> Vec<DeviceEvent> {
    use hbb_common::audit::PasswordChange;
    if old.key != new.key {
        return Vec::new();
    }
    let mut out = Vec::new();
    match (old.password.is_empty(), new.password.is_empty()) {
        (true, false) => out.push(DeviceEvent::UnattendedChanged(AccessChange::Password(PasswordChange::Set))),
        (false, true) => out.push(DeviceEvent::UnattendedChanged(AccessChange::Password(PasswordChange::Removed))),
        (false, false) if old.password != new.password => {
            out.push(DeviceEvent::UnattendedChanged(AccessChange::Password(PasswordChange::Changed)))
        }
        _ => {}
    }
    if old.approve_mode != new.approve_mode {
        out.push(DeviceEvent::UnattendedChanged(AccessChange::ApproveMode {
            old: old.approve_mode,
            new: new.approve_mode,
        }));
    }
    if old.verification_method != new.verification_method {
        out.push(DeviceEvent::UnattendedChanged(AccessChange::VerificationMethod {
            old: old.verification_method,
            new: new.verification_method,
        }));
    }
    for (setting, o, n) in [
        (ServerSetting::RendezvousServer, &old.rendezvous, &new.rendezvous),
        (ServerSetting::RelayServer, &old.relay, &new.relay),
        (ServerSetting::ApiServer, &old.api, &new.api),
    ] {
        if o != n {
            out.push(DeviceEvent::ServerChanged {
                setting,
                old: o.clone(),
                new: n.clone(),
            });
        }
    }
    if old.audit_file_names != new.audit_file_names {
        out.push(DeviceEvent::AuditChanged {
            setting: AuditSetting::AuditFileNames,
            on: new.audit_file_names,
        });
    }
    out
}

/// What the watcher does on one look at the switch: whether it nudges the
/// writer (on its first look and at every change of the switch, so the
/// writer can write the transition), and whether it compares the
/// settings with the folder's state (`Some(true)`), takes them as the new
/// baseline (`Some(false)`, right after switching on: changes made while
/// off are not written), or leaves the state alone (`None`, while off).
pub fn watch_step(last_on: Option<bool>, on: bool) -> (bool, Option<bool>) {
    let nudge = last_on != Some(on);
    let compare = match (last_on, on) {
        (_, false) => None,
        (Some(false), true) => Some(false),
        (_, true) => Some(true),
    };
    (nudge, compare)
}

/// The key of the password digest: made once, in the folder, 0600.
fn digest_key(folder: &audit::Folder) -> Option<Vec<u8>> {
    if let Ok(Some(k)) = folder.read_state(KEY_NAME) {
        if k.len() == 32 {
            return Some(k);
        }
    }
    let k: Vec<u8> = (0..32).map(|_| hbb_common::rand::random::<u8>()).collect();
    folder.write_state_mode(KEY_NAME, &k, StateMode::Private).ok()?;
    Some(k)
}

/// Watches the switch and, while it is on, the device's settings, in this
/// process (see [`watcher_here`]). Started once.
fn watch_settings() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::Builder::new()
            .name("device-audit-settings".to_owned())
            .spawn(|| {
                let mut last_on: Option<bool> = None;
                loop {
                    let on = enabled();
                    let (nudge, compare) = watch_step(last_on, on);
                    if nudge {
                        submit(DeviceEvent::AuditChanged {
                            setting: AuditSetting::AuditFile,
                            on,
                        });
                    }
                    // When the folder can't be had, the same step comes
                    // again next time
                    if compare.map_or(true, compare_settings) {
                        last_on = Some(on);
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
            })
            .map_err(|err| log::error!("device audit: no settings watcher: {err}"))
            .ok();
    });
}

/// Compares the settings with the folder's state and writes what changed
/// (`diff_it`), or takes them as the baseline. Runs only while the file is
/// on, in the privileged writer's process, so it opens (or makes) the
/// folder itself under the same rules as the writer: the baseline is the
/// settings at the moment the switch was seen on. False when the folder
/// can't be had.
fn compare_settings(diff_it: bool) -> bool {
    let Ok(folder) = audit::Folder::open_or_create(&audit::file::dir()) else {
        return false;
    };
    let Some(key) = digest_key(&folder) else {
        return false;
    };
    let now = Settings::read(&key);
    let old: Option<Settings> = folder
        .read_state(STATE_NAME)
        .ok()
        .flatten()
        .and_then(|b| hbb_common::serde_json::from_slice(&b).ok());
    match old {
        Some(old) if diff_it && old != now => {
            for e in diff(&old, &now) {
                submit(e);
            }
        }
        Some(old) if old == now => return true,
        _ => {}
    }
    if let Ok(text) = hbb_common::serde_json::to_vec(&now) {
        let _ = folder.write_state(STATE_NAME, &text);
    }
    true
}

/// Hands records to the root service over the audit channel (Linux and
/// macOS, the session host). One connection, held while the session host
/// runs: the root service ends this host's sessions when it closes.
#[derive(Default)]
struct Forward {
    runtime: Option<hbb_common::tokio::runtime::Runtime>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    conn: Option<crate::ipc::ConnectionTmpl<parity_tokio_ipc::ConnectionClient>>,
}

impl audit::Deliver for Forward {
    fn deliver(&mut self, records: &[Record]) -> std::io::Result<audit::Delivered> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            if self.runtime.is_none() {
                self.runtime = hbb_common::tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok();
            }
            let Some(rt) = &self.runtime else {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "no runtime"));
            };
            let conn = &mut self.conn;
            rt.block_on(async {
                if conn.is_none() {
                    let c = crate::ipc::connect_audit(1000)
                        .await
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotConnected, e.to_string()))?;
                    *conn = Some(c);
                }
                let c = conn.as_mut().unwrap();
                let mut delivered = 0;
                for r in records {
                    let sent = c.send(&crate::ipc::Data::DeviceAudit(Box::new(r.clone()))).await.is_ok();
                    let answer = if sent { c.next_timeout(3000).await } else { Ok(None) };
                    match answer {
                        Ok(Some(crate::ipc::Data::DeviceAuditTaken(_))) => delivered += 1,
                        _ => {
                            // The connection is gone: the next batch opens a
                            // new one (the root service ended this host's
                            // sessions with the old one)
                            *conn = None;
                            break;
                        }
                    }
                }
                Ok(audit::Delivered::all(delivered))
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (records, &self.runtime);
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no root service"))
        }
    }
}

/// Whether the root service takes a forwarded record: only what happens
/// in a session (never a change of settings or of the switch, never the
/// service's own events).
pub fn may_take(record: &Record) -> bool {
    record.event.may_be_forwarded()
}

/// Sessions the root service took a start of over one connection of a
/// session host, ended by the service when that connection closes.
#[derive(Default)]
pub struct HostSessions {
    open: HashMap<String, (Instant, Session)>,
}

/// Sessions ended by the root service when their host's connection closed:
/// a late end of one of them writes nothing.
#[derive(Default)]
pub struct EndedByService {
    ids: HashSet<String>,
    order: std::collections::VecDeque<String>,
}

/// More open or ended sessions than this are not followed.
const MAX_FOLLOWED: usize = 1000;

impl EndedByService {
    fn insert(&mut self, id: String) {
        if self.ids.insert(id.clone()) {
            self.order.push_back(id);
            if self.order.len() > MAX_FOLLOWED {
                if let Some(old) = self.order.pop_front() {
                    self.ids.remove(&old);
                }
            }
        }
    }

    /// Whether `event` is the late end of a session the service ended.
    pub fn is_late_end(&self, event: &DeviceEvent) -> bool {
        matches!(event, DeviceEvent::SessionEnded { session, .. } if self.ids.contains(&session.id))
    }
}

impl HostSessions {
    /// Notes a record the writer took (`accepted`) from this connection.
    pub fn note(&mut self, event: &DeviceEvent, accepted: bool, now: Instant) {
        match event {
            DeviceEvent::SessionStarted(start) if accepted && self.open.len() < MAX_FOLLOWED => {
                self.open.insert(start.session.id.clone(), (now, start.session.clone()));
            }
            DeviceEvent::SessionEnded { session, .. } => {
                self.open.remove(&session.id);
            }
            _ => {}
        }
    }

    /// The connection closed: the ends of its open sessions, with the
    /// service's own clock, once; noted as ended by the service.
    pub fn close(&mut self, ended: &mut EndedByService, now: Instant) -> Vec<DeviceEvent> {
        self.open
            .drain()
            .map(|(id, (since, session))| {
                ended.insert(id);
                DeviceEvent::SessionEnded {
                    session,
                    duration_s: now.saturating_duration_since(since).as_secs(),
                    reason: EndReason::SessionHostStopped,
                    connections: None,
                }
            })
            .collect()
    }
}

/// The root service's audit channel: accepts the session host it started,
/// one connection per process, frames of at most [`MAX_AUDIT_FRAME`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn serve_audit_channel() {
    std::thread::Builder::new()
        .name("device-audit-channel".to_owned())
        .spawn(|| {
            let rt = match hbb_common::tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(err) => {
                    log::error!("device audit: no runtime for the audit channel: {err}");
                    return;
                }
            };
            rt.block_on(async {
                use std::sync::{Arc, Mutex};
                let mut incoming = match crate::ipc::new_listener(config::SERVICE_AUDIT_POSTFIX).await {
                    Ok(i) => i,
                    Err(err) => {
                        log::error!("device audit: no audit channel: {err}");
                        return;
                    }
                };
                let hosts: Arc<Mutex<HashSet<u32>>> = Default::default();
                let ended: Arc<Mutex<EndedByService>> = Default::default();
                while let Some(stream) = incoming.next().await {
                    let Ok(stream) = stream else { continue };
                    let mut stream = crate::ipc::Connection::new(stream);
                    let Some(pid) = crate::ipc::audit_channel_peer(&stream) else {
                        log::warn!("device audit: refused a connection to the audit channel");
                        continue;
                    };
                    if !hosts.lock().unwrap().insert(pid) {
                        log::warn!("device audit: process {pid} already has an audit connection");
                        continue;
                    }
                    stream.limit_frames(MAX_AUDIT_FRAME);
                    let (hosts, ended) = (hosts.clone(), ended.clone());
                    hbb_common::tokio::spawn(async move {
                        let mut sessions = HostSessions::default();
                        while let Ok(Some(crate::ipc::Data::DeviceAudit(record))) = stream.next().await {
                            let mut record = *record;
                            let taken = may_take(&record)
                                && !ended.lock().unwrap().is_late_end(&record.event)
                                && {
                                    record.forwarded = true;
                                    pipeline().map_or(false, |p| p.submit(record.clone()))
                                };
                            sessions.note(&record.event, taken, Instant::now());
                            if stream.send(&crate::ipc::Data::DeviceAuditTaken(taken)).await.is_err() {
                                break;
                            }
                        }
                        for e in sessions.close(&mut ended.lock().unwrap(), Instant::now()) {
                            submit(e);
                        }
                        hosts.lock().unwrap().remove(&pid);
                    });
                }
            });
        })
        .map_err(|err| log::error!("device audit: no audit channel thread: {err}"))
        .ok();
}

/// File transfer jobs of one connection, written when this side's job
/// ends, from what this side read or wrote. Keyed per direction, so a
/// message about one direction can't touch the other.
#[derive(Default)]
pub struct Transfers {
    jobs: HashMap<(bool, i32), Job>,
}

struct Job {
    path: String,
    files: Vec<(String, i64)>,
    bytes: u64,
    moved: std::collections::BTreeSet<i32>,
}

/// A job that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub direction: Direction,
    pub result: TransferResult,
    pub count: u64,
    pub bytes: u64,
    pub path: String,
    pub largest: String,
}

/// More open jobs than this per connection are not followed.
const MAX_JOBS: usize = 256;

fn key(direction: Direction, id: i32) -> (bool, i32) {
    (direction == Direction::Upload, id)
}

impl Transfers {
    /// A job of this side begins: its folder or file and its files with
    /// their sizes. Cut to the line's limits here.
    pub fn begin(&mut self, direction: Direction, id: i32, path: &str, files: Vec<(String, i64)>) {
        if self.jobs.len() >= MAX_JOBS {
            return;
        }
        let files = files
            .into_iter()
            .take(10_000)
            .map(|(n, s)| (audit::clip(&n, audit::MAX_VALUE).to_owned(), s))
            .collect();
        self.jobs.insert(
            key(direction, id),
            Job {
                path: audit::clip(path, audit::MAX_VALUE).to_owned(),
                files,
                bytes: 0,
                moved: Default::default(),
            },
        );
    }

    /// Bytes of a file this side read went out (the connection manager's
    /// reads on Windows). A file number outside the job is not counted.
    pub fn moved(&mut self, direction: Direction, id: i32, file_num: i32, bytes: usize) {
        if let Some(job) = self.jobs.get_mut(&key(direction, id)) {
            if file_num >= 0 && (file_num as usize) < job.files.len() {
                job.bytes = job.bytes.saturating_add(bytes as u64);
                job.moved.insert(file_num);
            }
        }
    }

    /// This side's job ended. `files` and `bytes` are this side's own count
    /// when it has one; otherwise what was counted here. None for a job
    /// never begun.
    pub fn end(
        &mut self,
        direction: Direction,
        id: i32,
        result: TransferResult,
        files: Option<u64>,
        bytes: Option<u64>,
    ) -> Option<Ended> {
        let job = self.jobs.remove(&key(direction, id))?;
        let largest = job
            .files
            .iter()
            .max_by_key(|(_, size)| *size)
            .map(|(name, _)| name.clone())
            .unwrap_or_default();
        let count = files.unwrap_or(job.moved.len() as u64).min(job.files.len() as u64);
        Some(Ended {
            direction,
            result,
            count,
            bytes: bytes.unwrap_or(job.bytes),
            path: job.path,
            largest,
        })
    }

    /// The connection closed: every job still running failed.
    pub fn end_all(&mut self) -> Vec<Ended> {
        let keys: Vec<(bool, i32)> = self.jobs.keys().copied().collect();
        keys.into_iter()
            .filter_map(|(upload, id)| {
                let d = if upload { Direction::Upload } else { Direction::Download };
                self.end(d, id, TransferResult::Failed, None, None)
            })
            .collect()
    }
}

/// The result of a write job as the connection manager reports it.
pub fn write_result(code: u8) -> TransferResult {
    match code {
        0 => TransferResult::Done,
        2 => TransferResult::Cancelled,
        _ => TransferResult::Failed,
    }
}

/// The refusal a login error the device sends tells, or None for what
/// only asks the caller for more (a password, the second factor, to wait
/// for a click).
pub fn refusal_of(message: &str) -> Option<Refusal> {
    use crate::client::{
        LOGIN_MSG_2FA_WRONG, LOGIN_MSG_NO_PASSWORD_ACCESS, LOGIN_MSG_OFFLINE,
        LOGIN_MSG_PASSWORD_EMPTY, LOGIN_MSG_PASSWORD_WRONG, REQUIRE_2FA,
    };
    let r = match message {
        REQUIRE_2FA | LOGIN_MSG_NO_PASSWORD_ACCESS | LOGIN_MSG_PASSWORD_EMPTY => return None,
        LOGIN_MSG_PASSWORD_WRONG => Refusal::WrongPassword,
        LOGIN_MSG_2FA_WRONG => Refusal::SecondFactorFailed,
        LOGIN_MSG_OFFLINE => Refusal::WrongId,
        "Your ip is blocked by the peer" => Refusal::IpNotAllowed,
        "Your ID is blocked by the peer" => Refusal::IdNotAllowed,
        "Please try 1 minute later" => Refusal::TooManyTries,
        "Connection not allowed" => Refusal::BlockedByPolicy,
        crate::onboard::POLICY_PASSWORD_REFUSED => Refusal::BlockedByPolicy,
        "No permission of file transfer"
        | "No permission of viewing camera"
        | "No permission of terminal"
        | "No permission of IP tunneling"
        | "Supported only in the installed version." => Refusal::FeatureDisabled,
        "Someone turns on privacy mode, exit" => Refusal::PrivacyMode,
        "The main window is not open" => Refusal::WindowNotOpen,
        m if m.starts_with("Too many wrong attempts") => Refusal::TooManyTries,
        _ => Refusal::Other,
    };
    Some(r)
}

/// Why a connection that never got in ended, by the reason the connection
/// closed with: the person said no, nobody answered, the caller left.
pub fn refusal_at_close(reason: &str) -> Refusal {
    match reason {
        "connection manager" | "connection manager window closed" => Refusal::UserDenied,
        "Timeout" => Refusal::Timeout,
        "Peer close" | "Reset by the peer" | "End" => Refusal::PeerLeft,
        "stop service" => Refusal::BlockedByPolicy,
        _ => Refusal::Other,
    }
}

/// Why a session ended, by the reason the connection closed with.
pub fn end_reason_of(reason: &str) -> EndReason {
    match reason {
        "Peer close" | "Reset by the peer" | "End" => EndReason::PeerLeft,
        "connection manager" | "connection manager window closed" => EndReason::LocalUser,
        "web console" => EndReason::ServerDisconnect,
        "Timeout" => EndReason::Timeout,
        "auto disconnect" => EndReason::Idle,
        "recording stopped" | "Session scope violation" | "unattended access off"
        | "the permanent password changed" => EndReason::Policy,
        "stop service" => EndReason::ServiceStopped,
        "switch sides" => EndReason::SwitchSides,
        _ => EndReason::Error,
    }
}

/// What came of an elevation request, by the answer the device sends.
pub fn elevation_of(answer: &str) -> Elevation {
    match answer {
        "" => Elevation::Started,
        "No need to elevate" => Elevation::NotNeeded,
        "No permission" => Elevation::NoPermission,
        _ => Elevation::Failed,
    }
}

#[cfg(test)]
mod tests;
