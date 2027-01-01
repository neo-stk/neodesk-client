//! Sealing the rule reads and their reports (neodeskapp/neodesk#1297): the
//! resource policy, the device policy and the recording rule, and the resource
//! policy's reports. A server that seals these takes them in a format-2
//! envelope on a channel of their own, so their content is private on the way,
//! not only signed (hbbs_http/signed_answer.rs).
//!
//! The device-sequence owner (the heartbeat sealer) seals on the device
//! channel; the Linux and macOS background service, which holds the device key
//! but not that sequence, seals on the **service channel** with a count of its
//! own (telemetry::SERVICE_CHANNEL). The channel and its sequence are the
//! server's contract from docs/hybrid-encryption.md ("The service channel").
//!
//! A sealed answer is authenticated by the seal: `telemetry::open_response`
//! verifies the server's signing key over it before it decrypts, so the
//! reader skips the `signed_answer::trusted` step on that branch and reads the
//! opened body straight. The Bearer token header is not sealed, so a sealed
//! read goes straight to the API server over https, never the ID server's
//! proxy.

use std::{collections::HashSet, sync::Mutex, time::Duration};

use hbb_common::{
    anyhow::{anyhow, bail},
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::Config,
    lazy_static, log, tokio, ResultType,
};
use serde_json::{json, Value};

use super::{neodesk, poll, sealed_calls::NoKey, signed_answer::Kind};
use crate::telemetry_hybrid::{Call, Channel};

lazy_static::lazy_static! {
    /// The rule kinds this process holds in force (known to seal, but no key
    /// or a refused seal), so each logs why only once until it reads again.
    static ref HELD: Mutex<HashSet<&'static str>> = Mutex::new(HashSet::new());
}

/// What a sealed rule read came to.
pub enum Read {
    /// Opened and authenticated by the seal: the inner HTTP status and body.
    /// The caller parses and applies it, and notes the body's flag.
    Opened { status: u16, body: String },
    /// The server was reached but seals these calls and wouldn't or couldn't
    /// here (no key, a refused envelope, an unsealed answer): keep the last
    /// rules in force, never read unsealed.
    Hold,
    /// No answer from the server at all — a connection or DNS failure, a
    /// timeout, a redirect to a sign-in page, or a 5xx from something in
    /// front: behave as an unreachable server does today (the last rule keeps
    /// its own fifteen-minute window, no longer).
    Unreachable,
    /// Read it unsealed and signed as before: this server isn't known to seal
    /// (no mark and no first-read hint), or a first sealed read was refused
    /// and the app falls back once so a forged hint can't cut it off.
    Unsealed,
}

/// Why a read opened no answer: when to ask again, and the words for the log.
#[derive(Debug, PartialEq)]
pub(crate) struct Why {
    pub failed: poll::Failed,
    pub text: String,
}

impl Why {
    fn new(failed: poll::Failed, text: impl ToString) -> Self {
        Self { failed, text: text.to_string() }
    }
}

/// When to ask again after a read that opened no answer.
pub(crate) fn failed(why: Option<Why>) -> poll::Failed {
    why.map_or(poll::Failed::Refused, |why| why.failed)
}

/// Whether a telemetry-key fetch reached the server. A key or a 404 is an
/// answer; so are the errors that mean the server replied — busy (429), a
/// refused or lesser key ([`NoKey`], e.g. a server set back to before the
/// hybrid key), and the 404 answered while a signed key is remembered. A 5xx,
/// a transport failure and an answer that isn't JSON are not an answer, and
/// the read then behaves as an unreachable server does today, not a hold.
fn key_reached(result: &ResultType<Option<neodesk::SealingKey>>) -> bool {
    match result {
        Ok(_) => true,
        Err(err) => {
            err.downcast_ref::<NoKey>().is_some()
                || err.to_string().contains(neodesk::ANSWERED_WITHOUT_KEY)
        }
    }
}

/// The channel this process seals a rule read on: the device channel when it
/// seals the heartbeats (it owns the device sequence), else the service
/// channel with a count of its own — the Linux and macOS background service,
/// which holds the device key but not that sequence.
fn channel() -> Channel {
    if crate::common::seals_neodesk_requests() {
        Channel::App
    } else {
        Channel::Service
    }
}

