//! NeoDesk-specific HTTP helpers for the official desktop client.
//!
//! Branding sync (`/api/branding`), device enrollment (`/api/devices/register`),
//! and health/server-key probes. Base URL comes from configured `api-server`.

use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use hbb_common::{
    anyhow::anyhow,
    base64::{
        engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
        Engine as _,
    },
    bail, config,
    config::{keys, Config, LocalConfig},
    hybrid, kx2, log,
    sodiumoxide::{crypto::sign, randombytes::randombytes_into},
    ResultType,
};
use serde_json::Value;

use super::branding_answer::{
    self, BrandingIconPayload, BrandingLogoPayload, BrandingPayload, BrandingStep,
};
use super::poll::{self, Failed, Gate};
use super::sealed_calls::NoKey;
use super::{create_http_client_async_with_url, enrollment};
use crate::telemetry_hybrid::server_key_is_signed;

/// Product marker sent as `device_type` / `client_product` (legacy CDAP-safe).
pub const CLIENT_PRODUCT: &str = config::NEODESK_CLIENT_PRODUCT;

/// Generator SKU: full desktop client (outbound + inbound).
pub const PRODUCT_SKU_DESKTOP: &str = "neodesk-desktop";
/// Generator SKU: Support Agent (hard `conn-type: incoming`).
pub const PRODUCT_SKU_SUPPORT: &str = "neodesk-support";

pub const CONN_MODE_NORMAL: &str = "normal";
pub const CONN_MODE_INCOMING_ONLY: &str = "incoming-only";

const OPTION_BRANDING_SOURCE: &str = "branding-source";
const OPTION_BRANDING_REVISION: &str = "branding-revision";
const OPTION_BRANDING_ACCENT: &str = "branding-accent-color";
const OPTION_BRANDING_BACKGROUND: &str = "branding-background-color";
const OPTION_BRANDING_LOGO_PATH: &str = "branding-logo-path";
/// The hoster's square icon, a PNG that passed branding_icon.rs; empty
/// when the server sent none.
pub const OPTION_BRANDING_ICON_PATH: &str = "branding-icon-path";
const BRANDING_ICON_FILE_PREFIX: &str = "neodesk_branding_icon_server";
const OPTION_BRANDING_SYNCED_API: &str = "branding-synced-api";
/// The server's branding mode and its badge decision from the last answer
/// (branding_answer.rs); the windows read them for the badge.
const OPTION_BRANDING_MODE: &str = "branding-mode";
const OPTION_BRANDING_POWERED_BY: &str = "branding-powered-by";
const BRANDING_SOURCE_SERVER: &str = "server";
/// The server's limit for the logo, 512 kB (512,000 bytes).
const BRANDING_LOGO_MAX_BYTES: usize = 512_000;
/// The largest branding answer: the logo and the icon in it, as base64, and
/// the texts.
const BRANDING_ANSWER_MAX_BYTES: usize = 4_000_000;
const BRANDING_TIMEOUT: Duration = Duration::from_secs(120);
const BRANDING_LOGO_TIMEOUT: Duration = Duration::from_secs(30);
const BRANDING_POLL_INTERVAL: Duration = Duration::from_secs(60);
const TELEMETRY_KEY_POLL_INTERVAL: Duration = Duration::from_secs(3600);
const OPTION_ENROLLMENT_STATUS: &str = "neodesk-enrollment-status";
const OPTION_ENROLLMENT_LAST_ATTEMPT: &str = "neodesk-enrollment-last-attempt";

/// Applied SKU from bake-in (`conn-type: incoming` → Support Agent).
#[inline]
pub fn product_sku() -> &'static str {
    if crate::headless::ENABLED {
        crate::headless::PRODUCT_SKU
    } else if config::is_permanent_incoming_only() {
        PRODUCT_SKU_SUPPORT
    } else {
        PRODUCT_SKU_DESKTOP
    }
}

/// Applied connection mode from `HARD_SETTINGS` (not a server wish).
#[inline]
pub fn conn_mode() -> &'static str {
    match config::connection_mode() {
        "incoming-only" => CONN_MODE_INCOMING_ONLY,
        _ => CONN_MODE_NORMAL,
    }
}

pub fn connection_policy_fields() -> Value {
    // A change this device refused is what the server waits to hear about
    if let Some(refused) = crate::telemetry::refused_connection_mode() {
        return serde_json::json!({
            "effective_conn_mode": conn_mode(),
            "policy_revision": refused.revision,
            "policy_status": "rejected",
            "last_command_id": refused.command_id,
            "policy_error": refused.code,
        });
    }
    let mut out = serde_json::json!({
        "effective_conn_mode": conn_mode(),
        "policy_revision": LocalConfig::get_connection_mode_revision(),
        "policy_status": LocalConfig::get_connection_mode_status(),
    });
    let command_id = LocalConfig::get_connection_mode_command_id();
    if !command_id.is_empty() {
        out["last_command_id"] = Value::String(command_id);
    }
    let error = LocalConfig::get_connection_mode_error();
    if !error.is_empty() {
        out["policy_error"] = Value::String(error);
    }
    out
}

pub fn device_capabilities() -> Vec<String> {
    let mut capabilities: Vec<String> =
        app_capabilities().into_iter().map(str::to_owned).collect();
    // What the background service of a Mac does over its own channel
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    for capability in crate::root_channel::listed().capabilities {
        if !capabilities.contains(&capability) {
            capabilities.push(capability);
        }
    }
    capabilities
}

fn app_capabilities() -> Vec<&'static str> {
    let mut capabilities = vec![
        "remote_desktop",
        crate::kcp_stream::CAP_TUNNEL_OVER_UDP,
        "telemetry.metrics",
        "inventory.hardware",
        "telemetry.services",
        "telemetry.processes",
        "telemetry.events",
        "files.browse",
        "files.read",
        "file_transfer",
        "chat",
        "clipboard",
        "audio",
        "terminal",
        "service.control",
        "process.terminate",
        "restart",
        // Takes device passwords set in the console (nd_device_password.rs)
        "device_password_v1",
    ];
    if config::is_remote_connection_mode_controlled() {
        capabilities.push("connection-mode.remote-control");
    }
    // Has the switch for the idle time, which a policy may set
    if crate::idle_time::capable() {
        capabilities.push(crate::idle_time::CAPABILITY);
    }
    // Takes the wazuh_agent fleet task with all its actions and reports
    // its agent: a client with full rights on a system the job runs on
    // (docs/wazuh-agent-job.md)
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if crate::fleet::wazuh::capable() {
        capabilities.push(crate::fleet::wazuh::CAPABILITY);
        capabilities.push(crate::fleet::wazuh::ACTIONS_CAPABILITY);
        capabilities.push(crate::fleet::wazuh::TAKE_OVER_CAPABILITY);
    }
    // The device response actions it carries out (response/mod.rs)
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    capabilities.extend(crate::response::capabilities());
    // Takes "Update now": NeoDesk Headless where it updates itself
    #[cfg(any(target_os = "linux", windows))]
    capabilities.extend(crate::updater::headless::update_now_capability());
    // Incoming-only restricts the connection direction, not the features
    // available after an approved operator session.
    capabilities
}

/// Fields for register / sysinfo / heartbeat so the panel can show device details.
pub fn device_identity_fields() -> Value {
    let enrollment_status = LocalConfig::get_option(OPTION_ENROLLMENT_STATUS);
    let branding_revision = LocalConfig::get_option(OPTION_BRANDING_REVISION);
    let branding_source = LocalConfig::get_option(OPTION_BRANDING_SOURCE);
    let mut out = serde_json::json!({
        "product_sku": product_sku(),
        "conn_mode": conn_mode(),
        "app_name": crate::get_app_name(),
        "capabilities": device_capabilities(),
    });
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        let fleet = crate::fleet::device_identity();
        out["companion"] = serde_json::json!(fleet.companion);
        out["fleet_admin"] = serde_json::json!(fleet.admin);
        // The console says why it has no unattended access, password or tasks
        // here yet, and what helps. A server from before it reads `companion`
        // alone, and leaves the computer out of tasks as one that only joined
        if crate::onboard::waits_for_administrator() {
            out["waits_for_administrator"] = Value::Bool(true);
        }
    }
    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        target_os = "ios"
    )))]
    {
        out["companion"] = serde_json::json!(crate::onboard::is_installed_companion());
    }
    if config::is_remote_connection_mode_controlled() {
        if let Some(object) = connection_policy_fields().as_object() {
            for (key, value) in object {
                out[key] = value.clone();
            }
        }
    }
    if !enrollment_status.is_empty() {
        out["enrollment_status"] = Value::String(enrollment_status);
    }
    if !branding_revision.is_empty() {
        out["branding_revision"] = Value::String(branding_revision);
    }
    if !branding_source.is_empty() {
        out["branding_source"] = Value::String(branding_source);
    }
    // NeoDesk Headless names its shell account (A283)
    if let Some(Value::Object(shell)) = crate::headless::heartbeat_fields() {
        for (key, value) in shell {
            out[key] = value;
        }
    }
    out
}

/// Merge [`device_identity_fields`] into an existing JSON object.
pub fn merge_device_identity(target: &mut Value) {
    if let (Some(obj), Some(id)) = (target.as_object_mut(), device_identity_fields().as_object()) {
        for (k, v) in id {
            obj.insert(k.clone(), v.clone());
        }
    }
}

lazy_static::lazy_static! {
    static ref BRANDING_POLLS: Mutex<BrandingPolls> = Mutex::new(BrandingPolls::default());
    static ref BRANDING_FROM: Mutex<BrandingFrom> = Mutex::new(BrandingFrom::Any);
    /// The logo address that gave no answer the last time, to log it once.
    static ref BRANDING_LOGO_MISSED: Mutex<String> = Mutex::new(String::new());
    static ref TELEMETRY_SERVER_KEY: Mutex<Option<TelemetryServerKey>> = Mutex::new(None);
    /// When the server last said that the key is gone and it was fetched
    /// again ([`refetch_telemetry_key_if_gone`]).
    static ref TELEMETRY_KEY_GONE: Mutex<Option<Instant>> = Mutex::new(None);
    /// The API server that answered it has no telemetry key, and when.
    static ref TELEMETRY_KEY_ABSENT: Mutex<Option<(String, Instant)>> = Mutex::new(None);
}

/// The server's telemetry key: what heartbeats and API requests are sealed to.
#[derive(Clone, Debug, PartialEq)]
pub struct SealingKey {
    pub id: String,
    /// The X25519 key of format 1, base64 as the server signed it
    pub public_key: String,
    /// The key of format 2 (telemetry_hybrid.rs); None from an older server
    pub hybrid: Option<Vec<u8>>,
    /// The unsigned hint that the server seals the rule reads (#1297). It
    /// rides in the key answer, where whoever reads inside the TLS connection
    /// could strip it, so it may only make the app seal more (seal the first
    /// read): it never sets or clears the sticky mark, which comes from a
    /// verified signed answer ([`note_server_seals_rule_reads`]).
    pub seals_rule_reads_hint: bool,
}

/// The server's telemetry key as it was fetched.
struct TelemetryServerKey {
    key: SealingKey,
    /// The API address it came from
    from: String,
    fetched_at: Instant,
    fetched_on: SystemTime,
}

/// How often at most "your key is gone" makes the app fetch the key again.
/// The answer that says so is not sealed, so anyone on the way can send it.
const TELEMETRY_KEY_GONE_INTERVAL: Duration = Duration::from_secs(60);

/// How long "this server has no telemetry key" holds before asking again.
const TELEMETRY_KEY_ABSENT_INTERVAL: Duration = Duration::from_secs(600);

pub fn api_base() -> String {
    let api = crate::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    );
    api.trim_end_matches('/').to_owned()
}

/// GET `{api}/api/health` — returns Ok(json) when API is reachable.
#[allow(dead_code)]
pub async fn fetch_health() -> ResultType<Value> {
    let base = api_base();
    if base.is_empty() {
        bail!("NeoDesk API server is not configured");
    }
    let url = format!("{base}/api/health");
    let client = create_http_client_async_with_url(&url).await;
    let resp = client.get(&url).send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("health check failed: HTTP {status} {text}");
    }
    match serde_json::from_str(&text) {
        Ok(v) => Ok(v),
        Err(_) => Ok(Value::String(text)),
    }
}

/// GET `{api}/api/branding` — optional white-label payload from the panel.
/// With `conditional`, sends the stored revision as If-None-Match; a 304
/// then comes back as an answer with only that revision.
async fn fetch_branding(base: &str, conditional: bool) -> ResultType<Value> {
    if base.is_empty() {
        bail!("NeoDesk API server is not configured");
    }
    let url = format!("{base}/api/branding");
    let client = create_http_client_async_with_url(&url).await;
    let revision = LocalConfig::get_option(OPTION_BRANDING_REVISION);
    let mut request = client.get(&url).timeout(BRANDING_TIMEOUT);
    if conditional && !revision.is_empty() && revision != "0" {
        request = request.header(reqwest::header::IF_NONE_MATCH, format!("\"{revision}\""));
    }
    let resp = request.send().await?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(serde_json::json!({ "revision": revision }));
    }
    if !status.is_success() {
        bail!("branding fetch failed: HTTP {status}");
    }
    let Some(body) = super::body_up_to(resp, BRANDING_ANSWER_MAX_BYTES).await? else {
        bail!("branding fetch failed: the answer is too large");
    };
    Ok(serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// GET `{api}/api/server-key` — public key helpers for Network auto-fill UX.
#[allow(dead_code)]
pub async fn fetch_server_key() -> ResultType<String> {
    let base = api_base();
    if base.is_empty() {
        bail!("NeoDesk API server is not configured");
    }
    let url = format!("{base}/api/server-key");
    let client = create_http_client_async_with_url(&url).await;
    let resp = client.get(&url).send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("server-key fetch failed: HTTP {status}");
    }
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        if let Some(k) = v.get("key").and_then(|x| x.as_str()) {
            return Ok(k.to_owned());
        }
    }
    Ok(text.trim().to_owned())
}

