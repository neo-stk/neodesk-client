//! Work for the device's root service, asked for by that service itself
//! (docs/root-channel.md).
//!
//! On a Mac the process that sends the heartbeat runs as the signed-in
//! person, who may be no administrator. So it never carries work for root.
//! The background service asks the server on its own:
//!
//! - which server, comes from the install-time file, which only root can
//!   write (platform/macos/managed_file.rs), never from the settings the
//!   person's process hands over;
//! - each request makes a response key of its own. The answer opens with
//!   that key alone and carries the signature of the server's key, so it is
//!   the paired server's, for this device, and made after the question;
//! - it signs with a key of its own ([`ServiceKey`]), which only root can read.
//!   The person's app has the device's key, so somebody has to approve the
//!   service's key on the server before it gives work for it;
//! - the answer names the device's id and that key once more, and a task runs
//!   once: the service keeps its own ledger (fleet/mod.rs).
//!
//! It works for the server the device is with now, by the server's key as
//! everywhere (kx_minimum.rs): it reads the file again before every request
//! and before it runs what came back. When that names another server, or
//! none, the service ends and launchd starts it anew. It then waits for a
//! file that names one; what belonged to a former server is forgotten once
//! another one is named ([`settle_server`]).
//!
//! The person's process only learns that there is work and tells the service
//! to ask now ([`ask_now`]). That message carries nothing, so the worst it
//! can do is make the service ask early, at most every [`GAP`].

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use hbb_common::{
    base64::{
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
        Engine as _,
    },
    bail,
    config::{keys, Config, LocalConfig},
    log,
    sodiumoxide::{
        crypto::{box_, sign},
        randombytes::randombytes,
    },
    tokio, ResultType,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    hbbs_http::result_pace::{Outcome, Pace},
    ipc::{self, Data},
    onboard::install_file::InstallFile,
    response::wire,
    telemetry::{self, SealedAnswer, ROOT_CHANNEL},
    telemetry_hybrid::{self, Call},
};

/// The capability of a device whose root service takes its work itself.
pub const CAPABILITY: &str = "root_channel_v1";
/// The capability of a device whose root service takes the resource lists
/// (fleet.resources). Listed while its key waits for approval too, so the
/// server keeps the list for it instead of sending it to the app.
pub const RESOURCES_CAPABILITY: &str = "root_resources_v1";
/// The field of the app's sealed answer that says the service has work.
pub const CHECK_FIELD: &str = "root_check";

/// A server from before the channel answers a request of it in clear.
const NO_CHANNEL: &str = "the server gave no sealed answer: it may be older than this app";
/// Nobody has approved the service's key on the server yet.
const KEY_WAITS: &str = "this service's key waits for approval on the server";
/// Somebody refused the key there, or took the approval back.
const KEY_REFUSED: &str = "the server doesn't take this service's key";

/// How often the service asks without being told to.
const POLL: Duration = Duration::from_secs(300);
/// The time between two requests at least.
const GAP: Duration = Duration::from_secs(5);
/// How often it asks while it isolates the computer: the end of the
/// isolation must not wait for the person's app.
const POLL_ISOLATED: Duration = Duration::from_secs(60);
/// Before the next request after one that failed.
const RETRY: Duration = Duration::from_secs(60);
/// The service no longer counts as working when it couldn't fetch work for
/// this long that the app says waits.
const UNFETCHED_FOR: Duration = Duration::from_secs(900);
const TIMEOUT: Duration = Duration::from_secs(20);
/// The local option with the key of the server the service last worked for.
const SERVER_OPTION: &str = "nd-root-server";
/// The local option with the key of the server that has answered the channel.
const ANSWERED_OPTION: &str = "nd-root-answered";
/// The local option with the key of the server that showed a key of format 2,
/// and when (neodesk::had_signed_key).
const HYBRID_OPTION: &str = "nd-root-hybrid";
/// What the device's key signs, so a request for approval of the service's
/// key comes from the computer the server knows.
const PROOF_LABEL: &str = "neodesk root service key";
/// How often the Wazuh agent's report goes along.
const INVENTORY: Duration = Duration::from_secs(3600);
/// How long the app keeps what the service said about itself.
const STATUS_FOR: Duration = Duration::from_secs(30);
/// And how long when the service doesn't answer, as while it restarts.
const STATUS_WITHOUT_SERVICE: Duration = Duration::from_secs(120);

/// What the service tells the app about itself. It decides what the app
/// lists for the server, and nothing the service does.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub ready: bool,
    pub capabilities: Vec<String>,
    /// The note of the isolation in force (response/mod.rs), else empty
    #[serde(default)]
    pub note: String,
    /// The service sees an install-time file that names a server (approved or
    /// not). From then the server hands the lock and isolation to the channel,
    /// so the person's own process drops its own lock and does not offer a
    /// dead button (response/mod.rs).
    #[serde(default)]
    pub names_server: bool,
}

lazy_static::lazy_static! {
    static ref ASK: tokio::sync::Notify = tokio::sync::Notify::new();
    /// In the service: whether it gets its work from the server.
    static ref CONTACT: Mutex<Contact> = Mutex::new(Contact { known: false, unfetched: None });
    /// In the app: what the service said about itself.
    static ref HEARD: Mutex<Heard> = Mutex::new(Heard { tried: None, status: None });
}

/// Whether the service gets its work from the server. A restart or a network
/// that is down change nothing: the server would hand the work to the app
/// then, which has to refuse it.
struct Contact {
    /// The server has given work over the channel, now or before a restart
    known: bool,
    /// Since when work waits that the service has not fetched
    unfetched: Option<Instant>,
}

impl Contact {
    fn ready(&self, now: Instant) -> bool {
        self.known
            && self
                .unfetched
                .map_or(true, |since| now.duration_since(since) < UNFETCHED_FOR)
    }

    /// The app, which reaches the server, says that work waits.
    fn work_waits(&mut self, now: Instant) {
        self.unfetched.get_or_insert(now);
    }

    fn answered(&mut self) {
        *self = Self { known: true, unfetched: None };
    }

    /// Only the server's own word ends the channel at once. An answer in
    /// clear can come from anyone on the way.
    fn failed(&mut self, err: &str) {
        if matches!(err, KEY_WAITS | KEY_REFUSED) {
            self.known = false;
        }
    }
}

/// What the app heard from the service, and when it last asked it.
struct Heard {
    tried: Option<Instant>,
    status: Option<(Instant, Status)>,
}

impl Heard {
    fn hear(&mut self, status: Option<Status>, now: Instant) {
        self.tried = Some(now);
        if let Some(status) = status {
            self.status = Some((now, status));
        } else if self
            .status
            .as_ref()
            .map_or(false, |(at, _)| now.duration_since(*at) >= STATUS_WITHOUT_SERVICE)
        {
            self.status = None;
        }
    }
}

/// Whether this system's service takes work over the channel.
const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// Whether the root channel runs in this build. It serves a managed Desktop,
/// whose person process can't hold the service key, and the Mac. NeoDesk
/// Headless runs as root and keeps its own server from its install-time file
/// over the regular response path, so the channel leaves it alone: it never
/// pairs a Headless file (Paired::from_file wants a `product=desktop` marker),
/// and left running its wait_for_server/forget would drop that server and the
/// isolation in force.
fn runs_here() -> bool {
    runs_for(SUPPORTED, crate::headless::ENABLED)
}

fn runs_for(supported: bool, headless: bool) -> bool {
    supported && !headless
}