/// Reads or reports a rule, sealed when this server seals these calls, or says
/// to read it the old way. `url` carries the nonce, so a sealed answer is
/// signed too and its body names the capability. `body` is the request body,
/// None for a GET. `token` is the device token. `limit` bounds the whole
/// sealed read — the key fetch, the turn behind a heartbeat, the send and the
/// second try — so a session that reads the recording rule as it starts never
/// waits longer than it does today; past it the last rules stay in force.
pub async fn read(
    kind: Kind,
    url: &str,
    method: &str,
    body: Option<String>,
    token: &str,
    limit: Duration,
) -> Read {
    read_or_why(kind, url, method, body, token, limit).await.0
}

/// [`read`], and why it opened no answer, None when it did.
pub(crate) async fn read_or_why(
    kind: Kind,
    url: &str,
    method: &str,
    body: Option<String>,
    token: &str,
    limit: Duration,
) -> (Read, Option<Why>) {
    match tokio::time::timeout(limit, read_inner(kind, url, method, body, token, limit)).await {
        Ok((read, why)) => (read, why),
        Err(_) => {
            // No answer within the caller's limit: an unreachable server, as
            // today — not a hold.
            log::debug!("the sealed {} read did not finish in time", kind.label());
            let why = Why::new(poll::Failed::NoConnection, "the server didn't answer in time");
            (Read::Unreachable, Some(why))
        }
    }
}

async fn read_inner(
    kind: Kind,
    url: &str,
    method: &str,
    body: Option<String>,
    token: &str,
    limit: Duration,
) -> (Read, Option<Why>) {
    let mark = neodesk::server_seals_rule_reads();
    let key_result = neodesk::telemetry_server_key().await;
    // Whether the key fetch reached the server. It did when it answered at all:
    // a key, a 404 (Ok(None)), and the errors that are still an answer — busy
    // (429), a refused or lesser key (a server set back to before the hybrid
    // key), a 404 with a signed key remembered. A 5xx, a transport failure or
    // an answer that isn't JSON did not, and the read goes the unreachable way.
    let reached = key_reached(&key_result);
    let key = key_result.ok().flatten();
    let can_seal = key.as_ref().map_or(false, |k| k.hybrid.is_some());
    let hint = key.as_ref().map_or(false, |k| k.seals_rule_reads_hint);
    let out_of_reach = || Some(Why::new(poll::Failed::NoConnection, "the server can't be reached"));
    match decide(mark, can_seal, hint) {
        Decision::Unsealed if !reached => (Read::Unsealed, out_of_reach()),
        Decision::Unsealed => {
            let why = Why::new(poll::Failed::Refused, "the server doesn't seal them");
            (Read::Unsealed, Some(why))
        }
        Decision::Hold if !reached => (Read::Unreachable, out_of_reach()),
        Decision::Hold => {
            // Reached but there's no key to seal with: keep the last rules.
            let why = "no accepted server key to seal the rule read with";
            hold(kind, why);
            (Read::Hold, Some(Why::new(poll::Failed::Refused, why)))
        }
        Decision::Seal => {
            match send(url, method, body, token, &key.expect("a key to seal with"), limit).await {
                Ok((status, body)) => {
                    cleared(kind);
                    (Read::Opened { status, body }, None)
                }
                // No answer from the server: as today, whatever the mark says.
                Err(SendFail::Unreachable(err)) => {
                    log::debug!("the sealed {} read got no answer: {err}", kind.label());
                    (Read::Unreachable, out_of_reach())
                }
                Err(SendFail::Reached(failed, err)) if mark => {
                    hold(kind, &format!("the server wouldn't seal the rule read ({err})"));
                    (Read::Hold, Some(Why::new(failed, err)))
                }
                Err(SendFail::Reached(failed, err)) => {
                    // No mark: a refused first sealed read falls back to signed
                    // over https once, so a stripped-in or forged hint can't
                    // cut the computer off from its rules.
                    log::debug!(
                        "the first sealed {} read was refused, reading it signed over https once: {err}",
                        kind.label()
                    );
                    (Read::Unsealed, Some(Why::new(failed, err)))
                }
            }
        }
    }
}

/// Whether to seal, hold, or read unsealed. With the sticky mark the read is
/// always sealed, or held when there is no key — never unsealed. Without the
/// mark the read is sealed only to seal more: a valid hybrid key and the key
/// answer's (unsigned) hint both present; otherwise it is read unsealed.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Seal,
    Hold,
    Unsealed,
}

fn decide(mark: bool, can_seal: bool, hint: bool) -> Decision {
    if mark {
        if can_seal {
            Decision::Seal
        } else {
            Decision::Hold
        }
    } else if can_seal && hint {
        Decision::Seal
    } else {
        Decision::Unsealed
    }
}