/// Whether the telemetry key fetched from `from` that long ago still holds
/// for the API at `base`: only the same server's, and only for a while. The
/// server answers a heartbeat sealed to another key as if it were fine, so
/// a device that moved to another server (or a server that was set up
/// again) must not keep sealing to the old one.
/// `hybrid` says whether it is one of format 2: at minimum 2 no other is
/// used, also when the minimum rose after it was fetched.
fn cached_key_usable(from: &str, base: &str, age: Duration, hybrid: bool) -> bool {
    from == base && age < TELEMETRY_KEY_POLL_INTERVAL && (hybrid || !only_hybrid_keys())
}

/// Whether this server signs the answers a computer acts on
/// (docs/signed-answers.md): it has shown a hybrid key, within the day or by
/// its minimum. The signed answers ship in the same server release as the
/// hybrid key, so a server that has shown one must sign; an answer it leaves
/// unsigned is then ignored.
pub(crate) fn server_signs_answers() -> bool {
    let now = hbb_common::get_time() / 1000;
    let server_key = Config::get_option(keys::OPTION_KEY);
    only_hybrid_keys()
        || had_signed_key(&LocalConfig::get_option(TELEMETRY_KEY_HYBRID), &server_key, now)
        // The process that fetches may not be the one that seals heartbeats
        // (the root service on Linux and macOS fetches the resource rules). So
        // it learns the server signs from a signed answer of its own and
        // remembers it, and asks for a signature from then on.
        || had_signed_key(&LocalConfig::get_option(RULES_SIGNED), &server_key, now)
}

/// Remembers that this server signed an answer, so the next unsigned one is
/// ignored. Kept per server key, for a day like the hybrid mark.
pub(crate) fn note_server_signs_answers() {
    let server_key = Config::get_option(keys::OPTION_KEY);
    if server_key.is_empty() {
        return;
    }
    let now = hbb_common::get_time() / 1000;
    let noted = format!("{server_key} {now}");
    if LocalConfig::get_option(RULES_SIGNED) != noted {
        LocalConfig::set_option(RULES_SIGNED.to_owned(), noted);
    }
}

/// Whether the server's minimum says that every request to it is sealed in
/// format 2.
pub(crate) fn only_hybrid_keys() -> bool {
    crate::kx_minimum::minimum() >= kx2::VERSION
}

/// Whether this server seals the rule reads and their reports (#1297), so the
/// app sends them in an envelope and never in the clear: its minimum says so,
/// or it said so within the day inside a signature this app verified
/// ([`note_server_seals_rule_reads`]). Kept per server key, so a move to
/// another server starts afresh. Once true, a rule read with no key to seal
/// with waits with the last rules in force; it never falls back to an
/// unsealed read or to no rules.
pub(crate) fn server_seals_rule_reads() -> bool {
    let now = hbb_common::get_time() / 1000;
    let server_key = Config::get_option(keys::OPTION_KEY);
    only_hybrid_keys() || had_signed_key(&LocalConfig::get_option(RULES_SEALED), &server_key, now)
}

/// Remembers that this server seals the rule reads, learned from a verified
/// answer whose body carried "seals_rule_reads". Kept per server key for a
/// day, like the hybrid mark; after that, with no fresh word, the app finds
/// its way back to an unsealed read of a server set back to an older version.
pub(crate) fn note_server_seals_rule_reads() {
    let server_key = Config::get_option(keys::OPTION_KEY);
    if server_key.is_empty() {
        return;
    }
    let now = hbb_common::get_time() / 1000;
    let noted = format!("{server_key} {now}");
    if LocalConfig::get_option(RULES_SEALED) != noted {
        LocalConfig::set_option(RULES_SEALED.to_owned(), noted);
    }
}

/// Remembers that this server seals the rule reads when the verified body of a
/// rule answer carries `"seals_rule_reads": true`. The body is verified either
/// by the answer's signature ([`super::signed_answer::trusted`]) or by the
/// seal that opened it, so acting on the word rests on the server's key. An
/// older server leaves the word out and the mark is not set.
pub(crate) fn note_if_body_seals_rule_reads(body: &[u8]) {
    if body_seals_rule_reads(body) {
        note_server_seals_rule_reads();
    }
}

/// Whether a rule answer's body carries `"seals_rule_reads": true`.
fn body_seals_rule_reads(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("seals_rule_reads").and_then(Value::as_bool))
        == Some(true)
}

/// How old the key is: the longer of what the two clocks say. `Instant`
/// stands still while the computer sleeps on Linux and macOS, so a laptop
/// would wake with a key the server replaced long ago; the wall clock can be
/// set back.
fn key_age(running: Duration, on_the_wall: Option<Duration>) -> Duration {
    on_the_wall.map_or(running, |wall| wall.max(running))
}

/// The server whose signature a telemetry key last had and when, as
/// "<server key> <unix seconds>" in the local config, so it outlasts a
/// restart.
const TELEMETRY_KEY_SIGNED: &str = "neodesk-telemetry-key-signed";

/// The same for a key of format 2 (telemetry_hybrid.rs).
const TELEMETRY_KEY_HYBRID: &str = "neodesk-telemetry-key-hybrid";

/// The server last signed a rule or caller answer this app saw, as
/// "<server key> <unix seconds>", so the fetching process asks for a
/// signature even when it is not the one that seals heartbeats (#731).
const RULES_SIGNED: &str = "neodesk-rules-signed";

/// The server last said, inside a signature this app verified, that it seals
/// the rule reads (the body's "seals_rule_reads", #1297), as
/// "<server key> <unix seconds>". Kept per server key, for a day like the
/// hybrid mark, so once this app knows a server seals these it holds its
/// rule reads for the seal and never sends them unsealed. Learned only from
/// a verified answer: the key answer's hint is unsigned and sets nothing.
const RULES_SEALED: &str = "neodesk-rules-sealed";

/// How long after a signed key an answer without one is taken for an error.
const TELEMETRY_KEY_SIGNED_FOR: i64 = 24 * 3600;

/// The error when the server 404s the telemetry key while this app remembers a
/// signed key from it. It is the server reached, not an unreachable one, so
/// [`super::sealed_rule`] keeps a rule in force on it (#1297); the two places
/// and the test share this text, since a reworded one would quietly bring the
/// fifteen-minute lapse back.
pub(crate) const ANSWERED_WITHOUT_KEY: &str =
    "the API server answered without its telemetry key";

/// Whether `noted` ([`TELEMETRY_KEY_SIGNED`]) says that `server_key` signed a
/// telemetry key within the last day. A time ahead of the clock counts as
/// none: the clock was set back.
pub(crate) fn had_signed_key(noted: &str, server_key: &str, now: i64) -> bool {
    noted
        .split_once(' ')
        .filter(|(key, _)| !server_key.is_empty() && *key == server_key)
        .and_then(|(_, at)| at.parse::<i64>().ok())
        .map_or(false, |at| (0..TELEMETRY_KEY_SIGNED_FOR).contains(&(now - at)))
}

/// Whether the answer to a sealed heartbeat or request says that the server
/// no longer has the key it was sealed to.
fn says_key_is_gone(answer: &str) -> bool {
    serde_json::from_str::<Value>(answer).map_or(false, |value| {
        value.get("telemetry_key_unknown") == Some(&Value::Bool(true))
    })
}

/// Whether to act on "your key is gone" now, when it last was `since` ago.
fn may_refetch_key(since: Option<Duration>) -> bool {
    since.map_or(true, |since| since >= TELEMETRY_KEY_GONE_INTERVAL)
}

/// Forgets the telemetry key when the server's answer says that it is gone, so
/// the next sealed call fetches the current one. Returns whether it did, at
/// most once a minute. The fetched key is checked against the server's key, so
/// a made-up answer costs one request.
pub(crate) fn refetch_telemetry_key_if_gone(answer: &str) -> bool {
    says_key_is_gone(answer) && refetch_telemetry_key("the server renewed its telemetry key")
}

/// Forgets the telemetry key, so the next sealed call fetches it. Returns
/// whether it did, at most once a minute.
pub(crate) fn refetch_telemetry_key(why: &str) -> bool {
    let mut last = TELEMETRY_KEY_GONE.lock().unwrap();
    if !may_refetch_key(last.map(|at| at.elapsed())) {
        return false;
    }
    *last = Some(Instant::now());
    log::info!("{why}, fetching the key again");
    forget_telemetry_server_key();
    true
}

/// Forgets the server's telemetry key: the next heartbeat fetches it again.
/// A join hands the device a new token, often from another server.
pub fn forget_telemetry_server_key() {
    *TELEMETRY_SERVER_KEY.lock().unwrap() = None;
    *TELEMETRY_KEY_ABSENT.lock().unwrap() = None;
}

/// For tests: the server at `api` has this key.
#[cfg(test)]
pub(crate) fn test_sealing_key(api: &str, key: &SealingKey) {
    *TELEMETRY_SERVER_KEY.lock().unwrap() = Some(TelemetryServerKey {
        key: key.clone(),
        from: api.to_owned(),
        fetched_at: Instant::now(),
        fetched_on: SystemTime::now(),
    });
}

/// GET `{api}/api/telemetry/key` — public X25519 key used for HTTP payload
/// protection. The key is cached briefly so heartbeat does not add a request
/// for every sample.
pub async fn fetch_telemetry_server_key() -> ResultType<SealingKey> {
    match telemetry_server_key().await? {
        Some(key) => Ok(key),
        None => bail!("the API server has no NeoDesk telemetry key"),
    }
}

/// Whether the answer to the telemetry key request says the API server has
/// no such key: a server that is not a NeoDesk server (RustDesk Server Pro)
/// answers 404.
pub(crate) fn answers_no_telemetry_key(status: u16) -> bool {
    status == 404
}

/// The telemetry key of the API server, None when the server has none
/// ([`answers_no_telemetry_key`]). Requests to such a server go unsealed, so
/// at minimum 2, and within a day of a signed key, that answer is an error.
/// The request falls back to the ID server's TCP proxy like the other API
/// calls; the key's signature is checked against the configured server key.
pub async fn telemetry_server_key() -> ResultType<Option<SealingKey>> {
    let base = api_base();
    {
        let cache = TELEMETRY_SERVER_KEY.lock().unwrap();
        if let Some(cached) = cache.as_ref() {
            let age = key_age(cached.fetched_at.elapsed(), cached.fetched_on.elapsed().ok());
            if cached_key_usable(&cached.from, &base, age, cached.key.hybrid.is_some()) {
                return Ok(Some(cached.key.clone()));
            }
        }
    }

    if base.is_empty() {
        bail!("NeoDesk API server is not configured");
    }
    {
        let absent = TELEMETRY_KEY_ABSENT.lock().unwrap();
        if let Some((absent_base, asked_at)) = absent.as_ref() {
            if *absent_base == base
                && asked_at.elapsed() < TELEMETRY_KEY_ABSENT_INTERVAL
                && !only_hybrid_keys()
            {
                return Ok(None);
            }
        }
    }
    // The server signs its hybrid key over this, so an answer from earlier
    // can't be given out again. An older server ignores it
    let mut nonce = [0u8; 32];
    randombytes_into(&mut nonce);
    let url = format!("{base}/api/telemetry/key?nonce={}", URL_SAFE_NO_PAD.encode(nonce));
    let (status, text) = crate::common::plain_api_get(&url).await?;
    let server_key = Config::get_option(keys::OPTION_KEY);
    let now = hbb_common::get_time() / 1000;
    if answers_no_telemetry_key(status) {
        // The configured server has one, or had one within the day: something
        // is wrong with it or on the way, and the next call asks again
        if only_hybrid_keys()
            || had_signed_key(&LocalConfig::get_option(TELEMETRY_KEY_SIGNED), &server_key, now)
        {
            bail!("{ANSWERED_WITHOUT_KEY}: HTTP {status}");
        }
        *TELEMETRY_KEY_ABSENT.lock().unwrap() = Some((base, Instant::now()));
        return Ok(None);
    }
    if status == 429 {
        return Err(NoKey::Busy.into());
    }
    if !(200..300).contains(&status) {
        bail!("telemetry key fetch failed: HTTP {status}");
    }
    if server_key.is_empty() {
        return Err(NoKey::Refused("NeoDesk server key is not configured".to_owned()).into());
    }
    let signing_key = STANDARD
        .decode(&server_key)
        .ok()
        .and_then(|bytes| sign::PublicKey::from_slice(&bytes))
        .ok_or_else(|| NoKey::Refused("invalid NeoDesk server key".to_owned()))?;
    // A server that knows format 2 shows it at least once a day, and at
    // minimum 2 nothing less is taken at all
    let lesser = !had_signed_key(&LocalConfig::get_option(TELEMETRY_KEY_HYBRID), &server_key, now)
        && !only_hybrid_keys();
    // Something that isn't JSON comes from a sign-in page of the network or a
    // proxy, and says nothing about the key
    let key = read_key_answer(&serde_json::from_str(&text)?, &nonce, &signing_key, lesser)
        .map_err(|err| NoKey::Refused(err.to_string()))?;
    let noted = format!("{server_key} {now}");
    if key.hybrid.is_some() {
        LocalConfig::set_option(TELEMETRY_KEY_HYBRID.to_owned(), noted.clone());
    }
    LocalConfig::set_option(TELEMETRY_KEY_SIGNED.to_owned(), noted);
    let mut cache = TELEMETRY_SERVER_KEY.lock().unwrap();
    *cache = Some(TelemetryServerKey {
        key: key.clone(),
        from: base.clone(),
        fetched_at: Instant::now(),
        fetched_on: SystemTime::now(),
    });
    LocalConfig::set_option(
        "neodesk-telemetry-server-key-id".to_owned(),
        key.id.clone(),
    );
    Ok(Some(key))
}