/// The server the service works for.
#[derive(Clone, Debug, PartialEq)]
struct Paired {
    api: String,
    /// The server's signing key, as text and as key
    key_text: String,
    key: sign::PublicKey,
}

impl Paired {
    fn from_file(file: &InstallFile) -> Option<Self> {
        let key_text = file.key.trim().to_owned();
        let key = STANDARD
            .decode(&key_text)
            .ok()
            .and_then(|bytes| sign::PublicKey::from_slice(&bytes))?;
        // Whose file this is: the Mac marks a managed install `companion=Y`,
        // Linux Desktop `product=desktop` (install_file.rs), so the service
        // never takes one NeoDesk Headless left behind.
        #[cfg(target_os = "linux")]
        let managed = file.is_desktop();
        #[cfg(not(target_os = "linux"))]
        let managed = file.companion;
        if !managed {
            return None;
        }
        Some(Self { api: plain_api(&file.api_or_default())?, key_text, key })
    }
}

/// An API address the way the requests use it, None for one that reads as
/// another one (server_rights.rs).
pub fn plain_api(address: &str) -> Option<String> {
    let url = crate::server_rights::real_host(address.trim())?;
    let plain = matches!(url.scheme(), "https" | "http") && url.query().is_none() && url.fragment().is_none();
    plain.then(|| url.as_str().trim_end_matches('/').to_owned())
}

/// The server in the install-time file as it is now, None when there is no
/// file that counts.
fn paired_now() -> Option<Paired> {
    #[cfg(target_os = "macos")]
    let text = crate::platform::macos::companion_install_file_text();
    #[cfg(target_os = "linux")]
    let text = managed_install_file_text();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let text: Option<String> = None;
    Paired::from_file(&InstallFile::parse(&text?))
}

/// On Linux the install-time file is /etc/neodesk/neodesk-install.txt, which
/// Desktop and Headless share; it counts only while root alone can change it
/// and its folders (platform/macos/managed_file.rs, shared with the Mac).
#[cfg(target_os = "linux")]
fn managed_install_file_text() -> Option<String> {
    let path = crate::headless::install_file_path();
    match crate::platform::managed_file::read(&path) {
        Ok(text) => {
            *LINUX_FILE_SAID.lock().unwrap() = String::new();
            text
        }
        Err(why) => {
            // paired_now() runs on every question of the app and every look
            // for a server, so the same reason is logged only once.
            let mut said = LINUX_FILE_SAID.lock().unwrap();
            if *said != why {
                log::warn!("root channel: {} does not count: {why}", path.display());
                *said = why;
            }
            None
        }
    }
}

#[cfg(target_os = "linux")]
lazy_static::lazy_static! {
    static ref LINUX_FILE_SAID: Mutex<String> = Mutex::new(String::new());
}

/// Why the service may no longer work for `paired`: the file names another
/// server by now (`file`), or the app's settings do (`key`, `api`), as
/// those of a build with a server compiled in, which win over the file.
fn left(paired: &Paired, file: Option<&Paired>, key: &str, api: &str) -> Option<&'static str> {
    if file != Some(paired) {
        return Some("the install-time file names it no more");
    }
    if key.trim() != paired.key_text || plain_api(api).as_ref() != Some(&paired.api) {
        return Some("the app is with another server");
    }
    None
}

fn left_now(paired: &Paired) -> Option<&'static str> {
    let api = crate::common::get_api_server(
        Config::get_option(keys::OPTION_API_SERVER),
        Config::get_option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
    );
    left(paired, paired_now().as_ref(), &Config::get_option(keys::OPTION_KEY), &api)
}

/// The server that manages this Mac, with the key and the address from root's
/// file, while the app is with it too (signed_out.rs).
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub struct ManagingServer {
    pub api: String,
    pub key: sign::PublicKey,
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub fn managing_server() -> Option<ManagingServer> {
    let paired = paired_now()?;
    left_now(&paired).is_none().then(|| ManagingServer { api: paired.api, key: paired.key })
}

/// The file with the service's own signing key: in the app's folder on a Mac,
/// beside the install-time file on Linux (/etc/neodesk/service-key), root's
/// alone in both.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn service_key_path() -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    return crate::platform::macos::service_key_path();
    #[cfg(target_os = "linux")]
    return std::path::PathBuf::from("/etc/neodesk/service-key");
}

/// Whether that key is root's alone to read, as a secret must be.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn service_key_is_private(path: &std::path::Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::platform::macos::is_private_to_root(path)
    }
    #[cfg(target_os = "linux")]
    {
        crate::platform::managed_file::is_private_to_root(path)
    }
}

/// The fingerprint of the service's key as it is now, in the console's form:
/// the first eight bytes of the Ed25519 public key in upper-case hex groups
/// (the server's `keyFingerprint`). None when the service has not made a key
/// yet. Reads only; it never makes a key, which is the service's to do.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn service_key_fingerprint_now() -> Option<String> {
    let path = service_key_path();
    if !service_key_is_private(&path) {
        return None;
    }
    let public = std::fs::read(&path)
        .ok()
        .and_then(|text| STANDARD.decode(text.trim_ascii()).ok())
        .and_then(|bytes| sign::SecretKey::from_slice(&bytes))
        .map(|secret| secret.public_key())?;
    let shown: Vec<String> = public.0.iter().take(8).map(|b| format!("{b:02X}")).collect();
    Some(shown.join(":"))
}