/// How a sealed send ended, after the retries: the server was reached but
/// wouldn't seal here, or it couldn't be reached at all. The two differ for a
/// session — a reached server keeps the last rule in force, an unreachable one
/// behaves as today (its fifteen-minute window).
enum SendFail {
    /// Reached: it answered, but not with a sealed answer (a refused number it
    /// would keep refusing, an unsealed answer, another 4xx), and whether that
    /// soon passes.
    Reached(poll::Failed, hbb_common::anyhow::Error),
    /// No answer: a connection or DNS failure, a timeout, a redirect, a 5xx.
    Unreachable(hbb_common::anyhow::Error),
}

/// Why one send attempt failed, before the retries decide what to do.
enum SendError {
    /// The server refused the number (401 secure_envelope_rejected): it did
    /// not run the request, so a fresh number is safe.
    NumberRefused,
    /// The server has no key for this device yet, so a fresh number is refused
    /// as well.
    NoDeviceKey,
    /// The server renewed the key the request was sealed to: it could not open
    /// the request, so the key is fetched anew and the request sent once more.
    KeyGone,
    /// Reached, but the answer can't be used (an unsealed answer, another 4xx);
    /// the server may have run it, so it is not sent again now.
    Reached(hbb_common::anyhow::Error),
    /// No answer from the server at all; not sent again now.
    Unreachable(hbb_common::anyhow::Error),
}

/// Seals and sends the request and opens the answer. Only a request the server
/// did not run is sent again (a refused number under a fresh one, a gone key
/// under the current one); sealed_turn keeps the order in this process.
async fn send(
    url: &str,
    method: &str,
    body: Option<String>,
    token: &str,
    key: &neodesk::SealingKey,
    limit: Duration,
) -> Result<(u16, String), SendFail> {
    let settle = |err: SendError| match err {
        SendError::Reached(err) => SendFail::Reached(poll::Failed::Refused, err),
        SendError::Unreachable(err) => SendFail::Unreachable(err),
        // Servers up to 4.3.7 say the same without a key for the device
        SendError::NumberRefused => {
            SendFail::Reached(poll::Failed::Refused, anyhow!("the server refused the sealed request"))
        }
        SendError::NoDeviceKey => {
            SendFail::Reached(poll::Failed::NoKey, anyhow!("the server has no key for this device yet"))
        }
        SendError::KeyGone => {
            SendFail::Reached(poll::Failed::Refused, anyhow!("the server's telemetry key is gone"))
        }
    };
    match send_once(url, method, body.clone(), token, key, limit).await {
        Ok(answer) => Ok(answer),
        Err(SendError::NumberRefused) => {
            send_once(url, method, body, token, key, limit).await.map_err(settle)
        }
        Err(SendError::KeyGone) => {
            // The server renewed its key; fetch the current one and try once.
            match neodesk::telemetry_server_key().await.ok().flatten().filter(|k| k.hybrid.is_some()) {
                Some(fresh) => send_once(url, method, body, token, &fresh, limit).await.map_err(settle),
                None => Err(SendFail::Unreachable(anyhow!("the server's telemetry key is gone"))),
            }
        }
        Err(other) => Err(settle(other)),
    }
}

async fn send_once(
    url: &str,
    method: &str,
    body: Option<String>,
    token: &str,
    key: &neodesk::SealingKey,
    limit: Duration,
) -> Result<(u16, String), SendError> {
    let device_id = Config::get_id();
    let payload = body
        .as_deref()
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let call = Call {
        method: method.to_uppercase(),
        path: crate::common::api_path(url).map_err(SendError::Reached)?,
        authorization: format!("Bearer {token}"),
        channel: channel(),
    };
    // post's error is a transport failure or a redirect: no answer. Its Ok is
    // an HTTP answer, whatever the status.
    let exchange = async {
        let sealed = match crate::telemetry::seal_rule_read(&payload, key, &device_id, &call) {
            Ok(sealed) => sealed,
            Err(err) => return Sent::NoSeal(anyhow!("rule read encryption failed: {err}")),
        };
        let secure_body = json!({ "neodesk_envelope": sealed.envelope }).to_string();
        match post(url, method, &secure_body, token, &device_id, limit).await {
            Ok((status, text)) => Sent::Answer(status, text, sealed.reply),
            Err(err) => Sent::NoAnswer(err),
        }
    };
    let (status, text, reply) = match crate::hbbs_http::sealed_turn::in_turn(exchange).await {
        Sent::Answer(status, text, reply) => (status, text, reply),
        Sent::NoSeal(err) => return Err(SendError::Reached(err)),
        Sent::NoAnswer(err) => return Err(SendError::Unreachable(err)),
    };
    // The server renewed its hybrid key: it couldn't open the request, so it
    // didn't run it (this also forgets the cached key, as the heartbeat does).
    if neodesk::refetch_telemetry_key_if_gone(&text) {
        return Err(SendError::KeyGone);
    }
    match classify(status, &text) {
        StatusVerdict::Ok => open(&text, &reply).map_err(SendError::Reached),
        StatusVerdict::NumberRefused => Err(SendError::NumberRefused),
        StatusVerdict::NoDeviceKey => Err(SendError::NoDeviceKey),
        StatusVerdict::Unreachable => Err(SendError::Unreachable(anyhow!("HTTP {status}"))),
        StatusVerdict::Reached => Err(SendError::Reached(anyhow!("HTTP {status}"))),
    }
}