/// Checks that the server at `api` has the key `server_key`: it answers over
/// HTTPS, with a certificate that is valid for its name, with something signed
/// by it. For an administrator who is asked to allow the server
/// (server_rights.rs).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn check_server_key(api: &str, server_key: &str) -> ResultType<()> {
    let mut nonce = [0u8; 32];
    randombytes_into(&mut nonce);
    let url = format!("{api}/api/telemetry/key?nonce={}", URL_SAFE_NO_PAD.encode(nonce));
    let answer = super::create_http_client_async_with_url_strict(&url)
        .await?
        .get(&url)
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let signing_key = STANDARD
        .decode(server_key)
        .ok()
        .and_then(|bytes| sign::PublicKey::from_slice(&bytes))
        .ok_or_else(|| anyhow!("invalid NeoDesk server key"))?;
    read_key_answer(&serde_json::from_str(&answer)?, &nonce, &signing_key, true).map(|_| ())
}

/// The key in the server's answer to a request with `nonce`, with its
/// signatures checked against the server key of the settings.
///
/// Bit 255 of the X25519 key says that a hybrid key belongs to it. X25519
/// ignores the bit, and the first signature covers it, so an answer with the
/// hybrid key taken out is refused and not taken for one of an older server.
/// An answer without the bit is one, and refused too unless `lesser` is set.
pub(crate) fn read_key_answer(
    answer: &Value,
    nonce: &[u8],
    signing_key: &sign::PublicKey,
    lesser: bool,
) -> ResultType<SealingKey> {
    let field = |name: &str| {
        answer
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("telemetry key answer without {name}"))
    };
    let (id, public_key) = (field("key_id")?, field("public_key")?);
    let signed = STANDARD.decode(field("signature")?)?;
    let verified =
        sign::verify(&signed, signing_key).map_err(|_| anyhow!("telemetry key signature mismatch"))?;
    if verified != format!("1|{id}|{public_key}").as_bytes() {
        bail!("telemetry key identity mismatch");
    }
    let x25519 = STANDARD.decode(public_key)?;
    let marked = x25519.get(31).map_or(false, |last| last & 0x80 != 0);
    let hybrid = if marked || answer.get("kem_signature").is_some() {
        let (hybrid, signature) =
            (STANDARD.decode(field("kem_public_key")?)?, STANDARD.decode(field("kem_signature")?)?);
        if hybrid.len() != hybrid::PUBLIC_KEY_SIZE
            || !server_key_is_signed(&signature, nonce, &x25519, &hybrid, signing_key)
        {
            bail!("the server's hybrid key is not signed for this request");
        }
        Some(hybrid)
    } else if lesser {
        None
    } else {
        bail!("the server answered without its hybrid key");
    };
    Ok(SealingKey {
        id: id.to_owned(),
        public_key: public_key.to_owned(),
        hybrid,
        // Unsigned, so only an early hint (see the field's doc).
        seals_rule_reads_hint: answer.get("seals_rule_reads").and_then(Value::as_bool)
            == Some(true),
    })
}

/// Log a one-line identity banner at startup (no network).
pub fn log_client_identity() {
    log::info!(
        "NeoDesk official client product={} sku={} conn_mode={} app={}",
        CLIENT_PRODUCT,
        product_sku(),
        conn_mode(),
        crate::get_app_name()
    );
}

lazy_static::lazy_static! {
    static ref LAST_ENROLLMENT_POLL: Mutex<Option<Instant>> = Mutex::new(None);
    /// Since when this process has waited for the device's approval.
    static ref WAITING_SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    /// What this (service) process's last register came to, so `--enroll`
    /// can ask for it over the IPC and report it (#1565). In memory only, so
    /// it is naturally empty until the service's first register of this run.
    static ref LAST_ENROLL_OUTCOME: Mutex<Option<EnrollOutcome>> = Mutex::new(None);
}

/// Makes the next sync tick ask for the enrollment, unless the device is
/// approved already: the signal server took the device's key, so it was
/// approved and its token is ready.
/// Whether the server approved this device the last time it answered.
pub(crate) fn enrollment_approved() -> bool {
    LocalConfig::get_option(OPTION_ENROLLMENT_STATUS) == "approved"
}

/// Whether the configured server approved this device: the status can still
/// be the former server's right after a move, the token is the server's own.
pub(crate) fn approved_here(device_id: &str) -> bool {
    enrollment_approved() && enrollment::StoredToken::load().usable_for(device_id, &api_base()).is_some()
}

fn enrollment_due_now() {
    if LocalConfig::get_option(OPTION_ENROLLMENT_STATUS) != "approved" {
        *LAST_ENROLLMENT_POLL.lock().unwrap() = None;
    }
}

/// Stores the status and device token from an enrollment answer for the
/// device id and API base the request went to. A "rejected" answer clears the
/// token.
pub(crate) fn record_enrollment_answer(
    status: &str,
    token: Option<&str>,
    device_id: &str,
    api: &str,
) {
    if status.is_empty() {
        return;
    }
    if LocalConfig::get_option(OPTION_ENROLLMENT_STATUS) != status {
        log::info!("NeoDesk enrollment status={status}");
        // Approved: the signal server takes the key now, no need to wait
        // for the register retry
        #[cfg(not(target_os = "ios"))]
        if status == "approved" {
            crate::rendezvous_mediator::register_now();
        }
    }
    LocalConfig::set_option(OPTION_ENROLLMENT_STATUS.to_owned(), status.to_owned());
    LocalConfig::set_option(
        OPTION_ENROLLMENT_LAST_ATTEMPT.to_owned(),
        format!("{}", hbb_common::get_time()),
    );
    match enrollment::token_change(status, token) {
        enrollment::TokenChange::Keep => {}
        enrollment::TokenChange::Replace(token) => {
            enrollment::store_token(&token, device_id, api);
            forget_telemetry_server_key();
            // Its policy is read at once
            *POLICY_GATE.lock().unwrap() = Gate::default();
            log::info!("NeoDesk device token stored");
        }
        enrollment::TokenChange::Clear => enrollment::clear_token(),
    }
    if status != "rejected" {
        note_enrollment_standing(status, "", device_id);
    }
}

/// The server answered a heartbeat that it has no device under this ID (it
/// was deleted in the console): an approved device asks its registration's
/// status at the next sync tick instead of at its next token check, so Home
/// shows the code to add it again within seconds.
pub(crate) fn note_server_lacks_device() {
    if enrollment_approved() {
        *LAST_ENROLLMENT_POLL.lock().unwrap() = None;
    }
}

/// Where the standing is kept: the config, where the status line of the UI
/// reads it, or a test's store.
trait StandingStore {
    fn get(&self) -> String;
    fn set(&self, standing: String);
}

struct ConfigStanding;

impl StandingStore for ConfigStanding {
    fn get(&self) -> String {
        Config::get_option(enrollment::OPTION_STANDING)
    }
    fn set(&self, standing: String) {
        Config::set_option(enrollment::OPTION_STANDING.to_owned(), standing);
    }
}

/// One change of the standing at a time.
static STANDING_TURN: Mutex<()> = Mutex::new(());

/// Changes what the server said about this device with `change`, which
/// gets the stored standing and returns the new one. The heartbeat's thread
/// (the enrollment, a heartbeat's error) and the signal connection's (the
/// answer to the key) both change it: without turns, one wrote its change
/// over the other's, and a Companion approved by its token kept "signal
/// pending" after the signal server had taken its key (neodeskapp/neodesk#853).
fn change_standing(change: impl FnOnce(&str) -> String) {
    change_standing_in(&ConfigStanding, change)
}

fn change_standing_in(store: &impl StandingStore, change: impl FnOnce(&str) -> String) {
    let _turn = STANDING_TURN.lock().unwrap_or_else(|e| e.into_inner());
    let stored = store.get();
    let next = change(&stored);
    if next != stored {
        store.set(next);
    }
}

fn note_enrollment_standing(status: &str, message: &str, device_id: &str) {
    let server = Config::get_option("api-server");
    change_standing(|stored| {
        enrollment::Standing::after_enrollment(stored, status, message, (device_id, &server))
    });
}

/// Notes the `error` of a heartbeat answer (BANNED for a banned device).
pub(crate) fn note_heartbeat_error(error: Option<&str>) {
    change_standing(|stored| enrollment::Standing::after_heartbeat(stored, error));
}

/// Notes the signal server's answer to this device's key (RegisterPk): not
/// approved yet, refused, or taken.
pub(crate) fn note_register_pk_answer(
    result: Option<hbb_common::rendezvous_proto::register_pk_response::Result>,
) {
    use hbb_common::rendezvous_proto::register_pk_response::Result as Answer;
    let answer = match result {
        Some(Answer::OK) => {
            enrollment_due_now();
            "ok"
        }
        Some(Answer::NOT_DEPLOYED) => "not_deployed",
        Some(Answer::NOT_SUPPORT) => "refused",
        _ => return,
    };
    change_standing(|stored| enrollment::Standing::after_register_pk(stored, answer));
}

/// The log line of a rejected enrollment answer, with the server's error
/// code and message (for example `id_taken`, A280); None for any other
/// answer.
pub(crate) fn rejection_log_line(answer: &Value) -> Option<String> {
    if enrollment::answer_status(answer) != "rejected" {
        return None;
    }
    let text = |key: &str| answer.get(key).and_then(Value::as_str).unwrap_or("").trim();
    Some(format!(
        "NeoDesk enrollment rejected: error={}, message={}",
        if text("error").is_empty() { "none" } else { text("error") },
        text("message")
    ))
}

/// The log line of an enrollment answer that is not JSON (a proxy's page,
/// a plain `403 public_key does not match ...`): the status and the body,
/// trimmed to 200 characters. None for a JSON answer, which the rest reads.
pub(crate) fn plain_answer_log_line(status: u16, body: &str) -> Option<String> {
    if serde_json::from_str::<Value>(body).map_or(false, |v| v.is_object()) {
        return None;
    }
    let body: String = body.trim().chars().take(200).collect();
    Some(format!("NeoDesk enrollment answer HTTP {status}: {body}"))
}

/// Logs an enrollment answer that is not JSON, once for each status and
/// body.
fn log_plain_answer(status: u16, body: &str) {
    static LAST: Mutex<String> = Mutex::new(String::new());
    if let Some(line) = plain_answer_log_line(status, body) {
        let mut last = LAST.lock().unwrap();
        if *last != line {
            log::warn!("{line}");
            *last = line;
        }
    }
}

/// Logs a rejected enrollment once for each error and message.
fn log_rejection(answer: &Value) {
    static LAST: Mutex<String> = Mutex::new(String::new());
    if let Some(line) = rejection_log_line(answer) {
        let mut last = LAST.lock().unwrap();
        if *last != line {
            log::warn!("{line}");
            *last = line;
        }
    }
}

/// The server's message of a rejected enrollment answer.
fn note_rejection(answer: &Value) {
    if enrollment::answer_status(answer) == "rejected" {
        let message = answer.get("message").and_then(Value::as_str).unwrap_or("");
        note_enrollment_standing("rejected", message, "");
    }
}

/// POST `{api}/api/devices/register` for NeoDesk desktop / Support (incoming-only).
///
/// Uses `device_type: neodesk-desktop` so the server does **not** apply the
/// legacy CDAP Support Agent proof path. Managed mode → pending queue; open → approved.
/// Requests carry the device key proof and, when one is stored for this device
/// and server, the device token (see [`enrollment`]). Once the device is
/// approved and holds a token, only a status check runs every 10 minutes, so a
/// token the console issues later reaches the device.
pub async fn sync_device_enrollment() {
    let base = api_base();
    if base.is_empty() || crate::is_public(&base) {
        return;
    }
    // A quick support device is admitted for its session only.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::onboard::is_quick_support() {
        return;
    }

    let device_id = Config::get_id();
    if device_id.is_empty() {
        return;
    }
    let status = LocalConfig::get_option(OPTION_ENROLLMENT_STATUS);
    let stored_token = enrollment::StoredToken::load();
    let token = stored_token.usable_for(&device_id, &base);

    let step = {
        let mut last = LAST_ENROLLMENT_POLL.lock().unwrap();
        let waiting = {
            let mut since = WAITING_SINCE.lock().unwrap();
            if status == "approved" && token.is_some() {
                *since = None;
                Duration::ZERO
            } else {
                since.get_or_insert_with(Instant::now).elapsed()
            }
        };
        let step = enrollment::next_enrollment_step(
            &status,
            token.is_some(),
            last.map(|t| t.elapsed()),
            waiting,
        );
        if step != enrollment::EnrollmentStep::Wait {
            *last = Some(Instant::now());
        }
        step
    };
    match step {
        enrollment::EnrollmentStep::Wait => return,
        enrollment::EnrollmentStep::CheckToken => {
            // The device is approved and holds a token: it is enrolled. Record
            // that so a re-run of `--enroll` on an enrolled computer reads a
            // real outcome and does not time out (#1565). The status check may
            // refine it (a server that since rejected the device).
            *LAST_ENROLL_OUTCOME.lock().unwrap() = Some(EnrollOutcome::Admitted);
            let client = create_http_client_async_with_url(&base).await;
            check_enrollment_status(&client, &base, &device_id).await;
            return;
        }
        enrollment::EnrollmentStep::Register => {}
    }

    let (outcome, value, had_install_fields) = register_once(&base, &device_id, token).await;
    *LAST_ENROLL_OUTCOME.lock().unwrap() = Some(outcome.clone());
    if !outcome.has_server_answer() {
        // A send failure (untrusted certificate or unreachable) or an
        // unexpected HTTP status; already logged in register_once. The device
        // stays as it was and the loop tries again later.
        return;
    }

    let enroll_status = enrollment::answer_status(&value).to_owned();
    // The server saw the token or the admission: it binds them to this
    // computer or refused them, so they leave the install-time file. Use the
    // fields register_once read before the request, not a fresh read.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if had_install_fields {
        crate::onboard::companion::enrollment_answered(
            &enroll_status,
            value.get("error").and_then(Value::as_str).unwrap_or(""),
        );
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let _ = had_install_fields;
    log_rejection(&value);
    record_enrollment_answer(
        &enroll_status,
        enrollment::answer_token(&value),
        &device_id,
        &base,
    );
    note_rejection(&value);

    // Poll status when pending
    if enroll_status == "pending" {
        let client = create_http_client_async_with_url(&base).await;
        check_enrollment_status(&client, &base, &device_id).await;
    }
}

