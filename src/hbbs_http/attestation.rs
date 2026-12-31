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
//! Any failure — including "can't say" — backs off, from five minutes up to
//! an hour. Only a finished proof or a no-chip report advances the daily
//! clock; a plain tick never does.
//!
//! The device key stays the identity and is never sealed to the chip; the
//! chip only vouches for it, and the device key goes into every proof.

use std::{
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
const TIMEOUT: Duration = Duration::from_secs(15);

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
}

impl Gate {
    /// Whether the attestation poll runs now: not inside a backoff, and at
    /// most every POLL_INTERVAL. Records the poll time when it says yes.
    fn poll_due(&mut self, now: Instant) -> bool {
        if self.backoff_until.map_or(false, |t| now < t) {
            return false;
        }
        if self.last_poll.map_or(false, |t| now.saturating_duration_since(t) < POLL_INTERVAL) {
            return false;
        }
        self.last_poll = Some(now);
        true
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
    }

    /// A failure (or "can't say"): wait longer next time, up to an hour.
    fn fail(&mut self, now: Instant) {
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
    if !GATE.lock().unwrap().poll_due(now) {
        return;
    }
    let recheck = RECHECK_WANTED.load(Ordering::Relaxed);
    let due = GATE.lock().unwrap().proof_due(now, recheck);
    if !due && !recheck_asked(base, device_id, token).await {
        return;
    }

    // A proof is due: now touch the chip.
    match open_chip() {
        ChipProbe::Have(chip) => {
            let ed25519_pub = Config::get_key_pair().1;
            if ed25519_pub.is_empty() {
                return;
            }
            if prove(base, device_id, token, chip.as_ref(), &ed25519_pub).await {
                RECHECK_WANTED.store(false, Ordering::Relaxed);
                GATE.lock().unwrap().mark_cycle(now);
            } else {
                GATE.lock().unwrap().fail(now);
            }
        }
        ChipProbe::SurelyNone => {
            if report_no_chip(base, device_id, token).await {
                RECHECK_WANTED.store(false, Ordering::Relaxed);
                GATE.lock().unwrap().mark_cycle(now);
            } else {
                GATE.lock().unwrap().fail(now);
            }
        }
        ChipProbe::CantSay => {
            // Report nothing; a busy or broken TPM is not "no chip". Try later.
            GATE.lock().unwrap().fail(now);
        }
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
async fn prove(base: &str, device_id: &str, token: &str, chip: &dyn ChipKey, ed25519_pub: &[u8]) -> bool {
    let Ok(att) = attestation::report_attestation(chip, device_id, ed25519_pub) else {
        log::debug!("the chip could not sign the binding");
        return false;
    };
    let report = json!({ "device_id": device_id, "platform_data": { "attestation": att } });
    if post_json(base, "/api/nd/attestation", device_id, token, &report).await.is_none() {
        return false;
    }
    let Some(challenge) = get_challenge(base, device_id, token).await else {
        return false;
    };
    let nonce = challenge.nonce;
    let Ok(signature) = attestation::answer_challenge(chip, device_id, ed25519_pub, &nonce) else {
        return false;
    };
    let answer = json!({ "nonce": nonce, "signature": signature });
    post_json(base, "/api/nd/attestation-challenge", device_id, token, &answer).await.is_some()
}

/// Reports that this computer has no security chip.
async fn report_no_chip(base: &str, device_id: &str, token: &str) -> bool {
    let report = json!({ "device_id": device_id, "platform_data": {} });
    post_json(base, "/api/nd/attestation", device_id, token, &report).await.is_some()
}

/// Whether an administrator asks for a fresh proof. The challenge that comes
/// with the answer stays unused; the server replaces it with the next one. A
/// server that can't say counts as no, and the next poll asks again.
async fn recheck_asked(base: &str, device_id: &str, token: &str) -> bool {
    get_challenge(base, device_id, token)
        .await
        .map_or(false, |challenge| challenge.recheck)
}

/// The server's answer to a request for a challenge.
struct Challenge {
    nonce: String,
    /// An administrator asked for a fresh proof
    recheck: bool,
}

/// GETs a fresh challenge, only when the answer is the server's (signed).
async fn get_challenge(base: &str, device_id: &str, token: &str) -> Option<Challenge> {
    let (nonce_bytes, nonce_text) = signed_answer::nonce();
    let url = format!("{base}/api/nd/attestation-challenge?nonce={nonce_text}");
    let client = http_client(&url).await?;
    let resp = client
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .timeout(TIMEOUT)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() || reqwest::Url::parse(&url).ok().as_ref() != Some(resp.url()) {
        log::debug!("attestation challenge HTTP {}", resp.status());
        return None;
    }
    let status = resp.status().as_u16();
    let (signature, signed_at) = signed_answer::read_signature(&resp);
    let text = resp.text().await.ok()?;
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
        return None;
    }
    let value: Value = serde_json::from_str(&text).ok()?;
    if value.get("device_id").and_then(Value::as_str) != Some(device_id) {
        return None;
    }
    let nonce = value.get("nonce")?.as_str().filter(|n| !n.is_empty())?;
    let recheck = value.get("recheck").and_then(Value::as_bool);
    Some(Challenge {
        nonce: nonce.to_owned(),
        recheck: recheck.unwrap_or(false),
    })
}

/// POSTs JSON with the device token, returning the status on a 2xx, else None.
async fn post_json(base: &str, path: &str, device_id: &str, token: &str, body: &Value) -> Option<u16> {
    let url = format!("{base}{path}");
    let client = http_client(&url).await?;
    match client
        .post(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .json(body)
        .timeout(TIMEOUT)
        .send()
        .await
    {
        Ok(resp) if reqwest::Url::parse(&url).ok().as_ref() != Some(resp.url()) => {
            log::debug!("attestation {path}: redirected");
            None
        }
        Ok(resp) if resp.status().is_success() => Some(resp.status().as_u16()),
        Ok(resp) => {
            log::debug!("attestation {path} HTTP {}", resp.status());
            None
        }
        Err(err) => {
            log::debug!("attestation {path} skipped: {err}");
            None
        }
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
    /// it. Its challenges say `recheck`; it keeps the first line and the
    /// authorization of every request.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    struct Server {
        api: String,
        recheck: std::sync::Arc<AtomicBool>,
        requests: std::sync::mpsc::Receiver<String>,
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    impl Server {
        fn start() -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            let recheck = std::sync::Arc::new(AtomicBool::new(false));
            let (sent, requests) = std::sync::mpsc::channel();
            let asked = recheck.clone();
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    assert!(request
                        .to_ascii_lowercase()
                        .contains("authorization: bearer device-token"));
                    let path = request.split(['?', ' ']).take(2).collect::<Vec<_>>();
                    let _ = sent.send(path.join(" "));
                    let body = json!({
                        "device_id": "123456789",
                        "nonce": "bm9uY2U=",
                        "recheck": asked.load(Ordering::Relaxed),
                    })
                    .to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
            Self {
                api,
                recheck,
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
    const CHALLENGE: &str = "GET /api/nd/attestation-challenge";

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn not_asked() -> ChipProbe {
        panic!("asked the chip")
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
        assert_eq!(server.requests(), [CHALLENGE]);

        server.recheck.store(true, Ordering::Relaxed);
        service_turn(not_asked).await;
        assert!(server.requests().is_empty(), "asked before the next poll");
        next_poll();
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [CHALLENGE, REPORT]);

        // The server took it back with the answer
        server.recheck.store(false, Ordering::Relaxed);
        next_poll();
        service_turn(not_asked).await;
        assert_eq!(server.requests(), [CHALLENGE]);

        // What the session host passes on needs no question
        take_recheck(true);
        take_recheck(false);
        next_poll();
        service_turn(|| ChipProbe::SurelyNone).await;
        assert_eq!(server.requests(), [REPORT]);
        assert!(!recheck_wanted());
        enrollment::clear_token();
    }
}
