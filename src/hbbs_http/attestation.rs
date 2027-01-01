//! Device verification with the security chip (#1465): the background
//! service proves its chip to the server over the device API.
//!
//! Only the installed service (SYSTEM / root) talks to the chip — the chip
//! key is machine-scoped, so a signed-in user cannot use it. A process that
//! is not the privileged service does nothing here.
//!
//! On Linux and macOS that is the root service with a loop of its own
//! ([`start_root_service`]), whoever is signed in. It uses the device token
//! that the session host hands it for the resource rules (resource_policy.rs),
//! which also brings an administrator's "Check now". The session host itself,
//! the `--server` process, never asks the chip, not even as root at the login
//! screen. NeoDesk Headless has only the one server process, which is root, so
//! there it is the shared sync loop's turn, as on Windows.
//!
//! The service has its own five-minute poll inside its loop, which starts
//! with the first tick that has a device token. On a poll it decides whether a
//! proof is due: at the service's start, once a day, or when an administrator
//! asked for one ("Check now"). The poll reads that from the challenge route
//! ([`recheck_asked`]), over HTTP as well. The device policy carries it too
//! (`note_recheck`), but the full app reads that only over HTTPS. Only when a
//! proof is due does the service touch the chip, so the TPM is opened at most
//! once a day plus on a Check now.
//!
//! The server wants a fresh proof after every new registration too, and may
//! refuse sessions until it has one. So a registration ([`note_registered`])
//! brings the next poll forward to within 20 seconds, at random, so that the
//! devices of a restarted server don't all come at once. The poll asks the
//! server as always, so a registration it doesn't count as new costs one
//! question and no use of the chip. While an administrator waits for a proof,
//! the heartbeat's answers do the same ([`note_heartbeat_answer`]). On Linux
//! and macOS the session host notices both and tells the root service with the
//! device token. A device that moved to another server, or has another ID or
//! key, starts anew: the proof of before was for another one.
//!
//! The chip probe has three outcomes: a chip, surely none (no chip in the
//! system), and can't say (a busy or broken chip, or a Mac without the option). Only "surely none" sends a
//! no-chip report; "can't say" reports nothing and tries again later, so a
//! busy TPM never flips the device to "reported without its chip".
//!
//! A proof is, in order so a first attestation binds before it is challenged:
//!
//!   1. POST the binding report      {api}/api/nd/attestation
//!   2. POST the chip's answer        {api}/api/nd/attestation-challenge
//!
//! What follows a failure depends on its reason ([`Failed`]). A chip that
//! can't be used and a refusal wait five minutes, then longer, up to an hour.
//! A server that can't be reached, or that has no key for this device yet, is
//! tried again with the device's next registration, and without one after ten
//! seconds, then longer, up to five minutes. While the server can't be reached
//! it is asked first, so those tries leave the chip alone. Only a finished
//! proof or a no-chip report advances the daily clock; a plain tick never does.
//!
//! The device key stays the identity and is never sealed to the chip; the
//! chip only vouches for it, and the device key goes into every proof.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use hbb_common::tokio;
use hbb_common::{config::Config, lazy_static, log};
use serde_json::{json, Value};

use super::{create_http_client_async_with_url, enrollment, signed_answer};
use crate::attestation::{self, ChipKey};

lazy_static::lazy_static! {
    static ref GATE: Mutex<Gate> = Mutex::new(Gate::default());
}

/// Set by the device-policy read when the server asks for a fresh proof, so
/// a "Check now" rides on an answer the app already fetches.
static RECHECK_WANTED: AtomicBool = AtomicBool::new(false);

/// Prove at the service's start, then once a day; a "Check now" brings the
/// next proof forward to the next poll.
const PROVE_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// The attestation poll, inside the shared loop that ticks far more often.
const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
const BACKOFF_START: Duration = Duration::from_secs(5 * 60);
const BACKOFF_MAX: Duration = Duration::from_secs(60 * 60);
/// The same for a server that can't be reached or has no key for the device
/// yet.
const RETRY_START: Duration = Duration::from_secs(10);
const RETRY_MAX: Duration = BACKOFF_START;
/// The code of the server's refusal while it has no key for the device: an app
/// that has just joined can be faster than its own registration. An older
/// server sends none, which counts as any other refusal.
const NO_KEY_CODE: &str = "no_device_key";
const TIMEOUT: Duration = Duration::from_secs(15);
/// Within what time the poll after a new registration runs, and its least
/// distance to the one before.
const SOON: Duration = Duration::from_secs(20);
/// How often that poll is repeated while the server gives no answer: its API
/// can take longer to be back than its ID server.
const SOON_TRIES: u32 = 5;

/// Why there is no proof.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Failed {
    /// The server can't be reached.
    NoConnection,
    /// The server has no key for this device yet.
    NoKey,
    /// The server refused for another reason, or the chip can't be used.
    Refused,
}

/// The gate that times the poll, the daily proof and the backoff. All its
/// decisions take `now`, so the tests can drive a fake clock.
#[derive(Default)]
struct Gate {
    /// When the service last finished a cycle (a proof or a no-chip report);
    /// None until the first in this process. Only a finished cycle sets it.
    last_cycle: Option<Instant>,
    /// When the attestation poll last ran — the five-minute gate.
    last_poll: Option<Instant>,
    /// Don't poll again before this, after a failure.
    backoff_until: Option<Instant>,
    /// The current wait after a failure; grows to BACKOFF_MAX.
    backoff: Duration,
    /// The wait after the last failure that is tried again soon; zero when the
    /// last try was none.
    retry: Duration,
    /// The server could not be reached: it is asked before the chip is.
    unreachable: bool,
    /// When the next poll runs that doesn't wait for POLL_INTERVAL.
    soon: Option<Instant>,
    /// How often that one may be repeated.
    soon_tries: u32,
    /// The server, ID and key all of this is about.
    device: Option<String>,
}

