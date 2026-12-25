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

use super::{neodesk, signed_answer::Kind};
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
    /// This server seals these calls, but there is no key or the seal was
    /// refused: keep the last rules in force, never read unsealed.
    Hold,
    /// Read it unsealed and signed as before: this server isn't known to seal
    /// (no mark and no first-read hint), or a first sealed read was refused
    /// and the app falls back once so a forged hint can't cut it off.
    Unsealed,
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
    match tokio::time::timeout(limit, read_inner(kind, url, method, body, token, limit)).await {
        Ok(read) => read,
        Err(_) => {
            log::debug!("the sealed {} read did not finish in time; keeping the last rules", kind.label());
            Read::Hold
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
) -> Read {
    let mark = neodesk::server_seals_rule_reads();
    let key = neodesk::telemetry_server_key().await.ok().flatten();
    let can_seal = key.as_ref().map_or(false, |k| k.hybrid.is_some());
    let hint = key.as_ref().map_or(false, |k| k.seals_rule_reads_hint);
    match decide(mark, can_seal, hint) {
        Decision::Unsealed => Read::Unsealed,
        Decision::Hold => {
            // Known to seal but no accepted key: keep the last rules.
            hold(kind, "no accepted server key to seal the rule read with");
            Read::Hold
        }
        Decision::Seal => {
            match send(url, method, body, token, &key.expect("a key to seal with"), limit).await {
                Ok((status, body)) => {
                    cleared(kind);
                    Read::Opened { status, body }
                }
                Err(err) if mark => {
                    hold(kind, &format!("the sealed rule read didn't go through ({err})"));
                    Read::Hold
                }
                Err(err) => {
                    // No mark: a refused first sealed read falls back to signed
                    // over https once, so a stripped-in or forged hint can't
                    // cut the computer off from its rules.
                    log::debug!(
                        "the first sealed {} read was refused, reading it signed over https once: {err}",
                        kind.label()
                    );
                    Read::Unsealed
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

/// Why a sealed send failed, and whether it is safe to send again. Only a
/// request the server did not run may go again, or a POST report could land
/// twice: a refused envelope number and a renewed server key both mean the
/// server never opened it. Anything else (a timeout, a lost answer, another
/// status) may have run, so it waits for the next tick.
enum SendError {
    /// The server refused the number (401 secure_envelope_rejected): it did
    /// not run the request, so a fresh number is safe.
    NumberRefused,
    /// The server renewed the key the request was sealed to: it could not open
    /// the request, so the key is fetched anew and the request sent once more.
    KeyGone,
    /// Anything else: the server may have run it, so it is not sent again now.
    Other(hbb_common::anyhow::Error),
}

impl From<SendError> for hbb_common::anyhow::Error {
    fn from(err: SendError) -> Self {
        match err {
            SendError::NumberRefused => anyhow!("the server refused the sealed request's number"),
            SendError::KeyGone => anyhow!("the server's telemetry key is gone"),
            SendError::Other(err) => err,
        }
    }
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
) -> ResultType<(u16, String)> {
    match send_once(url, method, body.clone(), token, key, limit).await {
        Ok(answer) => Ok(answer),
        Err(SendError::NumberRefused) => {
            Ok(send_once(url, method, body, token, key, limit).await?)
        }
        Err(SendError::KeyGone) => {
            // The server renewed its key; fetch the current one and try once.
            match neodesk::telemetry_server_key().await?.filter(|k| k.hybrid.is_some()) {
                Some(fresh) => Ok(send_once(url, method, body, token, &fresh, limit).await?),
                None => bail!("the server's telemetry key is gone"),
            }
        }
        Err(SendError::Other(err)) => Err(err),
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
        path: crate::common::api_path(url).map_err(SendError::Other)?,
        authorization: format!("Bearer {token}"),
        channel: channel(),
    };
    let exchange = async {
        let sealed = crate::telemetry::seal_rule_read(&payload, key, &device_id, &call)
            .map_err(|err| anyhow!("rule read encryption failed: {err}"))?;
        let secure_body = json!({ "neodesk_envelope": sealed.envelope }).to_string();
        let (status, text) = post(url, method, &secure_body, token, &device_id, limit).await?;
        ResultType::<_>::Ok((status, text, sealed.reply))
    };
    let (status, text, reply) =
        crate::hbbs_http::sealed_turn::in_turn(exchange).await.map_err(SendError::Other)?;
    // The server renewed its hybrid key: it couldn't open the request, so it
    // didn't run it (this also forgets the cached key, as the heartbeat does).
    if neodesk::refetch_telemetry_key_if_gone(&text) {
        return Err(SendError::KeyGone);
    }
    if status == 401 && is_envelope_rejected(&text) {
        return Err(SendError::NumberRefused);
    }
    if !(200..300).contains(&status) {
        return Err(SendError::Other(anyhow!("HTTP {status}")));
    }
    open(&text, &reply).map_err(SendError::Other)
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
}