/// How far an enrolment register got, so `--enroll` can tell the operator in
/// one plain sentence and exit with the right code (#1565). The sync loop uses
/// it only to tell a real answer from a failure it should retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrollOutcome {
    /// The server admitted the computer.
    Admitted,
    /// The server took the registration; an administrator has to approve it.
    Pending,
    /// The server refused the enrolment token (wrong, expired, or bound to
    /// another computer).
    TokenRejected(String),
    /// Another computer already waits under this ID; an administrator decides.
    IdTaken(String),
    /// The server's TLS certificate is not trusted on this computer.
    UntrustedCert(String),
    /// The server could not be reached at all.
    Unreachable(String),
    /// The server answered with an unexpected HTTP status.
    ServerError(u16),
    /// There was nothing to register (no server set, or a quick-support device).
    Nothing,
}

impl EnrollOutcome {
    /// Whether the server answered the register (so the body is worth reading),
    /// as opposed to the request never arriving or being turned away early.
    fn has_server_answer(&self) -> bool {
        matches!(
            self,
            EnrollOutcome::Admitted
                | EnrollOutcome::Pending
                | EnrollOutcome::TokenRejected(_)
                | EnrollOutcome::IdTaken(_)
        )
    }
}

/// Classifies a send failure: an untrusted certificate (the common cause when
/// a server sits behind a reverse proxy with a private CA) versus the server
/// being unreachable. Reads the whole error chain, since reqwest wraps the TLS
/// error below its own.
fn send_error_outcome(err: &reqwest::Error) -> EnrollOutcome {
    let mut detail = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(inner) = source {
        detail.push_str(": ");
        detail.push_str(&inner.to_string());
        source = inner.source();
    }
    classify_send_detail(&detail)
}

/// The outcome for a send failure, told apart by its (whole-chain) message: a
/// certificate problem versus the server being unreachable.
fn classify_send_detail(detail: &str) -> EnrollOutcome {
    let low = detail.to_lowercase();
    let certificate = [
        "certificate",
        "self-signed",
        "self signed",
        "unknownissuer",
        "unable to get local issuer",
        "cert verify",
        "verify failed",
    ]
    .iter()
    .any(|needle| low.contains(needle));
    if certificate {
        EnrollOutcome::UntrustedCert(detail.to_owned())
    } else {
        EnrollOutcome::Unreachable(detail.to_owned())
    }
}

/// Classifies the server's answer to a register by its HTTP status and body.
fn register_answer_outcome(status: u16, value: &Value) -> EnrollOutcome {
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    match status {
        409 => EnrollOutcome::IdTaken(message),
        403 => EnrollOutcome::TokenRejected(message),
        s if !(200..300).contains(&s) => EnrollOutcome::ServerError(s),
        _ => match enrollment::answer_status(value) {
            "approved" => EnrollOutcome::Admitted,
            "rejected" => EnrollOutcome::TokenRejected(message),
            _ => EnrollOutcome::Pending,
        },
    }
}

/// Builds and sends one register, returning the outcome and the parsed answer
/// (null when the request never reached the server). Shared by the sync loop
/// and `--enroll`, so both carry the same body and read the same reply.
async fn register_once(
    base: &str,
    device_id: &str,
    token: Option<&str>,
) -> (EnrollOutcome, Value, bool) {
    let device_uuid = String::from_utf8_lossy(&hbb_common::get_uuid()).into_owned();

    let mut body = serde_json::json!({
        "device_id": device_id,
        "uuid": device_uuid,
        "hostname": crate::hostname(),
        "platform": std::env::consts::OS,
        "version": crate::VERSION,
        // Keep legacy device_type so the server does not take the old CDAP proof path.
        "device_type": CLIENT_PRODUCT,
        "tags": if config::is_permanent_incoming_only() {
            "neodesk-support,incoming-only"
        } else if config::is_incoming_only() {
            "neodesk-desktop,incoming-only"
        } else {
            "neodesk-desktop"
        },
    });
    if let Some(public_key) = enrollment::public_key_b64() {
        body["public_key"] = Value::String(public_key);
    }
    merge_device_identity(&mut body);
    // The installed Companion's or enrolled Headless's token, group or
    // admission from its install-time file (onboard/companion.rs). Read once,
    // before the request, and returned so the answer is read against the
    // fields the server actually saw even if the file changes meanwhile.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let had_install_fields = {
        let fields = crate::onboard::companion::enrollment_fields();
        let had = !fields.is_empty();
        add_enrollment_fields(&mut body, &fields);
        had
    };
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let had_install_fields = false;

    let body = fit_registration(body);
    let url = format!("{base}/api/devices/register");
    let client = create_http_client_async_with_url(&url).await;
    let request = enrollment::sign_request(client.post(&url).json(&body), "POST", &url, device_id, token);
    let resp = match request.send().await {
        Ok(r) => r,
        Err(err) => {
            // The register is a direct HTTPS call to the API address; an
            // untrusted certificate or an unreachable server stops it here.
            // Logged at warning so the failure shows in the app log, not only
            // at debug (#1565).
            log::warn!("enrollment register to {url} failed: {err}");
            return (send_error_outcome(&err), Value::Null, had_install_fields);
        }
    };
    let status_code = resp.status();
    let text = resp.text().await.unwrap_or_default();
    log_plain_answer(status_code.as_u16(), &text);
    note_registration_size(status_code.as_u16() == 413, body.to_string().len(), &url);
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let outcome = register_answer_outcome(status_code.as_u16(), &value);
    if !outcome.has_server_answer() {
        log::debug!("enrollment register HTTP {status_code}");
    }
    (outcome, value, had_install_fields)
}

/// The kind tag and detail of an outcome, for the IPC and back.
fn outcome_kind(outcome: &EnrollOutcome) -> (&'static str, String) {
    match outcome {
        EnrollOutcome::Admitted => ("admitted", String::new()),
        EnrollOutcome::Pending => ("pending", String::new()),
        EnrollOutcome::Nothing => ("nothing", String::new()),
        EnrollOutcome::TokenRejected(reason) => ("token_rejected", reason.clone()),
        EnrollOutcome::IdTaken(reason) => ("id_taken", reason.clone()),
        EnrollOutcome::UntrustedCert(detail) => ("untrusted_cert", detail.clone()),
        EnrollOutcome::Unreachable(detail) => ("unreachable", detail.clone()),
        EnrollOutcome::ServerError(code) => ("server_error", code.to_string()),
    }
}

/// The service's last register outcome for the IPC (`--enroll` asks for it),
/// or None when it has not registered since it started.
pub fn last_enroll_outcome_ipc() -> Option<String> {
    let guard = LAST_ENROLL_OUTCOME.lock().unwrap();
    let (kind, detail) = outcome_kind(guard.as_ref()?);
    Some(serde_json::json!({ "kind": kind, "detail": detail }).to_string())
}

/// Reads back what [`last_enroll_outcome_ipc`] sent.
pub fn enroll_outcome_from_ipc(text: &str) -> Option<EnrollOutcome> {
    let value: Value = serde_json::from_str(text).ok()?;
    let kind = value.get("kind").and_then(Value::as_str)?;
    let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some(match kind {
        "admitted" => EnrollOutcome::Admitted,
        "pending" => EnrollOutcome::Pending,
        "nothing" => EnrollOutcome::Nothing,
        "token_rejected" => EnrollOutcome::TokenRejected(detail),
        "id_taken" => EnrollOutcome::IdTaken(detail),
        "untrusted_cert" => EnrollOutcome::UntrustedCert(detail),
        "unreachable" => EnrollOutcome::Unreachable(detail),
        "server_error" => EnrollOutcome::ServerError(detail.parse().ok()?),
        _ => return None,
    })
}

/// One plain sentence and the exit code for an `--enroll` outcome (#1565).
/// `api` is the server address the operator gave, named in the message.
/// Waiting for approval is not an error: it says so and exits 0.
pub fn enroll_report(outcome: &EnrollOutcome, api: &str) -> (String, i32) {
    match outcome {
        EnrollOutcome::Admitted => ("This computer is enrolled.".to_owned(), 0),
        EnrollOutcome::Pending => (
            "This computer is waiting for approval. It shows under Devices once an administrator lets it in.".to_owned(),
            0,
        ),
        EnrollOutcome::Nothing => (
            "Saved. The service will register this computer when it starts.".to_owned(),
            0,
        ),
        EnrollOutcome::UntrustedCert(detail) => (cert_sentence(api, detail), 1),
        EnrollOutcome::Unreachable(_) => (
            format!(
                "NeoDesk could not reach {api}. Check the address and that the server is reachable from here, then run --enroll again."
            ),
            1,
        ),
        EnrollOutcome::TokenRejected(reason) => (
            format!(
                "The server refused the enrollment token{}. Use a current token that is not already bound to another computer, then run --enroll again.",
                reason_clause(reason)
            ),
            1,
        ),
        EnrollOutcome::IdTaken(reason) => (
            format!(
                "Another computer is already registered under this ID{}. An administrator has to decide on it before this one can enroll.",
                reason_clause(reason)
            ),
            1,
        ),
        EnrollOutcome::ServerError(code) => (
            format!(
                "The server answered HTTP {code} to the registration. Check the server and the API address, then run --enroll again."
            ),
            1,
        ),
    }
}

/// `": <reason>"` when the server gave one, otherwise nothing.
fn reason_clause(reason: &str) -> String {
    let reason = reason.trim();
    if reason.is_empty() {
        String::new()
    } else {
        format!(": {reason}")
    }
}

/// What to tell the operator about a certificate NeoDesk would not accept.
/// The reason decides the fix: the trust-store hint is only for an issuer the
/// computer doesn't know. An expired certificate or one for another name needs
/// a new certificate, not a trust change (#1565).
fn cert_sentence(api: &str, detail: &str) -> String {
    let low = detail.to_lowercase();
    if low.contains("expired") || low.contains("not yet valid") {
        format!("NeoDesk could not verify the certificate of {api}: it has expired or is not yet valid. Give the server a current certificate, then run --enroll again.")
    } else if low.contains("not valid for name")
        || low.contains("notvalidforname")
        || low.contains("hostname")
        || low.contains("subjectaltname")
        || low.contains("name mismatch")
        || low.contains("notpermittedfordomain")
    {
        format!("NeoDesk could not verify the certificate of {api}: it is for a different name. Give the server a certificate for this address, then run --enroll again.")
    } else {
        format!("NeoDesk could not verify the certificate of {api}: its issuer is not trusted. Add the server's certificate authority to this computer's trust store, or give the server a certificate from a public authority, then run --enroll again.")
    }
}

/// Puts `fields` (name and value) into a registration's body.
pub fn add_enrollment_fields(body: &mut Value, fields: &[(&'static str, String)]) {
    for (name, value) in fields {
        body[*name] = Value::String(value.clone());
    }
}

lazy_static::lazy_static! {
    /// When the device policy is read.
    static ref POLICY_GATE: Mutex<Gate> = Mutex::new(Gate::default());
}

/// The largest registration the servers since 4.0.0 take, in bytes. A larger
/// one gets 413 and the computer never registers.
const REGISTRATION_LIMIT: usize = 1024;
/// The fields of a registration those servers read. Everything else is in the
/// heartbeat and system information too.
const REGISTRATION_READ: [&str; 12] = [
    "device_id", "uuid", "hostname", "platform", "version", "device_type", "bundle_id", "tags",
    "public_key", "token", "group", "admission",
];
/// How much of a computer's name stays in a registration that is too big.
const REGISTRATION_HOSTNAME: usize = 63;

/// Makes a registration fit [`REGISTRATION_LIMIT`]. A body that fits stays as
/// it is. Otherwise these go, one after the other, until it does: what the app
/// can do, everything else the server doesn't read, the end of a long computer
/// name, the tags, the folder. The ID, the key, the token and the admission
/// always stay.
fn fit_registration(mut body: Value) -> Value {
    let size = |body: &Value| body.to_string().len();
    for step in 0..5 {
        if size(&body) <= REGISTRATION_LIMIT {
            break;
        }
        let Some(fields) = body.as_object_mut() else {
            break;
        };
        match step {
            0 => drop(fields.remove("capabilities")),
            1 => fields.retain(|name, _| REGISTRATION_READ.contains(&name.as_str())),
            2 => {
                if let Some(Value::String(name)) = fields.get_mut("hostname") {
                    let mut end = REGISTRATION_HOSTNAME.min(name.len());
                    while !name.is_char_boundary(end) {
                        end -= 1;
                    }
                    name.truncate(end);
                }
            }
            3 => drop(fields.remove("tags")),
            _ => drop(fields.remove("group")),
        }
    }
    body
}

/// Says once that the server refuses this computer's registration for its
/// size, and again only after one went through.
fn note_registration_size(refused: bool, size: usize, url: &str) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if SAID.swap(refused, Ordering::Relaxed) != refused && refused {
        log::error!(
            "{url} refuses this computer's registration as too large ({size} bytes), so it can't join. \
             A proxy in front of the server or the server itself limits the size of requests"
        );
    }
}

/// In the process that reads the policy: the ID server took a new registration
/// of this device.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn registered() {
    POLICY_GATE.lock().unwrap().registered(Instant::now(), poll::random_delay());
}