/// Waits a short while for the running service to make the key, then returns
/// its fingerprint; None if it does not appear. Only for a fresh managed
/// `--join`, where no former server's key is on disk to be mistaken for the
/// new one (a join that changes the server points to `--service-key` instead).
#[cfg(target_os = "linux")]
pub fn service_key_fingerprint_soon() -> Option<String> {
    // The running service makes the key soon after it takes on the server, so
    // give it up to about half a minute, checked often so the line comes as
    // soon as the key does.
    for _ in 0..60 {
        if let Some(fp) = service_key_fingerprint_now() {
            return Some(fp);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    None
}

/// The service's signature of `text`, for a process that runs as root. None
/// without a key: this one makes none, which is the service's to do. Only the
/// Mac's signed-out shell signs this way; Linux reaches it from nowhere.
#[cfg(target_os = "macos")]
pub fn service_signature(text: &[u8]) -> Option<String> {
    let path = service_key_path();
    let kept = service_key_is_private(&path).then(|| std::fs::read(&path).ok())??;
    let secret = sign::SecretKey::from_slice(&STANDARD.decode(kept.trim_ascii()).ok()?)?;
    Some(STANDARD.encode(sign::sign_detached(text, &secret).as_ref()))
}

/// Before the service works for the server with `key`: what it kept of a
/// former one goes. A new address of the same server changes nothing, and a
/// file that is missing for a while neither. Which tasks ran stays known for
/// each server (fleet/mod.rs), or they would run twice after a way back. Fails
/// while the former server's key can't be deleted: this one must not see it.
fn settle_server(key: &str) -> std::io::Result<()> {
    let before = LocalConfig::get_option(SERVER_OPTION);
    if before == key {
        return Ok(());
    }
    if !before.is_empty() {
        log::info!("root channel: this computer is no longer with the server it was with");
        // An administrator moved it: its isolation ends, and its revisions
        // say nothing about the new server's
        crate::response::forget_former_server();
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    match std::fs::remove_file(service_key_path()) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    LocalConfig::set_option(ANSWERED_OPTION.to_owned(), String::new());
    LocalConfig::set_option(SERVER_OPTION.to_owned(), key.to_owned());
    Ok(())
}

/// Adds results to those that wait for the server, each once: a command the
/// server sends again while its result is on the way gets the same one.
fn keep(waiting: &mut Vec<Value>, more: Vec<Value>) {
    for result in more {
        if !waiting
            .iter()
            .any(|known| known["id"] == result["id"] && known["status"] == result["status"])
        {
            waiting.push(result);
        }
    }
}

/// Whether the person's app is gone from /Applications, for the server: the
/// app can't say so itself any more.
#[derive(Default)]
struct AppWatch {
    gone_since: Option<Instant>,
    missing: Option<bool>,
    /// What the server has taken
    told: Option<bool>,
}

impl AppWatch {
    /// `there`: None when that can't be said now, as while an update runs. An
    /// app somebody replaces in Finder is gone for a moment too.
    fn look(&mut self, there: Option<bool>, now: Instant) {
        match there {
            Some(true) => (self.gone_since, self.missing) = (None, Some(false)),
            Some(false) => {
                let since = *self.gone_since.get_or_insert(now);
                if now.duration_since(since) >= GONE_FOR {
                    self.missing = Some(true);
                }
            }
            None => self.gone_since = None,
        }
    }

    fn is_news(&self) -> bool {
        self.missing.is_some() && self.missing != self.told
    }
}

fn app_is_there() -> Option<bool> {
    #[cfg(target_os = "macos")]
    return crate::platform::macos::app_is_there();
    #[cfg(not(target_os = "macos"))]
    None
}

/// How often the service looks for a session that isn't at the screen: that
/// asks other programs.
const LOOK_ELSEWHERE: Duration = Duration::from_secs(10);

/// Whether anybody has a session at this Mac, for the server: it offers the
/// files of a signed-out Mac by it. The Mac looks again itself before it opens
/// them (signed_out.rs).
#[derive(Default)]
struct SignInWatch {
    signed_in: Option<bool>,
    looked_elsewhere: Option<Instant>,
    /// What the server has taken
    told: Option<bool>,
}

impl SignInWatch {
    /// `at_screen`: None on a system that doesn't say.
    fn look(&mut self, at_screen: Option<bool>, elsewhere: impl FnOnce() -> bool, now: Instant) {
        match at_screen {
            None => {}
            Some(true) => (self.signed_in, self.looked_elsewhere) = (Some(true), None),
            Some(false) => {
                if self.looked_elsewhere.map_or(true, |at| now.duration_since(at) >= LOOK_ELSEWHERE) {
                    (self.signed_in, self.looked_elsewhere) = (Some(elsewhere()), Some(now));
                }
            }
        }
    }

    fn is_news(&self) -> bool {
        self.signed_in.is_some() && self.signed_in != self.told
    }
}

fn somebody_at_screen() -> Option<bool> {
    #[cfg(target_os = "macos")]
    return Some(crate::platform::macos::somebody_is_signed_in());
    #[cfg(not(target_os = "macos"))]
    None
}

fn anybody_has_a_session() -> bool {
    #[cfg(target_os = "macos")]
    return crate::platform::macos::anybody_has_a_session();
    #[cfg(not(target_os = "macos"))]
    true
}

/// The service's own signing key. The device's key is in the app's memory
/// too, which belongs to the person.
struct ServiceKey {
    public: sign::PublicKey,
    secret: sign::SecretKey,
}

impl ServiceKey {
    /// The key in the file at `path`, or a new one. A file that isn't
    /// `trusted`, which means root's alone, or is broken makes way for a new
    /// key, which has to be approved again. One that can't be read for now
    /// doesn't: that is an error.
    fn load(path: &std::path::Path, trusted: impl Fn(&std::path::Path) -> bool) -> ResultType<Self> {
        let kept = match std::fs::read(path) {
            Ok(text) if trusted(path) => Some(text),
            Ok(_) => None,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => bail!("its key can't be read: {err}"),
        };
        let kept = kept
            .and_then(|text| STANDARD.decode(text.trim_ascii()).ok())
            .and_then(|bytes| sign::SecretKey::from_slice(&bytes));
        if let Some(secret) = kept {
            return Ok(Self { public: secret.public_key(), secret });
        }
        let (public, secret) = sign::gen_keypair();
        crate::response::write_private(path, STANDARD.encode(&secret.0).as_bytes())?;
        Ok(Self { public, secret })
    }

    fn text(&self) -> String {
        STANDARD.encode(self.public.0)
    }
}

/// The device's word that `service_key` is this computer's, for the server
/// with the signing key `server_key`.
fn proof(device_id: &str, service_key: &str, server_key: &str, device: &sign::SecretKey) -> String {
    let message = format!("{PROOF_LABEL}|{device_id}|{service_key}|{server_key}");
    STANDARD.encode(sign::sign_detached(message.as_bytes(), device).as_ref())
}

/// What helps to recognise the computer when its key is approved.
fn computer() -> Value {
    #[cfg(target_os = "macos")]
    let (model, serial, system) = crate::platform::macos::model_serial_system();
    #[cfg(not(target_os = "macos"))]
    let (model, serial, system) = (String::new(), String::new(), String::new());
    json!({"name": crate::common::hostname(), "model": model, "serial": serial, "system": system})
}

/// What opens the answer to one request: a key made for it.
enum Reply {
    /// Format 1, with the id of the server's telemetry key
    Box(box_::SecretKey, String),
    /// Format 2 (telemetry_hybrid.rs)
    Hybrid(telemetry_hybrid::Reply),
}

/// What the service asks with and checks the answer against.
struct Question {
    device_id: String,
    /// The fingerprint of the service's key
    key_fp: String,
    reply: Reply,
}

impl Question {
    /// Opens `envelope` when the paired server made it for this question.
    fn open(&self, envelope: &Value, paired: &Paired) -> Result<Value, String> {
        match &self.reply {
            Reply::Box(secret, server_key_id) => {
                let sealed = SealedAnswer::read(envelope)?;
                sealed.verify(&paired.key)?;
                if sealed.device_id != self.device_id {
                    return Err("the answer is for another device".to_owned());
                }
                if sealed.server_key_id != server_key_id {
                    return Err("the answer names another server key".to_owned());
                }
                sealed.open(secret)
            }
            Reply::Hybrid(reply) => {
                let text = telemetry_hybrid::open(envelope, &self.device_id, &paired.key, reply)?;
                serde_json::from_slice(&text).map_err(|_| "the answer is no JSON".to_owned())
            }
        }
    }
}

/// What the server gave root to do.
#[derive(Debug, Default, PartialEq)]
struct Work {
    commands: Vec<Value>,
    /// Results for the commands the service doesn't know
    refused: Vec<Value>,
    response_state: Option<Value>,
}

/// Whether a command is one the root service takes.
fn takes(command: &Value) -> bool {
    match command.get("command").and_then(Value::as_str) {
        Some(crate::fleet::RUN) => matches!(
            command.pointer("/args/type").and_then(Value::as_str),
            Some("restart" | "update" | "install" | "file_deploy" | "wazuh_agent")
        ),
        // Each entry is checked before it is set up (fleet/resources.rs)
        Some(crate::fleet::RESOURCES | wire::LOCK_SCREEN) => true,
        _ => false,
    }
}

/// Opens and checks the server's answer to `question`.
fn read_answer(text: &str, paired: &Paired, question: &Question) -> Result<Work, String> {
    let answer: Value = serde_json::from_str(text).map_err(|_| "the answer is no JSON".to_owned())?;
    let Some(envelope) = answer.get("neodesk_envelope") else {
        return Err(NO_CHANNEL.to_owned());
    };
    let content = question.open(envelope, paired)?;
    let text = |key: &str| content.get(key).and_then(Value::as_str);
    if content.get("root_channel").and_then(Value::as_i64) != Some(1) {
        return Err("the answer is none for the root service".to_owned());
    }
    if text("device_id") != Some(&question.device_id) || text("key_fp") != Some(&question.key_fp) {
        return Err("the answer is for another device".to_owned());
    }
    match text("service_key") {
        Some("approved") => {}
        Some("waiting") => return Err(KEY_WAITS.to_owned()),
        _ => return Err(KEY_REFUSED.to_owned()),
    }
    let server_time = text("server_time")
        .and_then(wire::parse_time)
        .ok_or_else(|| "the answer has no time".to_owned())?;
    let mut work = Work { response_state: content.get("response_state").cloned(), ..Default::default() };
    for command in content.get("commands").and_then(Value::as_array).into_iter().flatten() {
        // By the server's clock: this Mac's never decides
        let valid = command
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(wire::parse_time)
            .map_or(false, |expires| expires > server_time);
        if !valid {
            log::warn!("root channel: left out command {}, it expired", command.get("id").unwrap_or(&Value::Null));
        } else if takes(command) {
            work.commands.push(command.clone());
        } else if let Some(id) = command.get("id").and_then(Value::as_i64) {
            // A newer server's: it hears so, and doesn't send it for ever
            log::warn!("root channel: command {id} is none for this service");
            work.refused.push(json!({
                "id": id,
                "status": "unsupported",
                "result": {"code": "unsupported_type", "run_id": command.pointer("/args/run_id")},
            }));
        }
    }
    Ok(work)
}

/// Whether the managing server's device API answers at `api`. A root `--join`
/// asks this once (onboard/mod.rs): the service presents its key over this
/// address, and unlike the person's app it has no fall-back to the signal
/// port, so a server whose API port isn't reachable would leave `--join`
/// saying "waits for approval" while nothing ever arrives. `Err` carries why.
#[cfg(target_os = "linux")]
pub fn api_reachable(api: &str) -> Result<(), String> {
    let url = format!("{api}/api/health");
    let rt = hbb_common::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| err.to_string())?;
    rt.block_on(async {
        match send(|client| client.get(&url), &url).await {
            Ok((status, _)) if (200..300).contains(&status) => Ok(()),
            Ok((status, _)) => Err(format!("it answered {status}")),
            Err(err) => Err(err.to_string()),
        }
    })
}

/// Sends a request to the paired server, over https only with a
/// certificate that checks out.
async fn send(request: impl FnOnce(reqwest::Client) -> reqwest::RequestBuilder, url: &str) -> ResultType<(u16, String)> {
    let client = if url.starts_with("https://") {
        crate::hbbs_http::create_http_client_async_with_url_strict(url).await?
    } else {
        crate::hbbs_http::create_http_client_async_with_url(url).await
    };
    let answer = request(client).timeout(TIMEOUT).send().await?;
    Ok((answer.status().as_u16(), answer.text().await?))
}

/// The server's answer said that the request was too large.
const TOO_LARGE: &str = "the request was too large for the server (HTTP 413)";

/// One question to the server: hands over `results` and returns the work.
/// Ok only for its sealed answer to this question, so then it has them.
async fn ask_server(
    paired: &Paired,
    key: &ServiceKey,
    results: &[Value],
    snapshots: &[Value],
    app_missing: Option<bool>,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] signed_in: Option<bool>,
) -> ResultType<Work> {
    let nonce = randombytes(32);
    let url = format!("{}/api/telemetry/key?nonce={}", paired.api, URL_SAFE_NO_PAD.encode(&nonce));
    let (status, text) = send(|client| client.get(&url), &url).await?;
    if status != 200 {
        bail!("telemetry key: HTTP {status}");
    }
    let now = hbb_common::get_time() / 1000;
    // As the app does it: a server that knows format 2 shows it at least once
    // a day (neodesk::telemetry_server_key)
    let lesser = !crate::hbbs_http::neodesk::had_signed_key(
        &LocalConfig::get_option(HYBRID_OPTION),
        &paired.key_text,
        now,
    ) && !crate::hbbs_http::neodesk::only_hybrid_keys();
    let server_key = crate::hbbs_http::neodesk::read_key_answer(
        &serde_json::from_str(&text)?,
        &nonce,
        &paired.key,
        lesser,
    )?;
    if server_key.hybrid.is_some() {
        LocalConfig::set_option(HYBRID_OPTION.to_owned(), format!("{} {now}", paired.key_text));
    }

    let device_id = Config::get_id();
    let service_key = key.text();
    let device_key = sign::SecretKey::from_slice(&Config::get_key_pair().0)
        .ok_or_else(|| hbb_common::anyhow::anyhow!("the device's key is unavailable"))?;
    let mut payload = json!({
        "id": device_id,
        "version": crate::VERSION,
        "results": results,
        "service_key": service_key,
        "device_proof": proof(&device_id, &service_key, &paired.key_text, &device_key),
        "computer": computer(),
        "fleet_revision": crate::fleet::resources_revision(&crate::fleet::Server::of(&paired.key_text)),
    });
    if !snapshots.is_empty() {
        payload["snapshots"] = json!(snapshots);
    }
    if let Some(report) = crate::response::report() {
        payload["response_report"] = report;
    }
    if let Some(missing) = app_missing {
        payload["app_missing"] = json!(missing);
    }
    #[cfg(target_os = "macos")]
    {
        let (user, root) = crate::signed_out::own_word();
        payload["shell"] = json!({"user": user, "root": root, "signed_in": signed_in.unwrap_or(true)});
    }
    let (mut envelope, reply) = seal(&payload, &server_key, &device_id, key, next_sequence()?)
        .map_err(|err| hbb_common::anyhow::anyhow!(err))?;
    // The server looks up who signed; the payload names the key once more
    envelope["service_key"] = json!(service_key);
    let question = Question {
        key_fp: wire::key_fingerprint(&key.public.0),
        device_id,
        reply,
    };
    let body = json!({"id": question.device_id, "neodesk_envelope": envelope}).to_string();
    let url = format!("{}/api/heartbeat", paired.api);
    let (status, text) = send(
        |client| {
            client
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body)
        },
        &url,
    )
    .await?;
    if status == 413 {
        bail!(TOO_LARGE);
    }
    if status != 200 {
        bail!("HTTP {status}");
    }
    read_answer(&text, paired, &question).map_err(|err| hbb_common::anyhow::anyhow!(err))
}

