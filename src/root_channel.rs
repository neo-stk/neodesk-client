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
//! - the answer names the device's id and key once more, and a task runs
//!   once: the service keeps its own ledger (fleet/mod.rs).
//!
//! It works for the server the device is with now, by the server's key as
//! everywhere (kx_minimum.rs): it reads the file again before every request
//! and before it runs what came back. When that names another server, or
//! none, the service ends and launchd starts it anew; what belonged to the
//! former server is forgotten then ([`settle_server`]).
//!
//! The person's process only learns that there is work and tells the service
//! to ask now ([`ask_now`]). That message carries nothing, so the worst it
//! can do is make the service ask early, at most every [`GAP`].

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    bail,
    config::{keys, Config, LocalConfig},
    log,
    sodiumoxide::crypto::{box_, sign},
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
};

/// The capability of a device whose root service takes its work itself.
pub const CAPABILITY: &str = "root_channel_v1";
/// The field of the app's sealed answer that says the service has work.
pub const CHECK_FIELD: &str = "root_check";

/// A server from before the channel answers a request of it in clear.
const NO_CHANNEL: &str = "the server gave no sealed answer: it may be older than this app";

/// How often the service asks without being told to.
const POLL: Duration = Duration::from_secs(300);
/// The time between two requests at least.
const GAP: Duration = Duration::from_secs(5);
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
    /// The server has answered the channel, now or before a restart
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
const SUPPORTED: bool = cfg!(target_os = "macos");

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
        let api = file.api_or_default();
        let url = url::Url::parse(&api).ok()?;
        if !file.companion || !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
            return None;
        }
        Some(Self { api, key_text, key })
    }
}

/// The server in the install-time file as it is now, None when there is no
/// file that counts.
fn paired_now() -> Option<Paired> {
    #[cfg(target_os = "macos")]
    let text = crate::platform::macos::companion_install_file_text();
    #[cfg(not(target_os = "macos"))]
    let text: Option<String> = None;
    Paired::from_file(&InstallFile::parse(&text?))
}