/// GET `{api}/api/nd/device-policy` with the device token, every five
/// minutes, in the sync loop of the process that keeps the token: the
/// Companion applies it (onboard/companion.rs apply_policy), the full desktop
/// client its session approval only (apply_full_client_policy), and only
/// from an HTTPS server.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn sync_device_policy() {
    if crate::onboard::is_quick_support() {
        return;
    }
    let companion = crate::onboard::is_installed_companion();
    let base = api_base();
    let device_id = Config::get_id();
    let stored = enrollment::StoredToken::load();
    let token = (!base.is_empty() && !device_id.is_empty())
        .then(|| stored.usable_for(&device_id, &base))
        .flatten();
    // Whose policy it is: the server's key, or its address without one
    let server = match Config::get_option(keys::OPTION_KEY).trim() {
        "" => base.clone(),
        key => key.to_owned(),
    };
    if crate::headless::ENABLED {
        let rejected = token.is_none() && LocalConfig::get_option(OPTION_ENROLLMENT_STATUS) == "rejected";
        if crate::headless::forget_former_policy(&server, rejected) {
            *POLICY_GATE.lock().unwrap() = Gate::default();
        }
    }
    if !policy_reader(companion || crate::headless::ENABLED, &base, token.is_some()) {
        if !companion {
            crate::onboard::companion::forget_full_client_policy();
        }
        return;
    }
    let Some(token) = token else {
        return;
    };
    poll_device_policy(companion, &base, &device_id, token, &server).await;
}

/// Reads the policy of `server` when it is time to, and applies it.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn poll_device_policy(companion: bool, base: &str, device_id: &str, token: &str, server: &str) {
    let enrolled = poll::enrolled(base, device_id, token);
    let due = POLICY_GATE.lock().unwrap().due(&enrolled, Instant::now());
    if due {
        let outcome = read_device_policy(companion, base, device_id, token, server).await;
        // The read itself can take a while
        POLICY_GATE.lock().unwrap().read(outcome, Instant::now(), poll::random());
    }
}

/// Reads the policy and applies it. Any failure keeps the last one in force.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn read_device_policy(
    companion: bool,
    base: &str,
    device_id: &str,
    token: &str,
    server: &str,
) -> Result<(), Failed> {
    use super::signed_answer::{self, Kind};
    let (nonce, nonce_text) = signed_answer::nonce();
    let url = format!("{base}/api/nd/device-policy?nonce={nonce_text}");
    // Sealed when this server seals the rule reads (#1297), else signed over
    // https as before. A held read keeps the last policy in force.
    let (read, why) =
        super::sealed_rule::read_or_why(Kind::DevicePolicy, &url, "GET", None, token, Duration::from_secs(15)).await;
    let text = match read {
        super::sealed_rule::Read::Opened { status, body } => {
            if !(200..300).contains(&status) {
                log::debug!("device policy HTTP {status}");
                return Err(poll::refusal(status, &body));
            }
            note_if_body_seals_rule_reads(body.as_bytes());
            body
        }
        // Held or unreachable: keep the last policy applied.
        super::sealed_rule::Read::Hold | super::sealed_rule::Read::Unreachable => {
            return Err(super::sealed_rule::failed(why));
        }
        super::sealed_rule::Read::Unsealed => {
            let client = create_http_client_async_with_url(&url).await;
            let request = client
                .get(&url)
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                .header("X-Device-Id", device_id);
            let resp = match request.send().await {
                Ok(resp) => resp,
                Err(err) => {
                    log::debug!("Companion policy skipped: {err}");
                    return Err(Failed::NoConnection);
                }
            };
            let status = resp.status().as_u16();
            if !resp.status().is_success() {
                log::debug!("Companion policy HTTP {status}");
                return Err(poll::refusal(status, &resp.text().await.unwrap_or_default()));
            }
            let (signature, signed_at) = signed_answer::read_signature(&resp);
            let Ok(text) = resp.text().await else {
                log::debug!("Companion policy unreadable");
                return Err(Failed::NoConnection);
            };
            // A server that has shown a hybrid key must sign; an unsigned
            // answer from such a server is ignored (docs/signed-answers.md).
            // GET: no request body.
            if !signed_answer::trusted(Kind::DevicePolicy, device_id, &nonce, b"", status, &signature, &signed_at, text.as_bytes()) {
                log::warn!("device policy not signed by the server; ignoring it");
                return Err(Failed::Refused);
            }
            note_if_body_seals_rule_reads(text.as_bytes());
            text
        }
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(answer) => {
            // The server's "Check now" for the security chip (#1465) rides on
            // this answer, so attestation needs no challenge of its own each
            // tick.
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            crate::hbbs_http::attestation::note_recheck(
                answer
                    .get("attestation")
                    .and_then(|a| a.get("recheck"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            );
            if crate::headless::ENABLED {
                crate::headless::apply_policy(&answer, server);
                crate::onboard::companion::apply_full_client_policy(&answer);
            } else if companion {
                crate::onboard::companion::apply_policy(&answer);
            } else {
                crate::onboard::companion::apply_full_client_policy(&answer);
            }
            Ok(())
        }
        Err(err) => {
            log::debug!("Companion policy unreadable: {err}");
            Err(Failed::Refused)
        }
    }
}

/// Whether this process reads the device policy: the Companion with a
/// device token, the full client with a device token from an HTTPS server.
pub(crate) fn policy_reader(companion: bool, api: &str, has_token: bool) -> bool {
    has_token && (companion || api.trim().to_ascii_lowercase().starts_with("https://"))
}

/// GET `{api}/api/devices/register/status` with the key proof and the stored
/// device token, and store what it answers.
async fn check_enrollment_status(client: &reqwest::Client, base: &str, device_id: &str) {
    let url = format!(
        "{base}/api/devices/register/status?device_id={}",
        enrollment::query_value(device_id)
    );
    let stored_token = enrollment::StoredToken::load();
    let token = stored_token.usable_for(device_id, base);
    let request = enrollment::sign_request(client.get(&url), "GET", &url, device_id, token);
    let (status, text) = match request.send().await {
        Ok(resp) => (resp.status().as_u16(), resp.text().await.unwrap_or_default()),
        Err(err) => {
            log::debug!("enrollment status check skipped: {err}");
            return;
        }
    };
    log_plain_answer(status, &text);
    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        let enroll_status = enrollment::answer_status(&value);
        if let Some(outcome) = status_to_outcome(enroll_status, &value) {
            *LAST_ENROLL_OUTCOME.lock().unwrap() = Some(outcome);
        }
        record_enrollment_answer(
            enroll_status,
            enrollment::answer_token(&value),
            device_id,
            base,
        );
        note_rejection(&value);
    }
}

/// The outcome a status word stands for, so a status check keeps the stored
/// `--enroll` outcome current (#1565). None for a word that says nothing new.
fn status_to_outcome(status: &str, value: &Value) -> Option<EnrollOutcome> {
    match status {
        "approved" => Some(EnrollOutcome::Admitted),
        "pending" => Some(EnrollOutcome::Pending),
        "rejected" => Some(EnrollOutcome::TokenRejected(
            value
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| value.get("error").and_then(Value::as_str))
                .unwrap_or("")
                .to_owned(),
        )),
        _ => None,
    }
}

fn is_server_managed() -> bool {
    LocalConfig::get_option(OPTION_BRANDING_SOURCE) == BRANDING_SOURCE_SERVER
}

fn clear_badge_fields() {
    LocalConfig::set_option(OPTION_BRANDING_MODE.to_owned(), "".to_owned());
    LocalConfig::set_option(OPTION_BRANDING_POWERED_BY.to_owned(), "".to_owned());
}

fn notify_branding_updated() {
    #[cfg(feature = "flutter")]
    {
        let event = serde_json::json!({
            "name": "client_branding",
            "action": "updated",
        });
        let _ = crate::flutter::push_global_event(
            crate::flutter::APP_TYPE_MAIN,
            event.to_string(),
        );
    }
}

fn clear_server_logo_files() {
    let path = LocalConfig::get_option(OPTION_BRANDING_LOGO_PATH);
    if !path.is_empty() {
        let _ = fs::remove_file(&path);
    }
    // Best-effort cleanup of previous server logo variants in config dir.
    let probe = Config::path("neodesk_branding_logo_server_probe");
    if let Some(dir) = probe.parent() {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("neodesk_branding_logo_server") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

fn clear_server_icon() {
    let path = LocalConfig::get_option(OPTION_BRANDING_ICON_PATH);
    if !path.is_empty() {
        let _ = fs::remove_file(&path);
        LocalConfig::set_option(OPTION_BRANDING_ICON_PATH.to_owned(), "".to_owned());
    }
    let probe = Config::path(format!("{BRANDING_ICON_FILE_PREFIX}_probe"));
    if let Some(dir) = probe.parent() {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(BRANDING_ICON_FILE_PREFIX)
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// Stores the answer's icon when it passes the checks of branding_icon.rs,
/// and drops the stored one otherwise.
fn apply_server_icon(icon: Option<&BrandingIconPayload>) {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    if let Some(icon) = icon {
        match super::branding_icon::icon_png(icon) {
            Ok(raw) => match write_icon_file(&raw) {
                Ok(path) => {
                    LocalConfig::set_option(
                        OPTION_BRANDING_ICON_PATH.to_owned(),
                        path.to_string_lossy().to_string(),
                    );
                    return;
                }
                Err(err) => log::warn!("branding icon write failed: {err}"),
            },
            Err(err) => log::warn!("branding icon ignored: {err}"),
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    let _ = icon;
    clear_server_icon();
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn write_icon_file(raw: &[u8]) -> ResultType<PathBuf> {
    // The same picture keeps its file, so the windows don't reload it on
    // every answer.
    let current = LocalConfig::get_option(OPTION_BRANDING_ICON_PATH);
    if !current.is_empty() {
        if let Ok(existing) = fs::read(&current) {
            if existing == raw {
                return Ok(PathBuf::from(current));
            }
        }
    }
    clear_server_icon();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = Config::path(format!("{BRANDING_ICON_FILE_PREFIX}_{stamp}.png"));
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&path, raw)?;
    Ok(path)
}

/// The stored icon, decoded, for the tray: only while custom branding from
/// the server is applied, and only when the file still passes the checks.
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn branding_icon_image() -> Option<image::DynamicImage> {
    if !is_server_managed()
        || LocalConfig::get_option(OPTION_BRANDING_MODE) == branding_answer::MODE_NEODESK
    {
        return None;
    }
    let path = LocalConfig::get_option(OPTION_BRANDING_ICON_PATH);
    if path.is_empty() {
        return None;
    }
    let raw = fs::read(&path).ok()?;
    match super::branding_icon::decode_png(&raw) {
        Ok(image) => Some(image),
        Err(err) => {
            log::warn!("stored branding icon ignored: {err}");
            None
        }
    }
}

/// Clear branding previously applied from the NeoDesk API (not manual local branding).
pub fn clear_server_branding() {
    // Only the server ever sets the icon, so it goes in every case.
    clear_server_icon();
    if !is_server_managed() {
        LocalConfig::set_option(OPTION_BRANDING_SYNCED_API.to_owned(), "".to_owned());
        LocalConfig::set_option(OPTION_BRANDING_REVISION.to_owned(), "".to_owned());
        clear_badge_fields();
        return;
    }
    clear_server_logo_files();
    LocalConfig::set_option(keys::OPTION_BRANDING_COMPANY_NAME.to_owned(), "".to_owned());
    LocalConfig::set_option(keys::OPTION_BRANDING_PHONE.to_owned(), "".to_owned());
    LocalConfig::set_option(keys::OPTION_BRANDING_EMAIL.to_owned(), "".to_owned());
    LocalConfig::set_option(keys::OPTION_BRANDING_WEBSITE.to_owned(), "".to_owned());
    LocalConfig::set_option(keys::OPTION_BRANDING_LOGO.to_owned(), "".to_owned());
    LocalConfig::set_option(OPTION_BRANDING_LOGO_PATH.to_owned(), "".to_owned());
    LocalConfig::set_option(OPTION_BRANDING_ACCENT.to_owned(), "".to_owned());
    LocalConfig::set_option(OPTION_BRANDING_BACKGROUND.to_owned(), "".to_owned());
    LocalConfig::set_option(OPTION_BRANDING_SOURCE.to_owned(), "".to_owned());
    LocalConfig::set_option(OPTION_BRANDING_REVISION.to_owned(), "".to_owned());
    LocalConfig::set_option(OPTION_BRANDING_SYNCED_API.to_owned(), "".to_owned());
    clear_badge_fields();
    notify_branding_updated();
    log::info!("cleared server-managed NeoDesk branding");
}

fn logo_ext_from_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    }
}

fn write_logo_payload(logo: &BrandingLogoPayload) -> ResultType<PathBuf> {
    if logo.data_base64.is_empty() {
        bail!("logo payload empty");
    }
    let mime = logo.mime.to_ascii_lowercase();
    if !matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp"
    ) {
        bail!("unsupported logo mime");
    }
    let raw = crate::decode64(logo.data_base64.trim())
        .map_err(|_| hbb_common::anyhow::anyhow!("invalid logo base64"))?;
    if raw.is_empty() || raw.len() > BRANDING_LOGO_MAX_BYTES {
        bail!("logo size out of range");
    }
    clear_server_logo_files();
    let ext = logo_ext_from_mime(&mime);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = Config::path(format!("neodesk_branding_logo_server_{stamp}.{ext}"));
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&path, raw)?;
    Ok(path)
}

async fn download_logo_url(url: &str) -> ResultType<BrandingLogoPayload> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        bail!("logo url must be http(s)");
    }
    let client = create_http_client_async_with_url(url).await;
    let resp = client.get(url).timeout(BRANDING_LOGO_TIMEOUT).send().await?.error_for_status()?;
    if !resp.status().is_success() {
        bail!("logo download failed: HTTP {}", resp.status());
    }
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/png")
        .split(';')
        .next()
        .unwrap_or("image/png")
        .trim()
        .to_owned();
    let bytes = super::body_up_to(resp, BRANDING_LOGO_MAX_BYTES).await?.unwrap_or_default();
    if bytes.is_empty() {
        bail!("logo size out of range");
    }
    Ok(BrandingLogoPayload {
        mime,
        data_base64: crate::encode64(&bytes),
        url: String::new(),
    })
}