/// Seals a request in the best format the server has a key for, signed with
/// the service's own key.
fn seal(
    payload: &Value,
    server: &crate::hbbs_http::neodesk::SealingKey,
    device_id: &str,
    key: &ServiceKey,
    sequence: u64,
) -> Result<(Value, Reply), String> {
    if let Some(hybrid) = &server.hybrid {
        let text = serde_json::to_vec(payload).map_err(|err| err.to_string())?;
        let (envelope, reply) =
            telemetry_hybrid::seal(&text, device_id, &key.secret, sequence, hybrid, &Call::root())?;
        return Ok((envelope, Reply::Hybrid(reply)));
    }
    let (public, secret) = box_::gen_keypair();
    let envelope = telemetry::seal_envelope(
        payload,
        &server.id,
        &server.public_key,
        device_id,
        &public,
        sequence,
        ROOT_CHANNEL,
        &key.secret,
    )?;
    Ok((envelope, Reply::Box(secret, server.id.clone())))
}

/// How far ahead of its own clock the server takes a number.
const SEQUENCE_AHEAD: Duration = Duration::from_secs(24 * 3600);

/// The number of the next request: the time, or one above the last number
/// when the clock stands behind it. So a lost counter file starts above
/// what the server has seen.
fn next_sequence() -> ResultType<u64> {
    let app = hbb_common::config::APP_NAME.read().unwrap().clone();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    Ok(crate::hbbs_http::seal_sequence::next_by_clock(
        &Config::path(format!("{app}_root_sequence")),
        now,
        SEQUENCE_AHEAD.as_millis() as u64,
    )?)
}