/// How a send attempt ends inside the turn, so the turn's own errors
/// (encryption, no answer) stay apart from the server's answer.
enum Sent {
    Answer(u16, String, crate::telemetry::ReplyKey),
    NoSeal(hbb_common::anyhow::Error),
    NoAnswer(hbb_common::anyhow::Error),
}

/// What an HTTP status (and the body) means for a sealed rule send. A 5xx is
/// treated as no answer (something in front of the server), a 401 envelope
/// refusal as a safe resend, another 4xx as reached-but-unusable.
#[derive(Debug, PartialEq, Eq)]
enum StatusVerdict {
    Ok,
    NumberRefused,
    NoDeviceKey,
    Unreachable,
    Reached,
}

fn classify(status: u16, body: &str) -> StatusVerdict {
    if status == 401 && is_envelope_rejected(body) {
        if poll::says_no_key(body) {
            StatusVerdict::NoDeviceKey
        } else {
            StatusVerdict::NumberRefused
        }
    } else if (200..300).contains(&status) {
        StatusVerdict::Ok
    } else if (500..600).contains(&status) {
        StatusVerdict::Unreachable
    } else {
        StatusVerdict::Reached
    }
}

/// Whether the server's answer is its refusal of the envelope (a number it has
/// seen, or a call the service channel may not seal), so the request did not
/// run and may be sent again under a fresh number.
fn is_envelope_rejected(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("error").and_then(Value::as_str).map(str::to_owned))
        .as_deref()
        == Some("secure_envelope_rejected")
}