/// Why the service may no longer work for `paired`: the file names another
/// server by now (`file`), or the app's settings do (`key`, `api`), as
/// those of a build with a server compiled in, which win over the file.
fn left(paired: &Paired, file: Option<&Paired>, key: &str, api: &str) -> Option<&'static str> {
    if file != Some(paired) {
        return Some("the install-time file names it no more");
    }
    if key.trim() != paired.key_text || api.trim_end_matches('/') != paired.api {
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

/// At the start: what the service kept of a former server goes when the
/// device is with another one now, or with none. A new address of the same
/// server changes nothing.
fn settle_server(key: &str) {
    let before = LocalConfig::get_option(SERVER_OPTION);
    if before == key {
        return;
    }
    if !before.is_empty() {
        log::info!("root channel: this computer is no longer with the server it was with");
    }
    LocalConfig::set_option(ANSWERED_OPTION.to_owned(), String::new());
    LocalConfig::set_option(SERVER_OPTION.to_owned(), key.to_owned());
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

/// What the service asks with and checks the answer against.
struct Question {
    device_id: String,
    key_fp: String,
    /// The id of the server's telemetry key, which the server key signed
    server_key_id: String,
    secret: box_::SecretKey,
}

/// What the server gave root to do.
#[derive(Debug, Default, PartialEq)]
struct Work {
    commands: Vec<Value>,
    response_state: Option<Value>,
}

/// Whether a command is one the root service takes.
fn takes(command: &Value) -> bool {
    match command.get("command").and_then(Value::as_str) {
        Some(crate::fleet::RUN) => matches!(
            command.pointer("/args/type").and_then(Value::as_str),
            Some("restart" | "update" | "install" | "file_deploy" | "wazuh_agent")
        ),
        Some(wire::LOCK_SCREEN) => true,
        _ => false,
    }
}

/// Opens and checks the server's answer to `question`.
fn read_answer(text: &str, paired: &Paired, question: &Question) -> Result<Work, String> {
    let answer: Value = serde_json::from_str(text).map_err(|_| "the answer is no JSON".to_owned())?;
    let Some(envelope) = answer.get("neodesk_envelope") else {
        return Err(NO_CHANNEL.to_owned());
    };
    let sealed = SealedAnswer::read(envelope)?;
    sealed.verify(&paired.key)?;
    if sealed.device_id != question.device_id {
        return Err("the answer is for another device".to_owned());
    }
    if sealed.server_key_id != question.server_key_id {
        return Err("the answer names another server key".to_owned());
    }
    let content = sealed.open(&question.secret)?;
    let text = |key: &str| content.get(key).and_then(Value::as_str);
    if content.get("root_channel").and_then(Value::as_i64) != Some(1) {
        return Err("the answer is none for the root service".to_owned());
    }
    if text("device_id") != Some(&question.device_id) || text("key_fp") != Some(&question.key_fp) {
        return Err("the answer is for another device".to_owned());
    }
    let server_time = text("server_time")
        .and_then(wire::parse_time)
        .ok_or_else(|| "the answer has no time".to_owned())?;
    let commands = content
        .get("commands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|command| {
            // By the server's clock: this Mac's never decides
            let valid = command
                .get("expires_at")
                .and_then(Value::as_str)
                .and_then(wire::parse_time)
                .map_or(false, |expires| expires > server_time);
            if !valid || !takes(command) {
                log::warn!(
                    "root channel: left out command {} ({})",
                    command.get("id").unwrap_or(&Value::Null),
                    if valid { "none for root" } else { "expired" }
                );
                return false;
            }
            true
        })
        .cloned()
        .collect();
    Ok(Work { commands, response_state: content.get("response_state").cloned() })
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
async fn ask_server(paired: &Paired, results: &[Value]) -> ResultType<Work> {
    let url = format!("{}/api/telemetry/key", paired.api);
    let (status, text) = send(|client| client.get(&url), &url).await?;
    if status != 200 {
        bail!("telemetry key: HTTP {status}");
    }
    let (server_key_id, server_key) =
        crate::hbbs_http::neodesk::signed_telemetry_key(&text, &paired.key_text)?;

    let (public, secret) = box_::gen_keypair();
    let question = Question {
        device_id: Config::get_id(),
        key_fp: wire::key_fingerprint(&Config::get_key_pair().1),
        server_key_id,
        secret,
    };
    let mut payload = json!({"id": question.device_id, "version": crate::VERSION, "results": results});
    if let Some(report) = crate::response::report() {
        payload["response_report"] = report;
    }
    let envelope = telemetry::seal_envelope(
        &payload,
        &question.server_key_id,
        &server_key,
        &question.device_id,
        &public,
        next_sequence()?,
        ROOT_CHANNEL,
    )
    .map_err(|err| hbb_common::anyhow::anyhow!(err))?;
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

/// The number of the next request: the time, or one above the last number
/// when the clock stands behind it. So a lost counter file starts above
/// what the server has seen.
fn next_sequence() -> ResultType<u64> {
    let app = hbb_common::config::APP_NAME.read().unwrap().clone();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    Ok(crate::hbbs_http::seal_sequence::next(
        &Config::path(format!("{app}_root_sequence")),
        now,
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
    if !SUPPORTED {
        return;
    }
    let Some(paired) = paired_now() else {
        log::info!("root channel: no server manages this computer");
        settle_server("");
        return;
    };
    if let Some(why) = left_now(&paired) {
        log::error!("root channel: takes no work of {}, {why}", paired.api);
        return;
    }
    if let Some(why) = unfit() {
        log::error!("root channel: takes no work, {why}");
        return;
    }
    settle_server(&paired.key_text);
    log::info!("root channel: takes work of {}", paired.api);
    let started = std::thread::Builder::new()
        .name("root-channel".to_owned())
        .spawn(move || service_loop(paired));
    if let Err(err) = started {
        log::error!("root channel: the thread did not start: {err}");
    }
}

#[tokio::main(flavor = "current_thread")]
async fn service_loop(paired: Paired) {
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
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = ASK.notified() => asked = true,
        }
        if let Some(why) = left_now(&paired) {
            end_for_another_server(why);
        }
        keep(&mut waiting, crate::fleet::take_results(&server));
        keep(&mut waiting, crate::response::take_results());
        let since = last.map_or(POLL, |at| at.elapsed());
        let now = asked || (!waiting.is_empty() && failed.is_empty());
        if since < GAP || !(now || since >= wait) {
            continue;
        }
        asked = false;
        last = Some(Instant::now());
        let results = pace.take(&mut waiting, 0, Instant::now());
        match ask_server(&paired, &results).await {
            Ok(work) => {
                pace.after(Outcome::Delivered, results, false, Instant::now());
                // The answer took its time: the administrator may have
                // moved the computer meanwhile
                if let Some(why) = left_now(&paired) {
                    end_for_another_server(why);
                }
                wait = POLL;
                failed.clear();
                CONTACT.lock().unwrap().answered();
                if LocalConfig::get_option(ANSWERED_OPTION) != paired.key_text {
                    LocalConfig::set_option(ANSWERED_OPTION.to_owned(), paired.key_text.clone());
                }
                let arrived = Instant::now();
                keep(&mut waiting, telemetry::process_commands_at(&work.commands, arrived, &paired.key_text));
            }
            Err(err) => {
                wait = RETRY;
                let err = err.to_string();
                if err == NO_CHANNEL {
                    CONTACT.lock().unwrap().known = false;
                }
                let outcome = if err == TOO_LARGE { Outcome::TooLarge } else { Outcome::Failed };
                let again = pace.after(outcome, results, false, Instant::now());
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
    Status {
        ready,
        capabilities: if ready { capabilities_of_service() } else { Vec::new() },
    }
}

fn capabilities_of_service() -> Vec<String> {
    vec![CAPABILITY.to_owned()]
}

/// In the app, before a heartbeat: asks the service how it is.
pub(crate) async fn refresh() {
    if !SUPPORTED || !crate::onboard::is_installed_companion() || crate::fleet::host_is_elevated() {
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
    if SUPPORTED {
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
    HEARD.lock().unwrap().hear(status, Instant::now());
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
            server_key_id: "k1".to_owned(),
            secret,
        };
        (q, public)
    }

    fn content(q: &Question) -> Value {
        json!({
            "root_channel": 1, "device_id": q.device_id, "key_fp": q.key_fp,
            "server_time": "2026-12-23T20:00:00.000Z",
            "commands": [
                {"id": 1, "command": "fleet.run", "args": {"run_id": 1, "type": "install", "script": "jq"}, "expires_at": "2026-12-23T20:10:00.000Z"},
                {"id": 2, "command": "fleet.run", "args": {"run_id": 2, "type": "script", "script": "id"}, "expires_at": "2026-12-23T20:10:00.000Z"},
                {"id": 3, "command": "fleet.run", "args": {"run_id": 3, "type": "restart"}, "expires_at": "2026-12-23T19:59:59.000Z"},
                {"id": 4, "command": "files.read", "args": {"path": "/etc/passwd"}, "expires_at": "2026-12-23T20:10:00.000Z"},
                {"id": 5, "command": "fleet.run", "args": {"run_id": 5, "type": "update"}},
            ],
        })
    }

    #[test]
    fn root_takes_its_own_unexpired_work_of_the_paired_server() {
        let server = Server::new();
        let (q, to) = question();
        let answer = server.seal(&q.device_id, "k1", &to, &content(&q)).to_string();
        let work = read_answer(&answer, &server.paired(), &q).unwrap();
        // Neither the script, the expired restart, the file nor the task
        // without an end
        assert_eq!(work.commands.iter().map(|c| c["id"].as_i64().unwrap()).collect::<Vec<_>>(), [1]);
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

        let mut heard = Heard { tried: None, status: None };
        let ready = Status { ready: true, capabilities: vec![CAPABILITY.to_owned()] };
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
            server: "desk.example:21116".to_owned(),
            key: STANDARD.encode([7u8; 32]),
            ..Default::default()
        };
        assert_eq!(Paired::from_file(&whole).unwrap().api, "https://desk.example");
        for broken in [
            InstallFile { companion: false, ..whole.clone() },
            InstallFile { key: String::new(), ..whole.clone() },
            InstallFile { key: STANDARD.encode([7u8; 31]), ..whole.clone() },
            InstallFile { server: String::new(), ..whole.clone() },
            InstallFile { api: "ftp://desk.example".to_owned(), ..whole.clone() },
        ] {
            assert!(Paired::from_file(&broken).is_none(), "{broken:?}");
        }
    }
}