/// Why the service takes no work, None when it may.
fn unfit() -> Option<String> {
    if !crate::fleet::host_is_elevated() {
        return Some("this process isn't root".to_owned());
    }
    #[cfg(target_os = "macos")]
    if let Some(part) = crate::platform::macos::program_changeable() {
        return Some(format!("someone other than root can change {part}"));
    }
    None
}

/// In the background service: asks the paired server for work, for as long
/// as the service runs.
pub(crate) fn start_root_service() {
    if !runs_here() {
        return;
    }
    let started = std::thread::Builder::new().name("root-channel".to_owned()).spawn(|| {
        // An isolation in force goes back before anything else
        crate::response::start_in_service();
        let mut paired = wait_for_server();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let (path, trusted) = (service_key_path(), service_key_is_private as fn(&std::path::Path) -> bool);
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let (path, trusted) = (std::path::PathBuf::new(), (|_: &std::path::Path| false) as fn(&std::path::Path) -> bool);
        let mut said = String::new();
        let key = loop {
            let ready = settle_server(&paired.key_text)
                .map_err(|err| format!("the former server's key is still there: {err}"))
                .and_then(|_| ServiceKey::load(&path, trusted).map_err(|err| err.to_string()));
            match ready {
                Ok(key) => break key,
                Err(why) if why != said => {
                    log::error!("root channel: takes no work yet, {why}");
                    said = why;
                }
                Err(_) => {}
            }
            // A full disk or one that comes late: the server can be another
            // one by then
            std::thread::sleep(LOOK);
            paired = wait_for_server();
        };
        log::info!("root channel: takes work of {}", paired.api);
        service_loop(paired, key);
    });
    if let Err(err) = started {
        log::error!("root channel: the thread did not start: {err}");
    }
}

/// How often the service looks whether a server may manage this computer.
const LOOK: Duration = Duration::from_secs(10);
/// How long the install-time file has to be gone before the lasting response
/// state goes too, and the app before the server hears of it.
const GONE_FOR: Duration = Duration::from_secs(60);

/// Whether the service once worked for a server, so a computer now without a
/// file has a former isolation to let go of. The key is in `LocalConfig`,
/// where [`settle_server`] keeps it.
fn had_a_former_server() -> bool {
    !LocalConfig::get_option(SERVER_OPTION).is_empty()
}

/// Waits until a server may manage this computer. A device management system
/// can bring the install-time file after the service has started.
fn wait_for_server() -> Paired {
    let mut said = String::new();
    let mut without = Duration::ZERO;
    loop {
        crate::fleet::retry_removals();
        let paired = paired_now();
        if paired.is_none() && had_a_former_server() {
            crate::fleet::leave_former_server(None);
        }
        // A new file may be on its way. Without one an administrator took the
        // Mac away from its server, and nobody could end its isolation
        if paired.is_none() && without < GONE_FOR {
            without += LOOK;
            // Only a service that once worked for a server has anything to let
            // go of; one that never did leaves its state and its log alone.
            if without >= GONE_FOR && had_a_former_server() {
                crate::response::forget_former_server();
            }
        }
        if paired.is_some() {
            without = Duration::ZERO;
            // Its server is fixed in this process from now on
            crate::onboard::companion::load_install_file();
        }
        let why = match paired {
            None => "no server manages this computer".to_owned(),
            Some(paired) => match left_now(&paired).map(str::to_owned).or_else(unfit) {
                None => return paired,
                Some(why) => format!("takes no work of {}, {why}", paired.api),
            },
        };
        if why != said {
            log::info!("root channel: {why}");
            said = why;
        }
        std::thread::sleep(LOOK);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn service_loop(paired: Paired, key: ServiceKey) {
    let mut last: Option<Instant> = None;
    let mut wait = Duration::ZERO;
    let mut asked = false;
    // Results the server has not taken yet
    let mut waiting: Vec<Value> = Vec::new();
    let mut pace = Pace::default();
    // Every server counts its commands from 1
    let server = crate::fleet::Server::of(&paired.key_text);
    let mut failed = String::new();
    CONTACT.lock().unwrap().known = LocalConfig::get_option(ANSWERED_OPTION) == paired.key_text;
    // What only root can read of the computer goes along every hour
    let mut inventory: Option<Instant> = None;
    let mut app = AppWatch::default();
    let mut sign_ins = SignInWatch::default();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = ASK.notified() => asked = true,
        }
        if let Some(why) = left_now(&paired) {
            end_for_another_server(why);
        }
        crate::fleet::leave_former_server(Some(server.clone()));
        keep(&mut waiting, crate::fleet::take_results(&server));
        keep(&mut waiting, crate::response::take_results());
        app.look(app_is_there(), Instant::now());
        sign_ins.look(somebody_at_screen(), anybody_has_a_session, Instant::now());
        let since = last.map_or(POLL, |at| at.elapsed());
        let now = asked || ((!waiting.is_empty() || app.is_news() || sign_ins.is_news()) && failed.is_empty());
        if since < GAP {
            continue;
        }
        // Asked last: it says once that the state changed
        if !(now || since >= wait || crate::response::sealed_heartbeat_due(Some(since))) {
            continue;
        }
        asked = false;
        last = Some(Instant::now());
        let results = pace.take(&mut waiting, 0, Instant::now());
        let snapshots = if inventory.map_or(true, |at| at.elapsed() >= INVENTORY) {
            vec![crate::fleet::wazuh::snapshot()]
        } else {
            Vec::new()
        };
        let extras = !snapshots.is_empty();
        let (missing, signed_in) = (app.missing, sign_ins.signed_in);
        match ask_server(&paired, &key, &results, &snapshots, missing, signed_in).await {
            Ok(work) => {
                app.told = missing;
                sign_ins.told = signed_in;
                if extras {
                    inventory = Some(Instant::now());
                }
                pace.after(Outcome::Delivered, results, extras, Instant::now());
                // The answer took its time: the administrator may have
                // moved the computer meanwhile
                if let Some(why) = left_now(&paired) {
                    end_for_another_server(why);
                }
                crate::response::on_sealed_answer(work.response_state.as_ref());
                wait = if crate::response::isolated() { POLL_ISOLATED } else { POLL };
                failed.clear();
                CONTACT.lock().unwrap().answered();
                if LocalConfig::get_option(ANSWERED_OPTION) != paired.key_text {
                    LocalConfig::set_option(ANSWERED_OPTION.to_owned(), paired.key_text.clone());
                }
                keep(&mut waiting, work.refused);
                let arrived = Instant::now();
                keep(&mut waiting, telemetry::process_commands_at(&work.commands, arrived, &paired.key_text));
            }
            Err(err) => {
                wait = RETRY;
                let err = err.to_string();
                CONTACT.lock().unwrap().failed(&err);
                let outcome = if err == TOO_LARGE { Outcome::TooLarge } else { Outcome::Failed };
                // Too large with the report: the next request goes without it
                if extras && outcome == Outcome::TooLarge {
                    inventory = Some(Instant::now());
                }
                let again = pace.after(outcome, results, extras, Instant::now());
                waiting.splice(0..0, again);
                if err != failed {
                    log::warn!("root channel: {err}");
                    failed = err;
                }
            }
        }
    }
}