/// Sends the sealed request straight to the API server over https (the Bearer
/// token is not sealed, so it must not travel the ID server's proxy) and
/// returns the HTTP status and the body.
async fn post(
    url: &str,
    method: &str,
    secure_body: &str,
    token: &str,
    device_id: &str,
    limit: Duration,
) -> ResultType<(u16, String)> {
    let client = if url.to_ascii_lowercase().starts_with("https://") {
        super::create_http_client_async_with_url_strict(url).await?
    } else {
        super::create_http_client_async_with_url(url).await
    };
    let http_method = reqwest::Method::from_bytes(method.to_uppercase().as_bytes())
        .map_err(|_| anyhow!("bad HTTP method {method}"))?;
    let resp = client
        .request(http_method, url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .header("X-NeoDesk-Envelope", "1")
        .header("X-NeoDesk-Device", device_id)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(secure_body.to_owned())
        .timeout(limit)
        .send()
        .await?;
    if reqwest::Url::parse(url).ok().as_ref() != Some(resp.url()) {
        bail!("the rule read was redirected");
    }
    let status = resp.status().as_u16();
    let text = resp.text().await?;
    Ok((status, text))
}

/// Opens the sealed answer and returns the inner HTTP status and body. The
/// server wraps the answer as `__neodesk_http` (status, content type, base64
/// body); a bare JSON answer reads as a 200.
fn open(raw: &str, reply: &crate::telemetry::ReplyKey) -> ResultType<(u16, String)> {
    let outer: Value =
        serde_json::from_str(raw).map_err(|_| anyhow!("the server gave no sealed rule answer"))?;
    let Some(envelope) = outer.get("neodesk_envelope") else {
        bail!("the server gave no sealed rule answer");
    };
    let decrypted = crate::telemetry::open_response(envelope, reply)
        .map_err(|err| anyhow!("rule answer decryption failed: {err}"))?;
    if decrypted.get("__neodesk_http").and_then(Value::as_bool) == Some(true) {
        let status = decrypted.get("status_code").and_then(Value::as_u64).unwrap_or(0) as u16;
        let encoded = decrypted.get("body").and_then(Value::as_str).unwrap_or_default();
        let body = STANDARD
            .decode(encoded)
            .map_err(|_| anyhow!("the sealed rule body is not base64"))?;
        return Ok((status, String::from_utf8_lossy(&body).into_owned()));
    }
    Ok((200, serde_json::to_string(&decrypted).unwrap_or_default()))
}

/// Logs once why a rule kind is held, until it reads again ([`cleared`]).
fn hold(kind: Kind, why: &str) {
    if HELD.lock().unwrap().insert(kind.label()) {
        log::warn!("keeping the last {} in force: {why}", kind.label());
    }
}

/// A rule kind read again: the next hold logs once more.
fn cleared(kind: Kind) {
    HELD.lock().unwrap().remove(kind.label());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mark forces a seal or a hold, never an unsealed read; without it,
    /// the read is sealed only to seal more (a key and the hint), else
    /// unsealed. No key and no mark never holds (#1297).
    #[test]
    fn the_mark_forces_a_seal_or_a_hold() {
        // With the mark: seal with a key, hold without one — never unsealed.
        assert_eq!(decide(true, true, false), Decision::Seal);
        assert_eq!(decide(true, true, true), Decision::Seal);
        assert_eq!(decide(true, false, true), Decision::Hold);
        assert_eq!(decide(true, false, false), Decision::Hold);
        // Without the mark: seal the first read only with a key and the hint.
        assert_eq!(decide(false, true, true), Decision::Seal);
        assert_eq!(decide(false, true, false), Decision::Unsealed);
        // No key: nothing to seal with, and no mark means no hold.
        assert_eq!(decide(false, false, true), Decision::Unsealed);
        assert_eq!(decide(false, false, false), Decision::Unsealed);
    }

    /// Only the server's refusal of the envelope counts as "not run", so only
    /// it is sent again; another error or body doesn't (#1297).
    #[test]
    fn only_the_envelope_refusal_is_a_safe_resend() {
        assert!(is_envelope_rejected(r#"{"error":"secure_envelope_rejected"}"#));
        assert!(!is_envelope_rejected(r#"{"error":"something_else"}"#));
        assert!(!is_envelope_rejected(r#"{"ok":true}"#));
        assert!(!is_envelope_rejected("not json"));
        assert!(!is_envelope_rejected(""));
    }

    /// A 5xx is no answer (behave as today); a 401 envelope refusal is a safe
    /// resend; another 4xx is reached-but-unusable (keep the last rules); a 2xx
    /// opens. This is what tells a down server apart from one that won't seal.
    #[test]
    fn a_status_is_read_as_unreachable_or_reached() {
        assert_eq!(classify(200, "{}"), StatusVerdict::Ok);
        assert_eq!(
            classify(401, r#"{"error":"secure_envelope_rejected"}"#),
            StatusVerdict::NumberRefused
        );
        // Without a key for the device a fresh number is refused as well
        assert_eq!(
            classify(401, r#"{"error":"secure_envelope_rejected","code":"no_device_key"}"#),
            StatusVerdict::NoDeviceKey
        );
        for down in [500, 502, 503, 504] {
            assert_eq!(classify(down, ""), StatusVerdict::Unreachable, "{down}");
        }
        // A 401 that isn't the envelope refusal, and another 4xx: reached.
        assert_eq!(classify(401, r#"{"error":"unauthorized"}"#), StatusVerdict::Reached);
        assert_eq!(classify(404, ""), StatusVerdict::Reached);
    }

    /// A key-fetch error can still be an answer: busy, a refused or lesser key,
    /// a 404 with a signed key remembered — all reached, so the recording rule
    /// holds. A 5xx, a transport failure or a non-JSON answer are not (#1297).
    #[test]
    fn a_key_fetch_error_can_still_be_an_answer() {
        use hbb_common::anyhow::anyhow;
        let key = neodesk::SealingKey {
            id: "k".into(),
            public_key: "p".into(),
            hybrid: None,
            seals_rule_reads_hint: false,
        };
        assert!(key_reached(&Ok(Some(key))));
        assert!(key_reached(&Ok(None)));
        assert!(key_reached(&Err(NoKey::Busy.into())));
        assert!(key_reached(&Err(NoKey::Refused("set back before the hybrid key".into()).into())));
        assert!(key_reached(&Err(anyhow!("{}: HTTP 404", neodesk::ANSWERED_WITHOUT_KEY))));
        // No answer: a 5xx, a transport failure, a non-JSON body.
        assert!(!key_reached(&Err(anyhow!("telemetry key fetch failed: HTTP 503"))));
        assert!(!key_reached(&Err(anyhow!("error sending request for url"))));
        assert!(!key_reached(&Err(anyhow!("expected value at line 1 column 1"))));
    }
}

/// A server that seals the rule reads, for the tests of who reads them: it
/// refuses a device whose key it hasn't got, as the server does right after
/// joining (neodeskapp/neodesk api/secure_http.go).
#[cfg(test)]
pub(crate) mod test_server {
    use super::*;
    use crate::{
        ipc::device_key_tests::{test_key_pair, write_key_pair_to_file},
        telemetry_hybrid::{hash, tests::seal_answer},
    };
    use hbb_common::{config::keys::OPTION_KEY, hybrid, sodiumoxide::crypto::sign};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::{mpsc, Arc},
    };

    pub(crate) struct Server {
        pub api: String,
        sealing_key: neodesk::SealingKey,
        /// The devices whose key it has
        keys: Arc<Mutex<HashSet<String>>>,
        /// The ID of each read and whether it was answered
        reads: mpsc::Receiver<(String, bool)>,
    }

    impl Server {
        /// The server in this process's settings from now on, which answers a
        /// read with `body`.
        pub fn start(body: Value) -> Self {
            let (public, secret) = sign::gen_keypair();
            let sealing = hybrid::PrivateKey::generate().unwrap();
            let sealing_key = neodesk::SealingKey {
                id: "k1".to_owned(),
                public_key: STANDARD.encode([9u8; 32]),
                hybrid: Some(sealing.public_key().to_vec()),
                seals_rule_reads_hint: true,
            };
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            let keys = Arc::new(Mutex::new(HashSet::<String>::new()));
            let (sent, reads) = mpsc::channel();
            let known = keys.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let mut stream = BufReader::new(stream);
                    let (mut line, mut length) = (String::new(), 0);
                    while stream.read_line(&mut line).unwrap_or(0) > 2 {
                        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = value.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    let mut request = vec![0; length];
                    stream.read_exact(&mut request).unwrap();
                    let request: Value = serde_json::from_slice(&request).expect("a sealed read");
                    let envelope = &request["neodesk_envelope"];
                    let id = envelope["device_id"].as_str().unwrap().to_owned();
                    let knows = known.lock().unwrap().contains(&id);
                    let (status, answer) = if knows {
                        let to = STANDARD.decode(envelope["response_key"].as_str().unwrap()).unwrap();
                        let key = hash(sealing.public_key());
                        let sealed = seal_answer(body.to_string().as_bytes(), &id, &key, &to, &secret);
                        ("200 OK", json!({ "neodesk_envelope": sealed }))
                    } else {
                        ("401 Unauthorized", json!({ "error": "secure_envelope_rejected", "code": "no_device_key" }))
                    };
                    let _ = sent.send((id, knows));
                    let answer = answer.to_string();
                    let _ = write!(
                        stream.get_mut(),
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                }
            });
            Config::set_option("api-server".to_owned(), api.clone());
            Config::set_option(OPTION_KEY.to_owned(), STANDARD.encode(public.0));
            Self { api, sealing_key, keys, reads }
        }

        /// The computer joins as `id`, with a key of its own that the server
        /// doesn't have yet.
        pub fn join(&self, id: &str) {
            Config::set_id(id);
            write_key_pair_to_file(&test_key_pair());
            // Loads the key from the file
            Config::set_holds_secrets(true);
            neodesk::record_enrollment_answer("approved", Some(&format!("token of {id}")), id, &self.api);
            neodesk::test_sealing_key(&self.api, &self.sealing_key);
        }

        /// The server takes the key of `id`.
        pub fn takes_key(&self, id: &str) {
            self.keys.lock().unwrap().insert(id.to_owned());
        }

        /// The reads since the last look: the ID and whether it was answered.
        pub fn reads(&self) -> Vec<(String, bool)> {
            self.reads.try_iter().collect()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            neodesk::forget_telemetry_server_key();
            super::super::enrollment::clear_token();
        }
    }
}