impl Gate {
    /// Whether the attestation poll runs now: not inside a backoff, and every
    /// POLL_INTERVAL, or earlier after a new registration. Records the poll
    /// time when it says yes.
    fn poll_due(&mut self, now: Instant) -> bool {
        if self.backoff_until.map_or(false, |t| now < t) {
            return false;
        }
        let soon = self.soon.map_or(false, |t| now >= t);
        let waits = |t| now.saturating_duration_since(t) < POLL_INTERVAL;
        if !soon && self.last_poll.map_or(false, waits) {
            return false;
        }
        self.last_poll = Some(now);
        self.soon = None;
        true
    }

    /// The device registered anew: the next poll runs after `delay`, which is
    /// at most SOON, but not right after the last one. A try that failed
    /// without a connection or a key waited for just this.
    fn registered(&mut self, now: Instant, delay: Duration) {
        let earliest = match self.last_poll {
            Some(t) if self.retry.is_zero() => t + SOON,
            _ => now,
        };
        let at = (now + delay).max(earliest);
        self.soon = Some(self.soon.map_or(at, |t| t.min(at)));
        self.soon_tries = SOON_TRIES;
    }

    /// The poll got its answer, or none: then the one after a registration is
    /// repeated. That is no failed proof and leaves the backoff alone.
    fn answered(&mut self, now: Instant, answered: bool) {
        if answered {
            self.soon_tries = 0;
        } else if self.soon_tries > 0 {
            self.soon_tries -= 1;
            self.soon = Some(now + SOON);
        }
    }

    /// Starts anew when `device` isn't the one from before.
    fn is_about(&mut self, device: String, now: Instant, delay: Duration) {
        if self.device.as_ref() == Some(&device) {
            return;
        }
        if self.device.is_some() {
            *self = Self {
                last_poll: Some(now),
                soon: Some(now + delay),
                ..Default::default()
            };
        }
        self.device = Some(device);
    }

    /// Whether a proof is due: never proved this process, a day since the
    /// last finished cycle, or an administrator asked for one.
    fn proof_due(&self, now: Instant, recheck: bool) -> bool {
        recheck || self.last_cycle.map_or(true, |t| now.saturating_duration_since(t) >= PROVE_INTERVAL)
    }

    /// A finished proof or no-chip report: advance the daily clock and clear
    /// the backoff. Only this sets last_cycle — never a plain tick.
    fn mark_cycle(&mut self, now: Instant) {
        self.last_cycle = Some(now);
        self.backoff = Duration::ZERO;
        self.backoff_until = None;
        self.end_retries();
    }

    fn end_retries(&mut self) {
        self.retry = Duration::ZERO;
        self.unreachable = false;
    }

    /// A failure: when to try again. `spread`, from 0 to 1, shortens a short
    /// wait by up to a fifth, so that the devices of a server that was gone
    /// don't all come back in the same second.
    fn failed(&mut self, now: Instant, why: Failed, spread: f64) {
        if why == Failed::Refused {
            return self.fail(now);
        }
        self.retry = if self.retry.is_zero() {
            RETRY_START
        } else {
            (self.retry * 2).min(RETRY_MAX)
        };
        self.unreachable = why == Failed::NoConnection;
        let at = now + self.retry.mul_f64(1.0 - spread / 5.0);
        // A registration that came during the try still counts
        self.soon = Some(self.soon.map_or(at, |t| t.min(at)));
    }

    /// A refusal, or a chip that can't be used (or "can't say"): wait longer
    /// next time, up to an hour.
    fn fail(&mut self, now: Instant) {
        self.end_retries();
        let step = if self.backoff.is_zero() {
            BACKOFF_START
        } else {
            (self.backoff * 2).min(BACKOFF_MAX)
        };
        self.backoff = step;
        self.backoff_until = Some(now + step);
    }
}

/// The device-policy read calls this with the server's recheck flag, so a
/// "Check now" is picked up without a challenge of our own each tick.
pub fn note_recheck(wanted: bool) {
    RECHECK_WANTED.store(wanted, Ordering::Relaxed);
}

/// In the session host: whether the root service is to be told of a "Check
/// now".
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn recheck_wanted() -> bool {
    RECHECK_WANTED.load(Ordering::Relaxed)
}

/// In the session host: the root service has heard of the "Check now". The
/// next device policy says so again while the server still waits for a proof.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn recheck_handed_over() {
    RECHECK_WANTED.store(false, Ordering::Relaxed);
}

/// In the root service: the session host passes a "Check now" on. It only
/// brings the next proof forward, to the next poll at the earliest.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn take_recheck(wanted: bool) {
    if wanted {
        RECHECK_WANTED.store(true, Ordering::Relaxed);
    }
}

/// In the session host on Linux and macOS: the root service has not heard yet
/// that the device registered anew, or that the server asks for a proof now.
#[cfg(any(target_os = "linux", target_os = "macos"))]
static REGISTERED: AtomicBool = AtomicBool::new(false);

/// The ID server took a new registration of this device, so it wants a fresh
/// proof. Called by the process that registers, which is the service itself on
/// Windows and with NeoDesk Headless.
pub(crate) fn note_registered() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if !crate::headless::ENABLED {
        REGISTERED.store(true, Ordering::Relaxed);
        return;
    }
    poll_soon();
}

/// The plain fields of a heartbeat's answer: with `prove_now` an administrator
/// waits for a proof. Every answer says so until the server has one. Anybody on
/// the way could add the field to an answer over HTTP, but it only makes the
/// service ask the server, whose answer to that is signed.
pub(crate) fn note_heartbeat_answer(fields: &HashMap<String, Value>) {
    if fields.get("prove_now") == Some(&Value::Bool(true)) {
        note_registered();
    }
}