/// The service ends; launchd starts it anew, and it reads who manages the
/// computer from the beginning. A task that runs is not started again.
fn end_for_another_server(why: &str) -> ! {
    log::warn!("root channel: ends, {why}");
    log::logger().flush();
    std::process::exit(0);
}

/// In the service: what it tells the app. `asked` when the app heard of
/// work for it.
pub(crate) fn status_for_app(asked: bool) -> Status {
    let now = Instant::now();
    let ready = {
        let mut contact = CONTACT.lock().unwrap();
        if asked {
            contact.work_waits(now);
        }
        contact.ready(now)
    };
    if asked {
        ASK.notify_one();
    }
    let names_server = paired_now().is_some();
    Status {
        ready,
        capabilities: listed_capabilities(ready, names_server && unfit().is_none()),
        note: crate::response::note(),
        names_server,
    }
}

/// `managed`: a server may manage this computer over the service, which then
/// takes the resource lists, now or once its key is approved.
fn listed_capabilities(ready: bool, managed: bool) -> Vec<String> {
    let mut out = if ready { capabilities_of_service() } else { Vec::new() };
    if ready || managed {
        out.push(RESOURCES_CAPABILITY.to_owned());
    }
    out
}

fn capabilities_of_service() -> Vec<String> {
    let mut out = vec![CAPABILITY.to_owned()];
    if crate::fleet::wazuh::capable() {
        out.push(crate::fleet::wazuh::CAPABILITY.to_owned());
        out.push(crate::fleet::wazuh::ACTIONS_CAPABILITY.to_owned());
    }
    out.extend(crate::response::capabilities().into_iter().map(str::to_owned));
    out
}

/// In the app, before a heartbeat: asks the service how it is.
pub(crate) async fn refresh() {
    if !runs_here() {
        return;
    }
    // On a Mac the person's process asks the service only when it is the
    // installed Companion. On Linux the service manages the installed Desktop,
    // whose person process is not a Companion, so it asks whenever installed.
    #[cfg(not(target_os = "linux"))]
    if !crate::onboard::is_installed_companion() {
        return;
    }
    #[cfg(target_os = "linux")]
    if !crate::platform::is_installed() {
        return;
    }
    let fresh = HEARD
        .lock()
        .unwrap()
        .tried
        .map_or(false, |at| at.elapsed() < STATUS_FOR);
    if !fresh {
        talk(false).await;
    }
}

/// In the app: the server has work for the service.
pub(crate) async fn ask_now() {
    if runs_here() {
        talk(true).await;
    }
}

async fn talk(work: bool) {
    let status = async {
        let mut conn = ipc::connect_service(1000).await.ok()?;
        conn.send(&Data::RootChannelAsk(work)).await.ok()?;
        match conn.next_timeout(3000).await {
            Ok(Some(Data::RootChannelStatus(status))) => Some(status),
            _ => None,
        }
    }
    .await;
    // The person's process drops the managed file's fixed server as soon as
    // the service says no file names a server any more (--leave-server), so it
    // stops counting that server allowed (server_rights::fixed_by_install)
    // without waiting for its own restart. Only on a real answer from the
    // service, not the default before the first one.
    #[cfg(target_os = "linux")]
    if status.as_ref().map_or(false, |s| !s.names_server) {
        crate::onboard::companion::forget_install_file();
    }
    HEARD.lock().unwrap().hear(status, Instant::now());
    crate::response::note_from_service(&listed().note);
}

/// In the app: whether the resource lists are the service's, so the app sets
/// none up, also where it runs as root on root's own desktop.
pub(crate) fn service_takes_resources() -> bool {
    listed().capabilities.iter().any(|capability| capability == RESOURCES_CAPABILITY)
}