/// Whether a later try of the download may go well: no connection, too slow,
/// or an error of the host.
fn logo_may_come_later(err: &hbb_common::anyhow::Error) -> bool {
    let Some(err) = err.downcast_ref::<reqwest::Error>() else {
        return false;
    };
    match err.status() {
        Some(status) => {
            status.is_server_error()
                || status == reqwest::StatusCode::REQUEST_TIMEOUT
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        }
        None => !err.is_builder() && !err.is_redirect(),
    }
}

/// Puts the logo behind an address into the answer. False when it can't be
/// had now but maybe later.
async fn fetch_logo(payload: &mut BrandingPayload) -> bool {
    if payload.step() == BrandingStep::Clear {
        return true;
    }
    let Some(logo) = payload.logo.as_mut() else {
        return true;
    };
    if !logo.data_base64.is_empty() || logo.url.is_empty() {
        return true;
    }
    let url = logo.url.clone();
    let result = download_logo_url(&url).await;
    let mut missed = BRANDING_LOGO_MISSED.lock().unwrap();
    match result {
        Ok(downloaded) => {
            missed.clear();
            *logo = downloaded;
            true
        }
        Err(err) if logo_may_come_later(&err) => {
            if *missed != url {
                log::warn!("branding logo download failed, trying again: {err}");
                *missed = url;
            }
            false
        }
        Err(err) => {
            log::warn!("branding logo download failed: {err}");
            true
        }
    }
}

fn apply_text_fields(payload: &BrandingPayload) {
    let company = payload.company_name.trim();
    // Prefer explicit website; fall back to support_contact when it looks like a URL.
    let website = {
        let w = payload.website.trim();
        if !w.is_empty() {
            w.to_owned()
        } else {
            let s = payload.support_contact.trim();
            if s.starts_with("http://") || s.starts_with("https://") {
                s.to_owned()
            } else {
                String::new()
            }
        }
    };
    LocalConfig::set_option(
        keys::OPTION_BRANDING_COMPANY_NAME.to_owned(),
        company.to_owned(),
    );
    LocalConfig::set_option(
        keys::OPTION_BRANDING_PHONE.to_owned(),
        payload.phone.trim().to_owned(),
    );
    LocalConfig::set_option(
        keys::OPTION_BRANDING_EMAIL.to_owned(),
        payload.email.trim().to_owned(),
    );
    LocalConfig::set_option(keys::OPTION_BRANDING_WEBSITE.to_owned(), website);
    LocalConfig::set_option(
        OPTION_BRANDING_ACCENT.to_owned(),
        payload.accent_color.trim().to_owned(),
    );
    LocalConfig::set_option(
        OPTION_BRANDING_BACKGROUND.to_owned(),
        payload.background_color.trim().to_owned(),
    );
}

fn keep_existing_logo(
    logo_known: bool,
    server_managed: bool,
    synced_api: &str,
    base: &str,
) -> bool {
    !logo_known && server_managed && synced_api == base
}

/// `logo_known`: whether the answer's logo is the one to show ([`fetch_logo`]).
/// Otherwise the one that is there stays, and the revision isn't kept, so the
/// next request gets the whole answer and tries again.
fn apply_branding_payload(base: &str, payload: BrandingPayload, logo_known: bool) {
    // NeoDesk mode, or (from a server without modes) Client Branding never
    // saved or saved empty: plain NeoDesk branding, the UI stays unlocked.
    if payload.step() == BrandingStep::Clear {
        if is_server_managed() {
            clear_server_branding();
        } else {
            clear_server_icon();
        }
        LocalConfig::set_option(OPTION_BRANDING_SYNCED_API.to_owned(), base.to_owned());
        LocalConfig::set_option(OPTION_BRANDING_REVISION.to_owned(), payload.stored_revision());
        clear_badge_fields();
        return;
    }

    apply_text_fields(&payload);

    let mut has_logo = keep_existing_logo(
        logo_known,
        is_server_managed(),
        &LocalConfig::get_option(OPTION_BRANDING_SYNCED_API),
        base,
    );
    if let Some(logo) = payload.logo.as_ref() {
        if !logo.data_base64.is_empty() {
            match write_logo_payload(logo) {
                Ok(path) => {
                    LocalConfig::set_option(
                        OPTION_BRANDING_LOGO_PATH.to_owned(),
                        path.to_string_lossy().to_string(),
                    );
                    LocalConfig::set_option(keys::OPTION_BRANDING_LOGO.to_owned(), "Y".to_owned());
                    has_logo = true;
                }
                Err(err) => log::warn!("branding logo write failed: {err}"),
            }
        }
    }
    if !has_logo {
        clear_server_logo_files();
        LocalConfig::set_option(OPTION_BRANDING_LOGO_PATH.to_owned(), "".to_owned());
        LocalConfig::set_option(keys::OPTION_BRANDING_LOGO.to_owned(), "".to_owned());
    }
    apply_server_icon(payload.icon.as_ref());

    LocalConfig::set_option(
        OPTION_BRANDING_SOURCE.to_owned(),
        BRANDING_SOURCE_SERVER.to_owned(),
    );
    LocalConfig::set_option(
        OPTION_BRANDING_REVISION.to_owned(),
        if logo_known { payload.revision.clone() } else { String::new() },
    );
    LocalConfig::set_option(OPTION_BRANDING_MODE.to_owned(), payload.mode().to_owned());
    LocalConfig::set_option(
        OPTION_BRANDING_POWERED_BY.to_owned(),
        payload.powered_by_option().to_owned(),
    );
    LocalConfig::set_option(OPTION_BRANDING_SYNCED_API.to_owned(), base.to_owned());
    notify_branding_updated();
    log::info!(
        "applied NeoDesk server branding revision={}",
        payload.revision
    );
}

/// Called from the hbbs sync loop: fetch and apply Client Branding when API is configured.
pub async fn sync_client_branding() {
    sync_client_branding_from(&api_base()).await;
}

/// Whose branding this process takes. Quick support's config folder still has
/// the server of the session before when it opens an invite.
#[derive(Debug, PartialEq, Eq)]
enum BrandingFrom {
    /// The server the app is on, whichever that is.
    Any,
    /// Nobody's: the server of the invite isn't known yet.
    Nobody,
    /// Only the API at this base, the invite's.
    Only(String),
}

impl BrandingFrom {
    fn takes(&self, base: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Nobody => false,
            Self::Only(own) => own == base,
        }
    }
}

/// Quick support opens an invite: no server's branding until
/// [`take_branding_of_invite`].
pub fn drop_branding_for_invite() {
    *BRANDING_FROM.lock().unwrap() = BrandingFrom::Nobody;
    BRANDING_POLLS.lock().unwrap().clear();
    clear_server_branding();
}

/// The app is on the invite's server now: its branding, and no other's. The
/// window may still name the former server for a moment.
pub fn take_branding_of_invite() {
    *BRANDING_FROM.lock().unwrap() = BrandingFrom::Only(api_base());
    BRANDING_POLLS.lock().unwrap().clear();
}

/// Changing servers or starting a newer poll invalidates requests still
/// waiting for a reply, even when the new server has no branding yet.
#[derive(Default)]
struct BrandingPolls {
    selected: String,
    generation: u64,
    asked: Vec<(String, Instant)>,
}

impl BrandingPolls {
    fn clear(&mut self) {
        self.generation += 1;
        self.asked.clear();
    }

    fn select(&mut self, base: &str) -> u64 {
        if self.selected != base {
            self.selected = base.to_owned();
            self.clear();
        }
        self.generation
    }

    fn start_poll(&mut self, base: &str, now: Instant) -> Option<u64> {
        self.select(base);
        if !branding_poll_due(&mut self.asked, base, now) {
            return None;
        }
        self.generation += 1;
        Some(self.generation)
    }
}

/// Whether to ask the API at `base` for its branding now, and notes that it
/// was asked: once per [`BRANDING_POLL_INTERVAL`] and API, so a server the
/// app has just moved to is asked at once.
fn branding_poll_due(polls: &mut Vec<(String, Instant)>, base: &str, now: Instant) -> bool {
    polls.retain(|(_, at)| now.duration_since(*at) < BRANDING_POLL_INTERVAL);
    if polls.iter().any(|(asked, _)| asked == base) {
        return false;
    }
    polls.push((base.to_owned(), now));
    true
}

/// Fetches and applies Client Branding from the API at `base`. The app
/// window calls this as well: an installed client's service runs as another
/// account with its own copy of these options, so what the service syncs
/// never reaches the window.
pub async fn sync_client_branding_from(base: &str) {
    let base = base.trim_end_matches('/').to_owned();
    if !BRANDING_FROM.lock().unwrap().takes(&base) {
        return;
    }
    let (generation, synced) = {
        let mut polls = BRANDING_POLLS.lock().unwrap();
        polls.select(&base);
        if base.is_empty() || crate::is_public(&base) {
            if is_server_managed() {
                clear_server_branding();
            } else {
                LocalConfig::set_option(OPTION_BRANDING_SYNCED_API.to_owned(), "".to_owned());
                LocalConfig::set_option(OPTION_BRANDING_REVISION.to_owned(), "".to_owned());
            }
            return;
        }

        let synced = LocalConfig::get_option(OPTION_BRANDING_SYNCED_API);
        if !synced.is_empty() && synced != base {
            // API host changed — drop previous server branding.
            clear_server_branding();
        }

        let Some(generation) = polls.start_poll(&base, Instant::now()) else {
            return;
        };
        (generation, LocalConfig::get_option(OPTION_BRANDING_SYNCED_API))
    };

    let full = branding_answer::needs_full_answer(
        is_server_managed(),
        &LocalConfig::get_option(OPTION_BRANDING_POWERED_BY),
    );
    let value = match fetch_branding(&base, !full).await {
        Ok(v) => v,
        Err(err) => {
            log::debug!("branding fetch skipped: {err}");
            return;
        }
    };
    let mut payload: BrandingPayload = match serde_json::from_value(value) {
        Ok(p) => p,
        Err(err) => {
            log::warn!("branding payload parse failed: {err}");
            return;
        }
    };
    let local_rev = LocalConfig::get_option(OPTION_BRANDING_REVISION);
    if !full
        && !payload.revision.is_empty()
        && payload.revision == local_rev
        && synced == base
        && is_server_managed()
    {
        return;
    }
    if BRANDING_POLLS.lock().unwrap().generation != generation {
        return;
    }
    let logo_known = fetch_logo(&mut payload).await;
    // An invite may have come in while the answer was on its way, or the app
    // moved to another server
    let polls = BRANDING_POLLS.lock().unwrap();
    if polls.generation != generation
        || !BRANDING_FROM.lock().unwrap().takes(&base)
        || LocalConfig::get_option(OPTION_BRANDING_SYNCED_API) != synced
    {
        return;
    }
    apply_branding_payload(&base, payload, logo_known);
}