/// In the service: brings the next poll forward.
pub(crate) fn poll_soon() {
    let mut gate = GATE.lock().unwrap();
    gate.registered(Instant::now(), random_delay());
}

/// For tests: whether the service heard of a new registration.
#[cfg(test)]
pub(crate) fn polls_soon() -> bool {
    GATE.lock().unwrap().soon.is_some()
}

/// For tests: no registration waits, neither here nor in the service.
#[cfg(test)]
pub(crate) fn forget_registration() {
    GATE.lock().unwrap().soon = None;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    REGISTERED.store(false, Ordering::Relaxed);
}

fn random_delay() -> Duration {
    SOON.mul_f64(random())
}

/// From 0 to 1.
fn random() -> f64 {
    hbb_common::rand::random()
}

/// In the session host: whether a new registration waits to be passed on.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn registration_waits() -> bool {
    REGISTERED.load(Ordering::Relaxed)
}

/// In the session host: takes the new registration to pass it on.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn take_registration() -> bool {
    REGISTERED.swap(false, Ordering::Relaxed)
}

/// In the session host: the root service did not get it, if `waits`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn hand_back_registration(waits: bool) {
    if waits {
        REGISTERED.store(true, Ordering::Relaxed);
    }
}

/// What a chip probe found.
enum ChipProbe {
    Have(Box<dyn ChipKey>),
    SurelyNone,
    CantSay,
}

/// The option that lets a Mac use its Secure Enclave. Off unless it is
/// "Y".
#[cfg(target_os = "macos")]
const OPTION_ALLOW_SEP: &str = "allow-sep-attestation";

/// Probe this machine's chip. A system without a chip arm says "can't say"
/// (report nothing), so it is never marked chip-less by mistake.
#[cfg(windows)]
fn open_chip() -> ChipProbe {
    use crate::attestation::windows::{tpm_presence, TpmChip, TpmPresence};
    // Whether there is a chip at all is the TPM Base Services' call, kept
    // apart from opening the provider (which can fail for a moment at boot or
    // when the TPM is busy). Only "not found" is surely no chip.
    if let TpmPresence::NotFound = tpm_presence() {
        return ChipProbe::SurelyNone;
    }
    // A chip is there, or TBS can't say yet: try to use it. A failed open is
    // never "no chip" — report nothing and retry.
    match TpmChip::open() {
        Ok(chip) => ChipProbe::Have(Box::new(chip)),
        Err(e) => {
            log::debug!("security chip present but not usable now: {e}");
            ChipProbe::CantSay
        }
    }
}

#[cfg(target_os = "macos")]
fn open_chip() -> ChipProbe {
    // Without the option the Enclave is not touched at all.
    // Read the same store `--option` writes (the service's Config), so the owner
    // can turn it on with `neodesk --option allow-sep-attestation Y`.
    if Config::get_option(OPTION_ALLOW_SEP) != "Y" {
        return ChipProbe::CantSay;
    }
    probed(attestation::macos::SepChip::open())
}

#[cfg(target_os = "linux")]
fn open_chip() -> ChipProbe {
    probed(attestation::linux::TpmChip::open())
}