/// What the app lists for the service: empty where none takes work.
pub(crate) fn listed() -> Status {
    HEARD
        .lock()
        .unwrap()
        .status
        .as_ref()
        .map(|(_, status)| status.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::sodiumoxide::crypto::secretbox;

    #[test]
    fn the_root_channel_stays_out_of_headless() {
        // A managed Desktop and the Mac run it; NeoDesk Headless never does,
        // so its wait_for_server/forget can't drop its server or isolation.
        assert!(runs_for(true, false), "a managed Desktop or the Mac runs it");
        assert!(!runs_for(true, true), "NeoDesk Headless must not run it");
        assert!(!runs_for(false, false), "an unsupported system does not run it");
    }

    // A service that once worked for a server lets its former isolation go a
    // minute after its file is gone; one that never had a server does not. The
    // note is in LocalConfig (settle_server), so reading it anywhere else sees
    // nothing and nobody could end that isolation.
    #[test]
    fn only_a_former_server_lets_the_service_let_go() {
        let before = LocalConfig::get_option(SERVER_OPTION);
        LocalConfig::set_option(SERVER_OPTION.to_owned(), "a-former-servers-key".to_owned());
        assert!(had_a_former_server(), "a noted former server is let go of");
        LocalConfig::set_option(SERVER_OPTION.to_owned(), String::new());
        assert!(!had_a_former_server(), "no former server, nothing to let go of");
        LocalConfig::set_option(SERVER_OPTION.to_owned(), before);
    }

    struct Server {
        public: sign::PublicKey,
        secret: sign::SecretKey,
    }

    impl Server {
        fn new() -> Self {
            let (public, secret) = sign::gen_keypair();
            Self { public, secret }
        }

        fn paired(&self) -> Paired {
            Paired::from_file(&InstallFile {
                companion: true,
                product: crate::onboard::install_file::PRODUCT_DESKTOP.to_owned(),
                server: "desk.example".to_owned(),
                key: STANDARD.encode(self.public.0),
                api: "https://desk.example".to_owned(),
                ..Default::default()
            })
            .unwrap()
        }

        /// The answer as neodesk-server's sealTelemetryResponse makes it.
        fn seal(&self, device: &str, key_id: &str, to: &box_::PublicKey, content: &Value) -> Value {
            let (ephemeral, secret) = box_::gen_keypair();
            let nonce = secretbox::gen_nonce();
            let shared = secretbox::Key(box_::precompute(to, &secret).0);
            let sealed = secretbox::seal(content.to_string().as_bytes(), &nonce, &shared);
            let (e, n, c) = (STANDARD.encode(ephemeral.0), STANDARD.encode(nonce.0), STANDARD.encode(sealed));
            let message = format!("1|{device}|7|{key_id}|{e}|{n}|{c}");
            json!({"neodesk_envelope": {
                "version": 1, "device_id": device, "sequence": 7, "server_key_id": key_id,
                "ephemeral_public_key": e, "nonce": n, "ciphertext": c,
                "signature": STANDARD.encode(sign::sign(message.as_bytes(), &self.secret)),
            }})
        }
    }

    fn question() -> (Question, box_::PublicKey) {
        let (public, secret) = box_::gen_keypair();
        let q = Question {
            device_id: "123456789".to_owned(),
            key_fp: "aa".repeat(32),
            reply: Reply::Box(secret, "k1".to_owned()),
        };
        (q, public)
    }

    fn content(q: &Question) -> Value {
        json!({
            "root_channel": 1, "device_id": q.device_id, "key_fp": q.key_fp, "service_key": "approved",
            "server_time": "2026-12-23T20:00:00.000Z",
            "commands": [
                {"id": 1, "command": "fleet.run", "args": {"run_id": 1, "type": "install", "script": "jq"}, "expires_at": "2026-12-23T20:10:00.000Z"},
                {"id": 2, "command": "fleet.run", "args": {"run_id": 2, "type": "script", "script": "id"}, "expires_at": "2026-12-23T20:10:00.000Z"},
                {"id": 3, "command": "fleet.run", "args": {"run_id": 3, "type": "restart"}, "expires_at": "2026-12-23T19:59:59.000Z"},
                {"id": 4, "command": "files.read", "args": {"path": "/etc/passwd"}, "expires_at": "2026-12-23T20:10:00.000Z"},
                {"id": 5, "command": "fleet.run", "args": {"run_id": 5, "type": "update"}},
                {"id": 6, "command": "fleet.resources", "args": {"revision": "r1", "resources": []}, "expires_at": "2026-12-23T20:10:00.000Z"},
            ],
        })
    }

    #[test]
    fn the_server_hears_of_an_app_that_stays_gone_and_of_one_that_is_back() {
        let begin = Instant::now();
        let at = |seconds: u64| begin + Duration::from_secs(seconds);
        let mut app = AppWatch::default();
        app.look(None, at(0));
        assert!(!app.is_news());
        app.look(Some(true), at(3));
        assert_eq!((app.missing, app.is_news()), (Some(false), true));
        app.told = app.missing;
        // Replaced in Finder, or by an update
        app.look(Some(false), at(10));
        app.look(Some(false), at(60));
        app.look(None, at(65));
        app.look(Some(false), at(75));
        app.look(Some(false), at(130));
        assert!(!app.is_news());
        app.look(Some(false), at(135));
        assert_eq!((app.missing, app.is_news()), (Some(true), true));
        app.told = app.missing;
        app.look(Some(true), at(136));
        assert_eq!((app.missing, app.is_news()), (Some(false), true));
    }

    #[test]
    fn the_server_hears_when_somebody_signs_in_and_when_the_last_one_left() {
        let begin = Instant::now();
        let at = |seconds: u64| begin + Duration::from_secs(seconds);
        let never = || -> bool { panic!("looked elsewhere") };
        let mut watch = SignInWatch::default();
        watch.look(None, never, at(0));
        assert!(!watch.is_news());
        watch.look(Some(true), never, at(3));
        assert_eq!((watch.signed_in, watch.is_news()), (Some(true), true));
        watch.told = watch.signed_in;
        // The screen is free, but somebody is still in the background
        watch.look(Some(false), || true, at(6));
        assert!(!watch.is_news());
        watch.look(Some(false), never, at(9));
        watch.look(Some(false), || false, at(16));
        assert_eq!((watch.signed_in, watch.is_news()), (Some(false), true));
        // Still news until the server took it
        watch.look(Some(false), never, at(19));
        assert!(watch.is_news());
        watch.told = watch.signed_in;
        assert!(!watch.is_news());
        // Somebody signs in right after a look elsewhere, and leaves again
        watch.look(Some(true), never, at(20));
        assert_eq!((watch.signed_in, watch.is_news()), (Some(true), true));
        watch.look(Some(false), || false, at(21));
        assert!(!watch.is_news());
    }

    #[test]
    fn root_takes_its_own_unexpired_work_of_the_paired_server() {
        let server = Server::new();
        let (q, to) = question();
        let answer = server.seal(&q.device_id, "k1", &to, &content(&q)).to_string();
        let work = read_answer(&answer, &server.paired(), &q).unwrap();
        // Neither the script, the expired restart, the file nor the task
        // without an end
        let ids = |list: &[Value]| list.iter().map(|c| c["id"].as_i64().unwrap()).collect::<Vec<_>>();
        assert_eq!(ids(&work.commands), [1, 6]);
        // What it doesn't know it says so for, or the task waits for ever
        assert_eq!(ids(&work.refused), [2, 4]);
        assert!(work.refused.iter().all(|r| r["status"] == "unsupported"));
    }

    /// The server keeps a resource list for a service whose key still waits,
    /// and sends it to the app of a computer that no server manages.
    #[test]
    fn a_managed_computer_says_that_its_service_takes_resources() {
        let lists = |ready, managed| {
            let listed = listed_capabilities(ready, managed);
            [CAPABILITY, RESOURCES_CAPABILITY].map(|capability| listed.iter().any(|c| c == capability))
        };
        assert_eq!(lists(false, false), [false, false]);
        assert_eq!(lists(false, true), [false, true]);
        assert_eq!(lists(true, true), [true, true]);
    }

    #[test]
    fn root_takes_nothing_until_its_key_is_approved() {
        let server = Server::new();
        let (q, to) = question();
        for (state, why) in [(Some("waiting"), KEY_WAITS), (Some("refused"), KEY_REFUSED), (None, KEY_REFUSED)] {
            let mut content = content(&q);
            content["service_key"] = json!(state);
            let answer = server.seal(&q.device_id, "k1", &to, &content).to_string();
            assert_eq!(read_answer(&answer, &server.paired(), &q).unwrap_err(), why);
        }
    }

    /// The person's app has the device's key, so the service signs with one of
    /// its own, in both formats.
    #[test]
    fn a_request_carries_the_service_keys_signature() {
        let (public, secret) = sign::gen_keypair();
        let key = ServiceKey { public, secret };
        let payload = json!({"id": "123456789"});
        let (server_public, _) = box_::gen_keypair();
        let hybrid_key = hbb_common::hybrid::PrivateKey::generate().unwrap();
        let mut server = crate::hbbs_http::neodesk::SealingKey {
            id: "k1".to_owned(),
            public_key: STANDARD.encode(server_public.0),
            hybrid: None,
            seals_rule_reads_hint: false,
        };
        let (envelope, reply) = seal(&payload, &server, "123456789", &key, 5).unwrap();
        assert!(matches!(reply, Reply::Box(..)));
        let text = |name: &str| envelope[name].as_str().unwrap().to_owned();
        let signed = format!(
            "root|1|123456789|5|k1|{}|{}|{}|{}",
            text("ephemeral_public_key"), text("nonce"), text("ciphertext"), text("response_public_key"),
        );
        let signature = sign::Signature::from_bytes(&STANDARD.decode(text("signature")).unwrap()).unwrap();
        assert!(sign::verify_detached(&signature, signed.as_bytes(), &key.public));

        server.hybrid = Some(hybrid_key.public_key().to_vec());
        let (envelope, reply) = seal(&payload, &server, "123456789", &key, 6).unwrap();
        assert_eq!((envelope["version"].as_i64(), envelope["channel"].as_str()), (Some(2), Some(ROOT_CHANNEL)));
        // Its answer opens, and another request's doesn't
        let paired_server = Server::new();
        let question = Question { device_id: "123456789".to_owned(), key_fp: "aa".repeat(32), reply };
        let answer = |to: &[u8]| {
            let sealed = telemetry_hybrid::tests::seal_answer(
                content(&question).to_string().as_bytes(),
                "123456789",
                &telemetry_hybrid::hash(hybrid_key.public_key()),
                to,
                &paired_server.secret,
            );
            json!({"neodesk_envelope": sealed}).to_string()
        };
        let to = STANDARD.decode(envelope["response_key"].as_str().unwrap()).unwrap();
        let work = read_answer(&answer(&to), &paired_server.paired(), &question).unwrap();
        assert_eq!(work.commands.len(), 2);
        let other = hbb_common::hybrid::PrivateKey::generate().unwrap();
        assert!(read_answer(&answer(other.public_key()), &paired_server.paired(), &question).is_err());
    }

    #[test]
    fn a_key_somebody_else_could_have_read_is_replaced() {
        let path = std::env::temp_dir().join(format!("nd-service-key-{}", std::process::id()));
        let load = |trusted: bool| ServiceKey::load(&path, |_| trusted).unwrap().text();
        let first = load(true);
        assert_eq!(load(true), first, "kept over a restart");
        let second = load(false);
        assert_ne!(second, first);
        std::fs::write(&path, "broken").unwrap();
        assert_ne!(load(true), second);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn root_refuses_an_answer_that_is_not_the_paired_servers_to_this_question() {
        let server = Server::new();
        let paired = server.paired();
        let (q, to) = question();
        let good = content(&q);
        let refused = |answer: Value| read_answer(&answer.to_string(), &paired, &q).unwrap_err();

        // Signed with a key the person chose
        assert!(refused(Server::new().seal(&q.device_id, "k1", &to, &good)).contains("signature"));
        // The paired server's answer to another request: the person's own,
        // or an earlier one of root's
        let (_, other) = question();
        assert!(refused(server.seal(&q.device_id, "k1", &other, &good)).contains("decryption"));
        // Another device's
        assert!(refused(server.seal("987654321", "k1", &to, &good)).contains("another device"));
        let mut changed = good.clone();
        changed["key_fp"] = json!("bb".repeat(32));
        assert!(refused(server.seal(&q.device_id, "k1", &to, &changed)).contains("another device"));
        // An answer the server made for the app
        let mut changed = good.clone();
        changed.as_object_mut().unwrap().remove("root_channel");
        assert!(refused(server.seal(&q.device_id, "k1", &to, &changed)).contains("none for the root"));
        assert!(refused(server.seal(&q.device_id, "k2", &to, &good)).contains("another server key"));
        // One changed on the way
        let mut changed = server.seal(&q.device_id, "k1", &to, &good);
        changed["neodesk_envelope"]["sequence"] = json!(8);
        assert!(refused(changed).contains("mismatch"));
        // A server without the channel answers in clear
        assert!(refused(json!({"modified_at": 0, "commands": good["commands"]})).contains("no sealed answer"));
    }

    #[test]
    fn root_works_only_for_the_server_the_device_is_with() {
        let paired = Server::new().paired();
        let (key, api) = (paired.key_text.clone(), paired.api.clone());
        assert_eq!(left(&paired, Some(&paired), &key, &api), None);
        assert_eq!(left(&paired, Some(&paired), &key, &format!("{api}/")), None);
        // An administrator took the file away, or named another server
        assert!(left(&paired, None, &key, &api).is_some());
        assert!(left(&paired, Some(&Server::new().paired()), &key, &api).is_some());
        // The app is with another server: one compiled in wins over the file
        assert!(left(&paired, Some(&paired), "b3RoZXI=", &api).is_some());
        assert!(left(&paired, Some(&paired), &key, "https://other.example").is_some());
    }

    /// Otherwise the server hands root's work to the app, which refuses it
    /// for good.
    #[test]
    fn a_restart_or_a_dead_network_does_not_give_the_work_to_the_app() {
        let start = Instant::now();
        let later = |seconds: u64| start + Duration::from_secs(seconds);
        let mut contact = Contact { known: false, unfetched: None };
        assert!(!contact.ready(start), "no server has answered yet");
        contact.answered();
        assert!(contact.ready(later(100_000)), "nothing waits");
        // The app hears of work twice, the service gets none of it
        contact.work_waits(later(100_000));
        contact.work_waits(later(100_600));
        assert!(contact.ready(later(100_899)));
        assert!(!contact.ready(later(100_900)));
        contact.answered();
        assert!(contact.ready(later(100_900)));
        // Anyone on the way can answer in clear; only the server says that
        // the key counts no more
        contact.failed(NO_CHANNEL);
        contact.failed("HTTP 502");
        assert!(contact.ready(later(100_900)));
        contact.failed(KEY_REFUSED);
        assert!(!contact.ready(later(100_900)));

        let mut heard = Heard { tried: None, status: None };
        let ready = Status { ready: true, capabilities: vec![CAPABILITY.to_owned()], ..Default::default() };
        heard.hear(Some(ready.clone()), start);
        heard.hear(None, later(119));
        assert_eq!(heard.status.as_ref().map(|(_, status)| status), Some(&ready));
        heard.hear(None, later(120));
        assert!(heard.status.is_none());
        // What the service says counts at once
        heard.hear(Some(ready), later(130));
        heard.hear(Some(Status::default()), later(131));
        assert!(!heard.status.unwrap().1.ready);
    }

    #[test]
    fn a_result_waits_once() {
        let result = |id: i64, status: &str| json!({"id": id, "status": status, "result": {}});
        let mut waiting = Vec::new();
        keep(&mut waiting, vec![result(1, "running")]);
        // The server sent command 1 again before it had the result
        keep(&mut waiting, vec![result(1, "ok"), result(1, "ok"), result(2, "ok")]);
        keep(&mut waiting, vec![result(1, "ok"), result(1, "running")]);
        let seen: Vec<_> = waiting.iter().map(|r| (r["id"].as_i64().unwrap(), r["status"].as_str().unwrap())).collect();
        assert_eq!(seen, [(1, "running"), (1, "ok"), (2, "ok")]);
    }

    #[test]
    fn only_a_whole_file_of_a_companion_names_a_server() {
        let whole = InstallFile {
            companion: true,
            product: crate::onboard::install_file::PRODUCT_DESKTOP.to_owned(),
            server: "desk.example:21116".to_owned(),
            key: STANDARD.encode([7u8; 32]),
            ..Default::default()
        };
        assert_eq!(Paired::from_file(&whole).unwrap().api, "https://desk.example");
        // The marker that makes the file the service's own: companion=Y on a
        // Mac, product=desktop on Linux. Clearing it leaves no managed file.
        #[cfg(target_os = "linux")]
        let not_managed = InstallFile { product: String::new(), ..whole.clone() };
        #[cfg(not(target_os = "linux"))]
        let not_managed = InstallFile { companion: false, ..whole.clone() };
        for broken in [
            not_managed,
            InstallFile { key: String::new(), ..whole.clone() },
            InstallFile { key: STANDARD.encode([7u8; 31]), ..whole.clone() },
            InstallFile { server: String::new(), ..whole.clone() },
            InstallFile { api: "ftp://desk.example".to_owned(), ..whole.clone() },
            // It reads as another address than the one the requests go to
            InstallFile { api: r"https://other.example\@desk.example".to_owned(), ..whole.clone() },
            InstallFile { api: "https://desk.example@other.example".to_owned(), ..whole.clone() },
        ] {
            assert!(Paired::from_file(&broken).is_none(), "{broken:?}");
        }
    }
}