/// Whether Settings → Branding should be read-only (managed by server).
#[allow(dead_code)]
pub fn is_branding_managed_by_server() -> bool {
    is_server_managed()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_os = "ios"))]
    use hbb_common::tokio;

    fn registration(hostname: &str, abilities: usize) -> Value {
        serde_json::json!({
            "device_id": "1234567890123456", "uuid": "u".repeat(64), "hostname": hostname,
            "platform": "windows", "version": "1.17.10-test.1234", "device_type": CLIENT_PRODUCT,
            "tags": "neodesk-support,incoming-only", "public_key": "k".repeat(44),
            "token": "t".repeat(128), "group": "g".repeat(128), "admission": "a".repeat(128),
            "product_sku": PRODUCT_SKU_SUPPORT, "conn_mode": CONN_MODE_INCOMING_ONLY,
            "app_name": "A".repeat(100), "companion": true, "fleet_admin": true,
            "capabilities": (0..abilities).map(|i| format!("some_ability_v{i}")).collect::<Vec<_>>(),
            "enrollment_status": "pending", "branding_revision": "123456", "branding_source": "server",
            "effective_conn_mode": CONN_MODE_INCOMING_ONLY, "policy_revision": 123456,
            "policy_status": "rejected", "last_command_id": "c".repeat(64), "policy_error": "e".repeat(200),
            "shell_user": "s".repeat(64), "shell_root": false,
        })
    }

    #[test]
    fn quick_support_takes_only_the_branding_of_the_invites_server() {
        let (old, new) = ("https://old.example", "https://new.example");
        assert!(BrandingFrom::Any.takes(old));
        assert!(!BrandingFrom::Nobody.takes(old));
        let invite = BrandingFrom::Only(new.to_owned());
        assert!(invite.takes(new) && !invite.takes(old) && !invite.takes(""));
    }

    #[test]
    fn a_late_branding_reply_expires_on_server_switch_or_newer_poll() {
        let mut polls = BrandingPolls::default();
        let start = Instant::now();
        let first = polls.start_poll("https://a.example", start).unwrap();
        // A throttled poll does not invalidate the in-flight request.
        assert_eq!(polls.start_poll("https://a.example", start + Duration::from_secs(1)), None);
        assert_eq!(polls.generation, first);
        // A later poll to the same server supersedes an earlier slow reply.
        let renewed = polls
            .start_poll("https://a.example", start + BRANDING_POLL_INTERVAL)
            .unwrap();
        assert_ne!(renewed, first);
        // Switching servers invalidates any in-flight reply, even when switching back.
        let second = polls.select("https://b.example");
        assert_ne!(second, renewed);
        assert_ne!(polls.select("https://a.example"), renewed);
    }

    #[test]
    fn a_failed_logo_download_does_not_keep_another_servers_logo() {
        assert!(keep_existing_logo(false, true, "https://a.example", "https://a.example"));
        assert!(!keep_existing_logo(false, true, "https://a.example", "https://b.example"));
        assert!(!keep_existing_logo(false, true, "", "https://b.example"));
        assert!(!keep_existing_logo(true, true, "https://a.example", "https://a.example"));
        assert!(!keep_existing_logo(false, false, "https://a.example", "https://a.example"));
    }

    #[test]
    fn a_new_server_is_asked_for_its_branding_at_once() {
        let mut polls = Vec::new();
        let start = Instant::now();
        assert!(branding_poll_due(&mut polls, "https://old.example", start));
        let soon = start + Duration::from_secs(1);
        assert!(!branding_poll_due(&mut polls, "https://old.example", soon));
        assert!(branding_poll_due(&mut polls, "https://new.example", soon));
        assert!(!branding_poll_due(&mut polls, "https://new.example", soon));
        let later = start + BRANDING_POLL_INTERVAL;
        assert!(branding_poll_due(&mut polls, "https://old.example", later));
        assert!(!branding_poll_due(&mut polls, "https://new.example", later));
    }

    #[test]
    fn a_registration_fits_the_released_servers() {
        // The longest name, with characters of several bytes, and quotes,
        // which JSON writes with two; and far more abilities than there are
        for hostname in ["h".repeat(255), "\u{fc}".repeat(127), "\"".repeat(255)] {
            for abilities in [0, 30, 60, 500] {
                let whole = registration(&hostname, abilities);
                let sent = fit_registration(whole.clone());
                assert!(sent.to_string().len() <= REGISTRATION_LIMIT, "{} bytes", sent.to_string().len());
                for field in ["device_id", "uuid", "public_key", "device_type", "token", "admission"] {
                    assert_eq!(sent[field], whole[field], "{field}");
                }
                let name = sent["hostname"].as_str().unwrap();
                assert!(!name.is_empty() && hostname.starts_with(name));
            }
        }
    }

    #[test]
    fn only_a_registration_that_is_too_big_changes() {
        let mut small = registration("desk-1", 5);
        for field in ["admission", "policy_error", "last_command_id", "app_name", "group"] {
            small.as_object_mut().unwrap().remove(field);
        }
        assert!(small.to_string().len() <= REGISTRATION_LIMIT);
        assert_eq!(fit_registration(small.clone()), small);
        // The abilities go first, and nothing else when that is enough
        let mut large = small.clone();
        large["capabilities"] = serde_json::json!(vec!["some_ability_v1"; 60]);
        let sent = fit_registration(large);
        small.as_object_mut().unwrap().remove("capabilities");
        assert_eq!(sent, small);
    }

    /// A store whose read and write are far apart, as the config's are
    /// (the config writes its file).
    struct SlowStanding(Mutex<String>);

    impl StandingStore for SlowStanding {
        fn get(&self) -> String {
            let stored = self.0.lock().unwrap().clone();
            std::thread::sleep(std::time::Duration::from_millis(2));
            stored
        }
        fn set(&self, standing: String) {
            *self.0.lock().unwrap() = standing;
        }
    }

    /// neodeskapp/neodesk#853: the enrollment's approval (heartbeat
    /// thread) and the signal server's OK for the key (signal connection)
    /// arrive together; both changes stay, so the Companion doesn't keep
    /// saying it waits.
    #[test]
    fn the_enrollment_and_the_keys_answer_both_change_the_standing() {
        let pending = enrollment::Standing::after_register_pk("", "not_deployed");
        for _ in 0..20 {
            let store = std::sync::Arc::new(SlowStanding(Mutex::new(pending.clone())));
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let (s, b) = (store.clone(), start.clone());
            let enrollment = std::thread::spawn(move || {
                b.wait();
                change_standing_in(&*s, |stored| {
                    enrollment::Standing::after_enrollment(stored, "approved", "", ("300420179", "http://127.0.0.1:21121"))
                });
            });
            start.wait();
            change_standing_in(&*store, |stored| enrollment::Standing::after_register_pk(stored, "ok"));
            enrollment.join().unwrap();
            let standing = store.0.lock().unwrap().clone();
            assert!(!standing.contains("pending"), "the key's OK was lost: {standing}");
            assert!(standing.contains("300420179"), "the approval was lost: {standing}");
        }
    }

    /// The logo limit is the server's 512 kB, 512,000 bytes.
    #[test]
    fn the_logo_limit_is_the_servers() {
        assert_eq!(BRANDING_LOGO_MAX_BYTES, 512_000);
    }

    /// Answers one request with `size` bytes, without saying how many come:
    /// its address, and how many the other side took.
    #[cfg(not(target_os = "ios"))]
    fn sends(size: usize) -> (String, std::thread::JoinHandle<usize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let sent = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n");
            let part = [b'x'; 64_000];
            let mut sent = 0;
            while sent < size {
                match stream.write(&part[..part.len().min(size - sent)]) {
                    Ok(n) if n > 0 => sent += n,
                    _ => break,
                }
            }
            sent
        });
        (url, sent)
    }

    // The connection closes on another thread than the one that waits for it
    #[cfg(not(target_os = "ios"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_download_stops_at_its_limit() {
        // More than the connection's buffers hold
        let endless = 100_000_000;
        let (url, sent) = sends(endless);
        assert!(download_logo_url(&url).await.is_err());
        assert!(sent.join().unwrap() < endless, "the logo was read to its end");
        let (url, sent) = sends(endless);
        assert!(fetch_branding(&url, false).await.is_err());
        assert!(sent.join().unwrap() < endless, "the branding was read to its end");

        for (max, whole) in [(200_000, true), (199_999, false)] {
            let (url, _) = sends(200_000);
            let client = create_http_client_async_with_url(&url).await;
            let answer = client.get(&url).send().await.unwrap();
            let body = crate::hbbs_http::body_up_to(answer, max).await.unwrap();
            assert_eq!(body.map(|b| b.len()), whole.then_some(200_000));
        }
    }

    #[cfg(not(target_os = "ios"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_logo_missed_once_stays_and_is_tried_again() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let answer = serde_json::json!({
            "revision": "2", "mode": "custom", "powered_by": false,
            "company_name": "Fernhill IT", "logo": {"url": format!("{base}/logo.png")},
        })
        .to_string();
        std::thread::spawn(move || {
            for (status, body) in [(200, answer.as_str()), (503, ""), (200, &answer), (200, "png")] {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0u8; 4096]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Any\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let set = |key: &str, value: &str| LocalConfig::set_option(key.to_owned(), value.to_owned());
        set(OPTION_BRANDING_SOURCE, BRANDING_SOURCE_SERVER);
        set(OPTION_BRANDING_SYNCED_API, &base);
        set(OPTION_BRANDING_REVISION, "1");
        set(OPTION_BRANDING_LOGO_PATH, "/the/logo/before.png");

        sync_client_branding_from(&base).await;
        assert_eq!(LocalConfig::get_option(keys::OPTION_BRANDING_COMPANY_NAME), "Fernhill IT");
        assert_eq!(LocalConfig::get_option(OPTION_BRANDING_LOGO_PATH), "/the/logo/before.png");
        assert_eq!(LocalConfig::get_option(OPTION_BRANDING_REVISION), "");

        BRANDING_POLLS.lock().unwrap().clear();
        sync_client_branding_from(&base).await;
        let logo = LocalConfig::get_option(OPTION_BRANDING_LOGO_PATH);
        assert_eq!(fs::read(logo).unwrap(), b"png");
        assert_eq!(LocalConfig::get_option(OPTION_BRANDING_REVISION), "2");
        clear_server_branding();
    }

    /// Requests to a server without a key go unsealed. At minimum 2 the server
    /// has one, so a 404 is an error there, also when the minimum rose after
    /// the answer was noted; and a key of format 1 is used no longer.
    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn at_minimum_2_a_missing_key_opens_no_way_to_unsealed_requests() {
        use std::io::{Read, Write};
        let _config = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0u8; 4096]);
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        let before = Config::get_option("api-server");
        Config::set_option("api-server".to_owned(), api.clone());
        forget_telemetry_server_key();

        let mut taken = Vec::new();
        for minimum in [2, 1, 2] {
            let _min = crate::kx_minimum::test_minimum(minimum);
            taken.push(telemetry_server_key().await.map(|key| key.is_none()).map_err(|e| e.to_string()));
        }
        forget_telemetry_server_key();
        Config::set_option("api-server".to_owned(), before);
        assert!(matches!(taken[..], [Err(_), Ok(true), Err(_)]), "{taken:?}");

        let _min = crate::kx_minimum::test_minimum(2);
        assert!(!cached_key_usable(&api, &api, Duration::from_secs(60), false));
        assert!(cached_key_usable(&api, &api, Duration::from_secs(60), true));
    }

    /// A computer that joins the same server again within a day, with a new ID
    /// and key, knows that the server seals the rule reads. Its first read can
    /// be faster than the registration of the new key, and isn't the last one
    /// for five minutes then.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::test]
    async fn the_policy_is_read_soon_after_joining_again_with_a_new_id_and_key() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let server = super::super::sealed_rule::test_server::Server::start(serde_json::json!({ "seals_rule_reads": true }));
        let tick = |id: &'static str| {
            let api = server.api.clone();
            async move { poll_device_policy(false, &api, id, &format!("token of {id}"), &api).await }
        };
        let read = |id: &str, answered| (id.to_owned(), answered);

        server.takes_key("111111111");
        server.join("111111111");
        tick("111111111").await;
        assert_eq!(server.reads(), [read("111111111", true)]);
        assert!(server_seals_rule_reads());

        let key = Config::get_key_pair();
        server.join("222222222");
        assert!(Config::get_key_pair() != key, "a new key");
        tick("222222222").await;
        assert_eq!(server.reads(), [read("222222222", false)]);

        tick("222222222").await;
        assert!(server.reads().is_empty(), "at once");

        server.takes_key("222222222");
        {
            let mut gate = POLICY_GATE.lock().unwrap();
            let wait = gate.poll.soon.unwrap().saturating_duration_since(Instant::now());
            assert!(wait <= poll::RETRY_START, "{wait:?}");
            gate.poll.soon = Some(Instant::now());
        }
        tick("222222222").await;
        assert_eq!(server.reads(), [read("222222222", true)]);
        assert!(!POLICY_GATE.lock().unwrap().poll.retries());
        crate::onboard::companion::forget_full_client_policy();
    }

    #[test]
    fn the_telemetry_key_holds_only_for_its_server_and_an_hour() {
        let api = "https://desk.example.com/api";
        assert!(cached_key_usable(api, api, Duration::from_secs(60), false));
        // Joined to another server: fetch its key
        assert!(!cached_key_usable(api, "https://other.example.com/api", Duration::from_secs(60), true));
        assert!(!cached_key_usable(api, api, TELEMETRY_KEY_POLL_INTERVAL, true));
    }

    #[test]
    fn a_forgotten_telemetry_key_is_gone() {
        let _lock = crate::ipc::device_key_tests::lock();
        let cached = || TELEMETRY_SERVER_KEY.lock().unwrap().is_some();
        let cache = || {
            *TELEMETRY_SERVER_KEY.lock().unwrap() = Some(TelemetryServerKey {
                key: SealingKey {
                    id: "old".into(),
                    public_key: "key".into(),
                    hybrid: None,
                    seals_rule_reads_hint: false,
                },
                from: "http://127.0.0.1:21121".into(),
                fetched_at: Instant::now(),
                fetched_on: SystemTime::now(),
            });
        };
        cache();
        forget_telemetry_server_key();
        assert!(!cached());

        // The server says so, in a heartbeat's answer or a refused request's
        cache();
        *TELEMETRY_KEY_GONE.lock().unwrap() = None;
        assert!(!refetch_telemetry_key_if_gone(r#"{"modified_at":1}"#));
        assert!(!refetch_telemetry_key_if_gone("gateway timeout"));
        assert!(cached());
        let gone = r#"{"error":"secure_envelope_rejected","telemetry_key_unknown":true}"#;
        assert!(refetch_telemetry_key_if_gone(gone));
        assert!(!cached());
        // Again at once: the key just fetched stays
        cache();
        assert!(!refetch_telemetry_key_if_gone(gone));
        assert!(cached());
        forget_telemetry_server_key();
    }

    /// A server that never signed a key is one without, such as RustDesk
    /// Server Pro.
    #[test]
    fn a_server_that_signed_a_key_has_one_for_a_day() {
        let now = 1_800_000_000;
        let noted = format!("server= {now}");
        assert!(had_signed_key(&noted, "server=", now));
        assert!(had_signed_key(&noted, "server=", now + 86_399));
        assert!(!had_signed_key(&noted, "server=", now + 86_400));
        assert!(!had_signed_key(&noted, "server=", now - 1));
        assert!(!had_signed_key(&noted, "other=", now));
        for none in ["", "server=", "server= x", " 1800000000"] {
            assert!(!had_signed_key(none, "server=", now), "{none:?}");
            assert!(!had_signed_key(none, "", now), "{none:?}");
        }
    }

    /// The server's answer as it is made for `nonce`, by the contract's
    /// vectors, and as an older server gives it.
    #[test]
    fn a_lesser_key_answer_is_refused_where_it_must_be() {
        use crate::telemetry_hybrid::tests::{signer, vectors};
        let v = vectors();
        let (server, secret) = signer(&v, "neodesk telemetry2 key");
        let message = &v["messages"]["server_key"];
        let nonce = URL_SAFE_NO_PAD.decode(message["nonce"].as_str().unwrap()).unwrap();
        let answer = &message["answer"];
        for lesser in [true, false] {
            let key = read_key_answer(answer, &nonce, &server, lesser).unwrap();
            assert_eq!(key.hybrid.map(|k| k.len()), Some(hbb_common::hybrid::PUBLIC_KEY_SIZE));
            // Given out again for another request
            assert!(read_key_answer(answer, &[1; 32], &server, lesser).is_err());
            // The hybrid key taken out, in part or whole
            for fields in [&["kem_public_key"][..], &["kem_signature"], &["kem_public_key", "kem_signature"]] {
                let mut without = answer.clone();
                for field in fields {
                    without.as_object_mut().unwrap().remove(*field);
                }
                assert!(read_key_answer(&without, &nonce, &server, lesser).is_err(), "{fields:?}");
            }
            let mut other = answer.clone();
            other["kem_public_key"] = Value::String(STANDARD.encode([1u8; 1216]));
            assert!(read_key_answer(&other, &nonce, &server, lesser).is_err());

            // A server from before format 2, or its answer from back then
            let public_key = STANDARD.encode([9u8; 32]);
            let signed = sign::sign(format!("1|old|{public_key}").as_bytes(), &secret);
            let old = serde_json::json!({
                "version": 1, "key_id": "old", "public_key": public_key,
                "signature": STANDARD.encode(signed),
            });
            let read = read_key_answer(&old, &nonce, &server, lesser);
            assert_eq!(read.is_ok(), lesser);
            assert!(read.map_or(true, |key| key.hybrid.is_none()));
        }
    }

    /// The key answer's `seals_rule_reads` is read as the first-read hint, and
    /// it is unsigned: adding it doesn't touch either signature the answer has
    /// (#1297). A wrong type or false is no hint.
    #[test]
    fn the_key_answer_carries_the_unsigned_seal_hint() {
        use crate::telemetry_hybrid::tests::{signer, vectors};
        let v = vectors();
        let (server, _) = signer(&v, "neodesk telemetry2 key");
        let message = &v["messages"]["server_key"];
        let nonce = URL_SAFE_NO_PAD.decode(message["nonce"].as_str().unwrap()).unwrap();
        let answer = &message["answer"];
        assert!(!read_key_answer(answer, &nonce, &server, false).unwrap().seals_rule_reads_hint);
        let mut hinted = answer.clone();
        hinted["seals_rule_reads"] = serde_json::json!(true);
        assert!(read_key_answer(&hinted, &nonce, &server, false).unwrap().seals_rule_reads_hint);
        for off in [serde_json::json!(false), serde_json::json!("true"), serde_json::json!(1)] {
            let mut answer = answer.clone();
            answer["seals_rule_reads"] = off.clone();
            assert!(!read_key_answer(&answer, &nonce, &server, false).unwrap().seals_rule_reads_hint, "{off}");
        }
    }

    /// The sticky mark is set only from a body that carries the signed word.
    #[test]
    fn the_signed_word_in_a_body_is_read() {
        assert!(body_seals_rule_reads(br#"{"mode":"always","seals_rule_reads":true}"#));
        assert!(!body_seals_rule_reads(br#"{"mode":"always"}"#));
        assert!(!body_seals_rule_reads(br#"{"seals_rule_reads":false}"#));
        assert!(!body_seals_rule_reads(br#"{"seals_rule_reads":"true"}"#));
        assert!(!body_seals_rule_reads(b"not json"));
        assert!(!body_seals_rule_reads(b"[1,2,3]"));
    }

    #[test]
    fn a_key_ages_while_the_computer_sleeps() {
        let minute = Duration::from_secs(60);
        let weekend = Duration::from_secs(3 * 86_400);
        assert_eq!(key_age(minute, Some(weekend)), weekend);
        // The wall clock was set back, or behind the time of the fetch
        assert_eq!(key_age(weekend, Some(minute)), weekend);
        assert_eq!(key_age(minute, None), minute);
        assert!(may_refetch_key(None));
        assert!(!may_refetch_key(Some(minute - Duration::from_secs(1))));
        assert!(may_refetch_key(Some(minute)));
    }

    /// A rejected enrollment names the server's error code and message in
    /// the log, so "another computer waits with this ID" (A280) can be told
    /// from a ban.
    #[test]
    fn a_rejected_enrollment_logs_the_error_and_the_message() {
        let answer = serde_json::json!({
            "status": "rejected",
            "error": "id_taken",
            "message": "Another computer is already waiting to join with this computer's ID. Ask your IT team to look at Join requests."
        });
        let line = rejection_log_line(&answer).unwrap();
        assert!(line.contains("error=id_taken"), "{line}");
        assert!(line.contains("Another computer is already waiting"), "{line}");
        let plain = rejection_log_line(&serde_json::json!({"status": "rejected"})).unwrap();
        assert!(plain.contains("error=none"), "{plain}");
        assert_eq!(rejection_log_line(&serde_json::json!({"status": "pending"})), None);
    }

    /// An enrollment answer that is not JSON is logged with its status and
    /// up to 200 characters of its body.
    #[test]
    fn a_plain_text_enrollment_answer_is_logged_with_status_and_body() {
        let line = plain_answer_log_line(403, "public_key does not match enrolled device identity\n").unwrap();
        assert_eq!(line, "NeoDesk enrollment answer HTTP 403: public_key does not match enrolled device identity");
        let long = "x".repeat(500);
        let line = plain_answer_log_line(502, &long).unwrap();
        assert!(line.ends_with(&"x".repeat(200)) && !line.ends_with(&"x".repeat(201)), "{line}");
        assert_eq!(plain_answer_log_line(403, r#"{"status":"rejected","error":"id_taken"}"#), None);
        assert!(plain_answer_log_line(200, "").is_some(), "an empty body says nothing either");
    }

    /// The full client reads the device policy only with a device token and
    /// from an HTTPS server; the Companion as before with its token.
    #[test]
    fn the_full_client_reads_the_policy_only_enrolled_over_https() {
        assert!(policy_reader(false, "https://desk.example.com", true));
        assert!(!policy_reader(false, "http://desk.example.com", true));
        assert!(!policy_reader(false, "https://desk.example.com", false));
        assert!(policy_reader(true, "http://desk.example.com", true));
        assert!(!policy_reader(true, "https://desk.example.com", false));
    }

    // --enroll outcomes (#1565): each kind of answer and failure gets one
    // plain sentence and the right exit code. Waiting for approval is not an
    // error.

    #[test]
    fn an_admitted_enroll_reports_success_and_exits_zero() {
        let outcome = register_answer_outcome(200, &serde_json::json!({"status": "approved"}));
        assert_eq!(outcome, EnrollOutcome::Admitted);
        let (message, code) = enroll_report(&outcome, "https://desk.example.com");
        assert_eq!(code, 0);
        assert!(message.contains("enrolled"));
    }

    #[test]
    fn waiting_for_approval_is_no_error_and_says_so() {
        let outcome = register_answer_outcome(200, &serde_json::json!({"status": "pending"}));
        assert_eq!(outcome, EnrollOutcome::Pending);
        let (message, code) = enroll_report(&outcome, "https://desk.example.com");
        assert_eq!(code, 0, "waiting for approval must not be an error");
        assert!(message.to_lowercase().contains("waiting"));
    }

    #[test]
    fn a_refused_token_reports_the_reason_and_exits_nonzero() {
        // Both the 403 status and a 200 with a rejected status mean a refused token.
        let from_status =
            register_answer_outcome(403, &serde_json::json!({"message": "token expired"}));
        let from_body =
            register_answer_outcome(200, &serde_json::json!({"status": "rejected", "message": "token expired"}));
        assert_eq!(from_status, EnrollOutcome::TokenRejected("token expired".to_owned()));
        assert_eq!(from_body, EnrollOutcome::TokenRejected("token expired".to_owned()));
        let (message, code) = enroll_report(&from_status, "https://desk.example.com");
        assert_eq!(code, 1);
        assert!(message.contains("token expired"), "the server's reason is shown: {message}");
    }

    #[test]
    fn another_computer_under_this_id_needs_an_administrator() {
        let outcome = register_answer_outcome(409, &serde_json::json!({"message": "already waiting"}));
        assert_eq!(outcome, EnrollOutcome::IdTaken("already waiting".to_owned()));
        let (message, code) = enroll_report(&outcome, "https://desk.example.com");
        assert_eq!(code, 1);
        assert!(message.to_lowercase().contains("administrator"));
    }

    #[test]
    fn an_untrusted_certificate_is_named_with_what_to_do() {
        let outcome =
            classify_send_detail("error sending request: invalid peer certificate: UnknownIssuer");
        assert!(matches!(outcome, EnrollOutcome::UntrustedCert(_)));
        let (message, code) = enroll_report(&outcome, "https://desk.example.com");
        assert_eq!(code, 1);
        assert!(message.contains("certificate") && message.contains("https://desk.example.com"));
        assert!(message.contains("trust store"), "an unknown issuer is fixed in the trust store: {message}");
    }

    #[test]
    fn a_certificate_problem_names_its_own_cause_and_fix() {
        // Only an unknown issuer is fixed in the trust store; an expired
        // certificate or one for another name needs a new certificate.
        let expired = enroll_report(
            &classify_send_detail("invalid peer certificate: Expired"),
            "https://desk.example.com",
        )
        .0;
        assert!(expired.contains("expired") && !expired.contains("trust store"), "{expired}");
        let wrong_name = enroll_report(
            &EnrollOutcome::UntrustedCert(
                "invalid peer certificate: NotValidForName".to_lowercase(),
            ),
            "https://desk.example.com",
        )
        .0;
        assert!(
            wrong_name.contains("different name") && !wrong_name.contains("trust store"),
            "{wrong_name}"
        );
    }

    #[test]
    fn an_unreachable_server_is_told_apart_from_a_certificate_problem() {
        let outcome = classify_send_detail("error sending request: connection refused (os error 111)");
        assert!(matches!(outcome, EnrollOutcome::Unreachable(_)));
        let (message, code) = enroll_report(&outcome, "https://desk.example.com");
        assert_eq!(code, 1);
        assert!(message.contains("could not reach") && message.contains("https://desk.example.com"));
    }

    #[test]
    fn an_outcome_survives_the_ipc_round_trip() {
        // The service stores an outcome; --enroll reads it back over the IPC.
        for outcome in [
            EnrollOutcome::Admitted,
            EnrollOutcome::Pending,
            EnrollOutcome::Nothing,
            EnrollOutcome::TokenRejected("token expired".to_owned()),
            EnrollOutcome::IdTaken("already waiting".to_owned()),
            EnrollOutcome::UntrustedCert("UnknownIssuer".to_owned()),
            EnrollOutcome::Unreachable("connection refused".to_owned()),
            EnrollOutcome::ServerError(502),
        ] {
            *LAST_ENROLL_OUTCOME.lock().unwrap() = Some(outcome.clone());
            let text = last_enroll_outcome_ipc().expect("an outcome is stored");
            assert_eq!(enroll_outcome_from_ipc(&text), Some(outcome));
        }
        // Nothing stored: the IPC answers empty, not a wrong outcome.
        *LAST_ENROLL_OUTCOME.lock().unwrap() = None;
        assert_eq!(last_enroll_outcome_ipc(), None);
        assert_eq!(enroll_outcome_from_ipc("not json"), None);
    }

    /// A re-run of --enroll on an enrolled computer takes the step that only
    /// checks the status, not the register. That path must still leave an
    /// outcome so the command does not time out (#1565).
    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn a_status_check_stores_the_outcome() {
        use std::io::{Read, Write};
        let _lock = crate::ipc::device_key_tests::lock();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let body = r#"{"status":"approved","device_token":"tok"}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        *LAST_ENROLL_OUTCOME.lock().unwrap() = None;
        let client = create_http_client_async_with_url(&base).await;
        check_enrollment_status(&client, &base, "1234567890123456").await;
        assert_eq!(
            *LAST_ENROLL_OUTCOME.lock().unwrap(),
            Some(EnrollOutcome::Admitted)
        );
    }

    /// A real send to a closed port is a genuine reqwest error, so the whole
    /// classify path (chain flattening included) returns Unreachable.
    #[cfg(not(target_os = "ios"))]
    #[tokio::test]
    async fn a_dead_address_classifies_as_unreachable() {
        // Bind then drop, so the port is closed but was ours a moment ago.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/devices/register", listener.local_addr().unwrap());
        drop(listener);
        let client = create_http_client_async_with_url(&url).await;
        let err = client.post(&url).send().await.unwrap_err();
        assert!(matches!(send_error_outcome(&err), EnrollOutcome::Unreachable(_)));
    }
}