/// An opened chip, surely none, or an error, which is never "no chip".
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn probed<C: ChipKey + 'static>(opened: Result<Option<C>, attestation::ChipError>) -> ChipProbe {
    match opened {
        Ok(Some(chip)) => ChipProbe::Have(Box::new(chip)),
        Ok(None) => ChipProbe::SurelyNone,
        Err(e) => {
            log::debug!("security chip not usable now: {e}");
            ChipProbe::CantSay
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn open_chip() -> ChipProbe {
    ChipProbe::CantSay
}

/// The sync loop's turn. A no-op unless this is the privileged service, the
/// five-minute poll is due, and a proof is due.
pub async fn sync() {
    // The root service asks the chip there (start_root_service)
    if cfg!(any(target_os = "linux", target_os = "macos")) && !crate::headless::ENABLED {
        return;
    }
    if crate::onboard::is_quick_support() || !crate::resource_control::is_elevated() {
        return;
    }
    let base = api_base();
    let device_id = Config::get_id();
    if base.is_empty() || device_id.is_empty() {
        return;
    }
    let stored = enrollment::StoredToken::load();
    let token = stored.usable_for(&device_id, &base);
    poll(&base, &device_id, token, open_chip).await;
}

/// Starts the root service's own poll.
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
    loop {
        service_turn(open_chip).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// One turn of the root service. It needs the device token from the session
/// host, an administrator's word for the server, and the device's key, which
/// it never makes here.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn service_turn(open_chip: impl FnOnce() -> ChipProbe) {
    let base = api_base();
    let device_id = Config::get_id();
    let stored = enrollment::StoredToken::load();
    let token = stored
        .usable_for(&device_id, &base)
        .filter(|_| crate::server_rights::granted())
        .filter(|_| Config::get_existing_key_pair().is_some());
    poll(&base, &device_id, token, open_chip).await;
}

/// Touches the chip and reports, if the poll and a proof are due. A tick
/// without a token doesn't count as a poll, so the first one after joining
/// proves at once.
async fn poll(
    base: &str,
    device_id: &str,
    token: Option<&str>,
    open_chip: impl FnOnce() -> ChipProbe,
) {
    let Some(token) = token else {
        return;
    };
    let now = Instant::now();
    let key = Config::get_existing_key_pair().unwrap_or_default().1;
    let device = format!("{base} {device_id} {}", hex::encode(key));
    let recheck = RECHECK_WANTED.load(Ordering::Relaxed);
    let (due, unreachable) = {
        let mut gate = GATE.lock().unwrap();
        gate.is_about(device, now, random_delay());
        if !gate.poll_due(now) {
            return;
        }
        (gate.proof_due(now, recheck), gate.unreachable)
    };
    if !due || unreachable {
        let asked = recheck_asked(base, device_id, token).await;
        let mut gate = GATE.lock().unwrap();
        match asked {
            Err(why) if unreachable => return gate.failed(Instant::now(), why, random()),
            _ => gate.answered(now, asked.is_ok()),
        }
        if !due && asked != Ok(true) {
            gate.end_retries();
            return;
        }
    }

    // A proof is due: now touch the chip.
    match open_chip() {
        ChipProbe::Have(chip) => {
            let ed25519_pub = Config::get_key_pair().1;
            if ed25519_pub.is_empty() {
                return;
            }
            finish(
                now,
                prove(base, device_id, token, chip.as_ref(), &ed25519_pub).await,
            );
        }
        ChipProbe::SurelyNone => finish(now, report_no_chip(base, device_id, token).await),
        ChipProbe::CantSay => {
            // Report nothing; a busy or broken TPM is not "no chip". Try later.
            GATE.lock().unwrap().fail(now);
        }
    }
}

/// What a proof or a no-chip report means for the next one.
fn finish(now: Instant, outcome: Result<(), Failed>) {
    let mut gate = GATE.lock().unwrap();
    match outcome {
        Ok(()) => {
            RECHECK_WANTED.store(false, Ordering::Relaxed);
            gate.mark_cycle(now);
        }
        // The try itself can take a while
        Err(why) => gate.failed(Instant::now(), why, random()),
    }
}

fn api_base() -> String {
    crate::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    )
    .trim_end_matches('/')
    .to_owned()
}

/// A proof: the binding report first (so a first attestation binds before it
/// is challenged), a fresh challenge, then the chip's answer.
async fn prove(
    base: &str,
    device_id: &str,
    token: &str,
    chip: &dyn ChipKey,
    ed25519_pub: &[u8],
) -> Result<(), Failed> {
    let att = attestation::report_attestation(chip, device_id, ed25519_pub).map_err(|_| {
        log::debug!("the chip could not sign the binding");
        Failed::Refused
    })?;
    let report = json!({ "device_id": device_id, "platform_data": { "attestation": att } });
    post_json(base, "/api/nd/attestation", device_id, token, &report).await?;
    let nonce = get_challenge(base, device_id, token).await?;
    let signature = attestation::answer_challenge(chip, device_id, ed25519_pub, &nonce)
        .map_err(|_| Failed::Refused)?;
    let answer = json!({ "nonce": nonce, "signature": signature });
    post_json(
        base,
        "/api/nd/attestation-challenge",
        device_id,
        token,
        &answer,
    )
    .await
}

/// Reports that this computer has no security chip.
async fn report_no_chip(base: &str, device_id: &str, token: &str) -> Result<(), Failed> {
    let report = json!({ "device_id": device_id, "platform_data": {} });
    post_json(base, "/api/nd/attestation", device_id, token, &report).await
}

/// Whether the server wants a fresh proof, for an administrator or after a new
/// registration. `check=1` asks for that alone: the server makes no challenge,
/// so one that is being answered stays good.
async fn recheck_asked(base: &str, device_id: &str, token: &str) -> Result<bool, Failed> {
    let answer = get_signed(base, "check=1&", device_id, token).await?;
    answer
        .get("recheck")
        .and_then(Value::as_bool)
        .ok_or(Failed::Refused)
}

/// GETs a fresh challenge and returns its nonce.
async fn get_challenge(base: &str, device_id: &str, token: &str) -> Result<String, Failed> {
    let answer = get_signed(base, "", device_id, token).await?;
    match answer.get("nonce").and_then(Value::as_str) {
        Some(nonce) if !nonce.is_empty() => Ok(nonce.to_owned()),
        _ => Err(Failed::Refused),
    }
}

/// GETs the challenge route, and returns the answer only when it is the
/// server's (signed).
async fn get_signed(
    base: &str,
    query: &str,
    device_id: &str,
    token: &str,
) -> Result<Value, Failed> {
    let (nonce_bytes, nonce_text) = signed_answer::nonce();
    let url = format!("{base}/api/nd/attestation-challenge?{query}nonce={nonce_text}");
    let client = http_client(&url).await.ok_or(Failed::NoConnection)?;
    let request = client.get(&url);
    let resp = send(request, &url, device_id, token).await?;
    let status = resp.status().as_u16();
    let (signature, signed_at) = signed_answer::read_signature(&resp);
    let text = resp.text().await.map_err(|_| Failed::NoConnection)?;
    if !signed_answer::trusted(
        signed_answer::Kind::AttestationChallenge,
        device_id,
        &nonce_bytes,
        b"",
        status,
        &signature,
        &signed_at,
        text.as_bytes(),
    ) {
        log::warn!("attestation challenge not signed by the server; ignoring it");
        return Err(Failed::Refused);
    }
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(|value| value.get("device_id").and_then(Value::as_str) == Some(device_id))
        .ok_or(Failed::Refused)
}

/// POSTs JSON with the device token.
async fn post_json(
    base: &str,
    path: &str,
    device_id: &str,
    token: &str,
    body: &Value,
) -> Result<(), Failed> {
    let url = format!("{base}{path}");
    let client = http_client(&url).await.ok_or(Failed::NoConnection)?;
    send(client.post(&url).json(body), &url, device_id, token)
        .await
        .map(|_| ())
}

/// Sends a request with the device token and returns a 2xx answer, or why
/// there is none.
async fn send(
    request: reqwest::RequestBuilder,
    url: &str,
    device_id: &str,
    token: &str,
) -> Result<reqwest::Response, Failed> {
    let resp = request
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            log::debug!("attestation skipped: {err}");
            Failed::NoConnection
        })?;
    if reqwest::Url::parse(url).ok().as_ref() != Some(resp.url()) {
        log::debug!("attestation: redirected");
        return Err(Failed::Refused);
    }
    let status = resp.status().as_u16();
    if resp.status().is_success() {
        return Ok(resp);
    }
    let why = refusal(status, &resp.text().await.unwrap_or_default());
    log::debug!("attestation HTTP {status}: {why:?}");
    Err(why)
}

/// What an answer that is no 2xx means. 502, 503 and 504 come from a proxy
/// whose server is away, or from a server that is still starting.
fn refusal(status: u16, body: &str) -> Failed {
    let code = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|body| body.get("code")?.as_str().map(str::to_owned));
    match status {
        502..=504 => Failed::NoConnection,
        400 if code.as_deref() == Some(NO_KEY_CODE) => Failed::NoKey,
        _ => Failed::Refused,
    }
}

/// A client that insists on TLS for an https server, as the policy reads do.
async fn http_client(url: &str) -> Option<reqwest::Client> {
    if url.to_ascii_lowercase().starts_with("https://") {
        super::create_http_client_async_with_url_strict(url)
            .await
            .map_err(|err| log::warn!("attestation TLS: {err}"))
            .ok()
    } else {
        Some(create_http_client_async_with_url(url).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use hbb_common::tokio;

    // A fake clock: a base instant we add offsets to, so the daily and poll
    // gates can be driven without sleeping.
    fn at(base: Instant, secs: u64) -> Instant {
        base + Duration::from_secs(secs)
    }

    #[test]
    fn proves_at_start_then_daily_not_on_every_tick() {
        let t0 = Instant::now();
        let mut g = Gate::default();

        // Start: the poll is due and a proof is due; a finished proof marks
        // the cycle.
        assert!(g.poll_due(t0));
        assert!(g.proof_due(t0, false));
        g.mark_cycle(t0);

        // A day of five-minute ticks: the poll runs, but no proof is due, and
        // because a plain tick never marks the cycle the daily clock still
        // counts from the start.
        let mut tick = 300;
        while tick < 24 * 3600 {
            let now = at(t0, tick);
            assert!(g.poll_due(now), "poll should run at {tick}s");
            assert!(!g.proof_due(now, false), "no proof should be due at {tick}s");
            tick += 300;
        }

        // Just past a day: a proof is due again.
        let day = at(t0, 24 * 3600 + 300);
        assert!(g.poll_due(day));
        assert!(g.proof_due(day, false));
        g.mark_cycle(day);
        assert!(!g.proof_due(at(t0, 24 * 3600 + 600), false));
    }

    #[test]
    fn poll_is_five_minutes_not_every_tick() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        assert!(g.poll_due(t0));
        // A tick a few seconds later must not poll.
        assert!(!g.poll_due(at(t0, 5)));
        assert!(!g.poll_due(at(t0, 299)));
        // Five minutes on, it polls again.
        assert!(g.poll_due(at(t0, 300)));
    }

    #[test]
    fn check_now_forces_a_proof_between_daily_ones() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        g.mark_cycle(t0); // just proved, so not daily-due
        assert!(!g.proof_due(at(t0, 600), false));
        // An administrator's Check now makes a proof due anyway.
        assert!(g.proof_due(at(t0, 600), true));
    }

    #[test]
    fn a_failure_backs_off_then_recovers() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        assert!(g.poll_due(t0));
        g.fail(t0);
        // Inside the backoff the poll does not run, even past five minutes.
        assert!(!g.poll_due(at(t0, 200)));
        assert!(!g.poll_due(at(t0, BACKOFF_START.as_secs() - 1)));
        // After the backoff it polls again.
        assert!(g.poll_due(at(t0, BACKOFF_START.as_secs() + 1)));
        // Repeated failures grow the wait to at most an hour.
        for _ in 0..10 {
            g.fail(at(t0, BACKOFF_START.as_secs() + 1));
        }
        assert_eq!(g.backoff, BACKOFF_MAX);
        // A finished cycle clears the backoff.
        g.mark_cycle(at(t0, 10_000));
        assert!(g.backoff.is_zero() && g.backoff_until.is_none());
    }

    /// A server on plain HTTP for the root service, with a device that joined
    /// it. It wants a fresh proof while `recheck` is set, and is not back yet
    /// while `down` is. With `refusal` it answers a report with 400 and this
    /// body. It keeps what every request asked for.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct Server {
        api: String,
        recheck: std::sync::Arc<AtomicBool>,
        down: std::sync::Arc<AtomicBool>,
        refusal: std::sync::Arc<Mutex<Option<&'static str>>>,
        requests: std::sync::mpsc::Receiver<String>,
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Server {
        fn start() -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            let recheck = std::sync::Arc::new(AtomicBool::new(false));
            let down = std::sync::Arc::new(AtomicBool::new(false));
            let (sent, requests) = std::sync::mpsc::channel();
            let refusal = std::sync::Arc::new(Mutex::new(None::<&'static str>));
            let (asked, away, refused) = (recheck.clone(), down.clone(), refusal.clone());
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    assert!(request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer device-token"));
                    // Without the nonce for the signature, which always differs
                    let line = request.split(" HTTP/").next().unwrap();
                    let line = line.split("nonce=").next().unwrap();
                    let _ = sent.send(line.trim_end_matches(['?', '&']).to_owned());
                    let recheck = asked.load(Ordering::Relaxed);
                    let mut body = json!({ "device_id": "123456789", "recheck": recheck });
                    if !line.contains("check=1") {
                        body["nonce"] = json!("bm9uY2U=");
                    }
                    let mut body = body.to_string();
                    let status = if away.load(Ordering::Relaxed) {
                        "503 Service Unavailable"
                    } else if let Some(why) =
                        refused.lock().unwrap().filter(|_| line.starts_with("POST"))
                    {
                        body = why.to_owned();
                        "400 Bad Request"
                    } else {
                        "200 OK"
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Config::set_option("api-server".to_owned(), api.clone());
            Config::set_option("key".to_owned(), String::new());
            Config::set_id("123456789");
            let _ = Config::get_key_pair();
            enrollment::clear_token();
            *GATE.lock().unwrap() = Gate::default();
            RECHECK_WANTED.store(false, Ordering::Relaxed);
            REGISTERED.store(false, Ordering::Relaxed);
            Self {
                api,
                recheck,
                down,
                refusal,
                requests,
            }
        }

        /// What came in since the last look. A turn waits for its answers, so
        /// everything it sent is here.
        fn requests(&self) -> Vec<String> {
            self.requests.try_iter().collect()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const REPORT: &str = "POST /api/nd/attestation";
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const CHECK: &str = "GET /api/nd/attestation-challenge?check=1";
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const CHALLENGE: &str = "GET /api/nd/attestation-challenge";
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const ANSWER: &str = "POST /api/nd/attestation-challenge";

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn not_asked() -> ChipProbe {
        panic!("asked the chip")
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_chip() -> ChipProbe {
        ChipProbe::Have(Box::new(crate::attestation::tests::SoftChip::new("tpm")))
    }

    /// The poll that doesn't wait for its five minutes is due, if there is one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn time_passes() {
        let mut gate = GATE.lock().unwrap();
        gate.soon = gate.soon.map(|_| Instant::now());
    }

    /// The first proof after joining can be faster than the registration of
    /// the device's key. A server that says so is tried again soon, one that
    /// only refuses, as older ones do, after five minutes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_proof_before_the_key_is_registered_is_repeated_soon() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        let server = Server::start();
        enrollment::store_token("device-token", "123456789", &server.api);

        *server.refusal.lock().unwrap() = Some(r#"{"error":"no key","code":"no_device_key"}"#);
        service_turn(a_chip).await;
        assert_eq!(server.requests(), [REPORT]);
        {
            let gate = GATE.lock().unwrap();
            assert!(gate.backoff_until.is_none());
            let wait = gate.soon.unwrap().saturating_duration_since(Instant::now());
            assert!(wait <= RETRY_START && wait >= RETRY_START / 2, "{wait:?}");
        }
        service_turn(not_asked).await;
        assert!(server.requests().is_empty(), "at once");

        *server.refusal.lock().unwrap() = None;
        time_passes();
        service_turn(a_chip).await;
        assert_eq!(server.requests(), [REPORT, CHALLENGE, ANSWER]);
        assert!(GATE.lock().unwrap().retry.is_zero());

        *GATE.lock().unwrap() = Gate::default();
        *server.refusal.lock().unwrap() = Some(r#"{"error":"no key"}"#);
        service_turn(a_chip).await;
        assert_eq!(server.requests(), [REPORT]);
        poll_soon();
        time_passes();
        service_turn(not_asked).await;
        assert!(server.requests().is_empty(), "an older server");
        assert_eq!(GATE.lock().unwrap().backoff, BACKOFF_START);
        enrollment::clear_token();
    }

    /// While the server can't be reached it is asked again soon, and the chip
    /// only once it answers. A chip that can't be used waits five minutes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_server_out_of_reach_is_asked_before_the_chip() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        let server = Server::start();
        enrollment::store_token("device-token", "123456789", &server.api);

        server.down.store(true, Ordering::Relaxed);
        service_turn(a_chip).await;
        assert_eq!(server.requests(), [REPORT]);
        for wait in [RETRY_START, RETRY_START * 2] {
            assert_eq!(GATE.lock().unwrap().retry, wait);
            time_passes();
            service_turn(not_asked).await;
            assert_eq!(server.requests(), [CHECK]);
        }
        server.down.store(false, Ordering::Relaxed);
        time_passes();
        service_turn(a_chip).await;
        assert_eq!(server.requests(), [CHECK, REPORT, CHALLENGE, ANSWER]);

        *GATE.lock().unwrap() = Gate::default();
        service_turn(|| ChipProbe::CantSay).await;
        poll_soon();
        time_passes();
        service_turn(not_asked).await;
        assert!(server.requests().is_empty());
        assert_eq!(GATE.lock().unwrap().backoff, BACKOFF_START);
        enrollment::clear_token();
    }

    /// Nobody listens at the server's address, as before the network is up.
    #[tokio::test]
    async fn a_refused_connection_is_none() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let base = format!("http://127.0.0.1:{port}");
        let asked = recheck_asked(&base, "123456789", "device-token").await;
        assert_eq!(asked, Err(Failed::NoConnection));
        let reported = report_no_chip(&base, "123456789", "device-token").await;
        assert_eq!(reported, Err(Failed::NoConnection));
    }

    /// The root service proves the chip by itself, not before it has the token
    /// the session host hands it and an administrator's word, and then at once.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn the_first_tick_with_a_token_proves_at_once() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let server = Server::start();

        {
            let _allowed = crate::server_rights::test_granted(true);
            service_turn(not_asked).await;
        }
        // The same for the shared sync loop's turn, which only the service has
        poll(&server.api, "123456789", None, not_asked).await;
        enrollment::store_token("device-token", "123456789", &server.api);
        {
            let _withheld = crate::server_rights::test_granted(false);
            service_turn(not_asked).await;
        }
        assert!(server.requests().is_empty());

        let _allowed = crate::server_rights::test_granted(true);
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [REPORT]);
        // From then on every five minutes
        service_turn(not_asked).await;
        assert!(server.requests().is_empty());
        enrollment::clear_token();
    }

    /// A "Check now" arrives over HTTP, where the full app reads no device
    /// policy, and only it brings a second proof on the same day.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn check_now_arrives_over_http_without_the_device_policy() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        let server = Server::start();
        assert!(!crate::hbbs_http::neodesk::policy_reader(
            false,
            &server.api,
            true
        ));
        enrollment::store_token("device-token", "123456789", &server.api);
        let next_poll = || GATE.lock().unwrap().last_poll = None;
        GATE.lock().unwrap().mark_cycle(Instant::now());

        service_turn(not_asked).await;
        assert_eq!(server.requests(), [CHECK]);

        server.recheck.store(true, Ordering::Relaxed);
        service_turn(not_asked).await;
        assert!(server.requests().is_empty(), "asked before the next poll");
        next_poll();
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [CHECK, REPORT]);

        // The server took it back with the answer
        server.recheck.store(false, Ordering::Relaxed);
        next_poll();
        service_turn(not_asked).await;
        assert_eq!(server.requests(), [CHECK]);

        // What the session host passes on needs no question
        take_recheck(true);
        take_recheck(false);
        next_poll();
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [REPORT]);
        assert!(!recheck_wanted());
        enrollment::clear_token();
    }

    #[test]
    fn a_new_registration_brings_the_poll_forward() {
        let t0 = Instant::now();
        for delay in [0, 7, 20] {
            let mut g = Gate::default();
            assert!(g.poll_due(t0));
            g.mark_cycle(t0);
            g.registered(at(t0, 100), Duration::from_secs(delay));
            assert!(delay == 0 || !g.poll_due(at(t0, 99 + delay)));
            assert!(g.poll_due(at(t0, 100 + delay)));
            // Once, and only the poll: what is due the server says
            assert!(!g.poll_due(at(t0, 130 + delay)));
            assert!(!g.proof_due(at(t0, 100 + delay), false));
        }

        // Right after a poll it waits, but never beyond the 20 seconds, and
        // more registrations don't put it off
        let mut g = Gate::default();
        assert!(g.poll_due(t0));
        g.registered(at(t0, 1), Duration::ZERO);
        g.registered(at(t0, 15), Duration::from_secs(20));
        assert!(!g.poll_due(at(t0, 19)));
        assert!(g.poll_due(at(t0, 20)));

        for _ in 0..1000 {
            assert!(random_delay() <= SOON);
        }
    }

    #[test]
    fn after_a_refusal_or_a_failed_chip_a_registration_changes_nothing() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        assert!(g.poll_due(t0));
        g.failed(t0, Failed::Refused, 1.0);
        g.registered(at(t0, 10), Duration::ZERO);
        assert!(!g.poll_due(at(t0, BACKOFF_START.as_secs() - 1)));
        assert_eq!(g.backoff, BACKOFF_START);
        assert!(g.poll_due(at(t0, BACKOFF_START.as_secs())));
        g.failed(at(t0, BACKOFF_START.as_secs()), Failed::Refused, 1.0);
        assert_eq!(g.backoff, BACKOFF_START * 2);
    }

    #[test]
    fn without_a_connection_or_a_key_the_next_try_is_soon() {
        let t0 = Instant::now();
        for why in [Failed::NoConnection, Failed::NoKey] {
            // The spread shortens each wait by up to a fifth
            for (spread, waits) in [
                (0.0, [10, 20, 40, 80, 160, 300, 300]),
                (1.0, [8, 16, 32, 64, 128, 240, 240]),
            ] {
                let mut g = Gate::default();
                assert!(g.poll_due(t0));
                let mut now = 0;
                for wait in waits {
                    g.failed(at(t0, now), why, spread);
                    assert!(!g.poll_due(at(t0, now + wait - 1)), "{why:?} {wait}");
                    now += wait;
                    assert!(g.poll_due(at(t0, now)), "{why:?} {wait}");
                }
                // A refusal is none of these
                g.failed(at(t0, now), Failed::Refused, spread);
                assert!(!g.poll_due(at(t0, now + 299)));
                assert!(g.poll_due(at(t0, now + 300)));
                // And after a proof the waits start over
                g.failed(at(t0, now + 300), why, spread);
                g.mark_cycle(at(t0, now + 300));
                g.failed(at(t0, now + 300), why, 0.0);
                assert_eq!(g.retry, RETRY_START);
            }
        }
        // Not all devices of a server take the same wait
        let spreads: Vec<f64> = (0..20).map(|_| random()).collect();
        assert!(spreads.iter().all(|s| (0.0..=1.0).contains(s)));
        assert!(spreads.iter().any(|s| *s != spreads[0]));
    }

    #[test]
    fn without_a_connection_or_a_key_a_registration_brings_the_next_try() {
        let t0 = Instant::now();
        for why in [Failed::NoConnection, Failed::NoKey] {
            let mut g = Gate::default();
            assert!(g.poll_due(t0));
            for _ in 0..6 {
                g.failed(t0, why, 0.0);
                g.soon = None;
            }
            g.failed(t0, why, 0.0);
            assert_eq!(g.retry, RETRY_MAX);
            // Also right after the last try
            g.registered(at(t0, 1), Duration::from_secs(7));
            assert!(!g.poll_due(at(t0, 7)));
            assert!(g.poll_due(at(t0, 8)));
            // One that comes during a try isn't lost when the try fails
            g.registered(at(t0, 9), Duration::from_secs(7));
            g.failed(at(t0, 12), why, 0.0);
            assert!(!g.poll_due(at(t0, 15)));
            assert!(g.poll_due(at(t0, 16)));
        }
    }

    #[test]
    fn the_server_says_with_a_code_that_it_has_no_key() {
        let no_key = r#"{"error":"device has no registered identity key","code":"no_device_key"}"#;
        assert_eq!(refusal(400, no_key), Failed::NoKey);
        // An older server, and every other refusal
        for (status, body) in [
            (400, r#"{"error":"device has no registered identity key"}"#),
            (400, r#"{"error":"invalid JSON","code":"another"}"#),
            (400, r#"{"code":7}"#),
            (400, "no_device_key"),
            (401, no_key),
            (403, ""),
            (404, "{}"),
            (500, r#"{"error":"Internal server error"}"#),
        ] {
            assert_eq!(refusal(status, body), Failed::Refused, "{status} {body}");
        }
        for status in [502, 503, 504] {
            assert_eq!(refusal(status, "<html>"), Failed::NoConnection);
        }
    }

    #[test]
    fn a_server_that_is_not_back_yet_is_asked_again() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        // The usual poll isn't repeated
        assert!(g.poll_due(t0));
        g.answered(t0, false);
        assert!(!g.poll_due(at(t0, 299)));

        g.registered(at(t0, 100), Duration::ZERO);
        let mut now = 100;
        for _ in 0..=SOON_TRIES {
            assert!(g.poll_due(at(t0, now)));
            g.answered(at(t0, now), false);
            assert!(!g.poll_due(at(t0, now + 19)));
            now += 20;
        }
        assert!(!g.poll_due(at(t0, now)), "asked for ever");
        assert!(g.backoff_until.is_none());
    }

    #[test]
    fn another_server_or_key_starts_anew() {
        let t0 = Instant::now();
        let mut g = Gate::default();
        let soon = Duration::from_secs(9);
        g.is_about("a".to_owned(), t0, soon);
        assert!(g.poll_due(t0), "the first one waits for nothing");
        g.fail(t0);
        g.mark_cycle(t0);
        g.is_about("a".to_owned(), at(t0, 50), soon);
        assert!(!g.proof_due(at(t0, 60), false));

        g.is_about("b".to_owned(), at(t0, 60), soon);
        assert!(!g.poll_due(at(t0, 68)));
        assert!(g.poll_due(at(t0, 69)));
        assert!(g.proof_due(at(t0, 69), false));
    }

    /// The server asks for a proof after a registration: the poll that learns
    /// of it stores no challenge there, the proof fetches one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_proof_after_a_registration_fetches_one_challenge() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        let server = Server::start();
        enrollment::store_token("device-token", "123456789", &server.api);
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [REPORT]);

        server.recheck.store(true, Ordering::Relaxed);
        server.down.store(true, Ordering::Relaxed);
        time_passes();
        service_turn(not_asked).await;
        assert!(server.requests().is_empty(), "nobody registered");
        poll_soon();
        service_turn(not_asked).await;
        assert!(server.requests().is_empty(), "right after the last poll");
        time_passes();
        service_turn(not_asked).await;
        assert_eq!(server.requests(), [CHECK]);

        server.down.store(false, Ordering::Relaxed);
        time_passes();
        service_turn(a_chip).await;
        assert_eq!(server.requests(), [CHECK, REPORT, CHALLENGE, ANSWER]);
        time_passes();
        service_turn(not_asked).await;
        assert!(server.requests().is_empty());
        enrollment::clear_token();
    }

    /// A NAT that gives the device a new port with every heartbeat makes the
    /// server ask for its key each time. For the port alone the server wants no
    /// proof, so the chip is left alone; for a new address, a new key or after
    /// a silence it does (TestNewRegistrationAsksForAFreshProof there).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_new_nat_port_alone_makes_no_proof_due() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        let server = Server::start();
        enrollment::store_token("device-token", "123456789", &server.api);
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [REPORT]);
        let registers = || {
            poll_soon();
            GATE.lock().unwrap().soon = Some(Instant::now());
        };

        for _ in 0..5 {
            registers();
            service_turn(not_asked).await;
            assert_eq!(server.requests(), [CHECK]);
        }
        server.recheck.store(true, Ordering::Relaxed);
        registers();
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [CHECK, REPORT]);
        enrollment::clear_token();
    }

    /// Only `prove_now: true` counts, and on Linux and macOS it waits for the
    /// session host to pass it on.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_heartbeat_asks_for_a_proof() {
        let _turn = crate::ipc::device_key_tests::lock();
        forget_registration();
        let heartbeat = |answer: Value| {
            note_heartbeat_answer(&serde_json::from_value(answer).unwrap());
            take_registration()
        };
        assert!(!heartbeat(json!({ "sysinfo": true })));
        assert!(!heartbeat(json!({ "prove_now": false })));
        assert!(!heartbeat(json!({ "prove_now": "true" })));
        assert!(heartbeat(json!({ "prove_now": true })));
        assert!(!polls_soon(), "the session host has no poll of its own");
    }

    /// The server repeats `prove_now` with every heartbeat, here every 15
    /// seconds, until it has the proof.
    #[test]
    fn a_repeated_prove_now_neither_puts_the_poll_off_nor_ends_a_backoff() {
        let t0 = Instant::now();
        let polls = |prove_now: bool, delay: u64, fails: Option<Failed>| {
            let mut g = Gate::default();
            assert!(g.poll_due(t0));
            g.mark_cycle(t0);
            let mut polls = Vec::new();
            for second in 100..1000 {
                let now = at(t0, second);
                if prove_now && second % 15 == 10 {
                    g.registered(now, Duration::from_secs(delay));
                }
                if g.poll_due(now) {
                    polls.push(second);
                    if let Some(why) = fails {
                        g.failed(now, why, 0.0);
                    }
                }
            }
            polls
        };
        // Without it every five minutes
        assert_eq!(polls(false, 0, None), [300, 600, 900]);
        // With it within 20 seconds, however often it is repeated
        assert_eq!(polls(true, 0, None)[0], 100);
        assert_eq!(polls(true, 20, None)[0], 120);
        // After a refusal the backoff counts, 5 and then 10 minutes
        assert_eq!(polls(true, 0, Some(Failed::Refused)), [100, 400]);
        // Without a key or a connection each one brings the next try
        assert_eq!(
            polls(true, 0, Some(Failed::NoKey))[..4],
            [100, 110, 115, 130]
        );
    }
}
