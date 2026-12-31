//! The server's recording rule for this computer (`GET {api}/api/nd/recording-rule`
//! with the device token): off, on request or always.
//!
//! - With a rule that allows recording, the recordings this computer makes of
//!   incoming sessions go up to the server (`record_upload`, the RustDesk record
//!   upload, with the device token).
//! - With "always", the computer records every incoming session itself, and a
//!   session doesn't start when the server says a recording can't start now
//!   (`can_record` false): the caller gets the server's reason, and the server
//!   hears of the refusal for its audit log ([`super::refusal_report`]). When
//!   the upload breaks off during a session, the sessions end.
//! - "Allow recording session" off on this computer wins: nothing is recorded,
//!   and the session starts.
//!
//! A server from before recordings answers 404; then nothing changes.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use hbb_common::{
    config::{self, keys, Config},
    lazy_static, log, tokio,
};
use serde::Deserialize;

use super::{create_http_client_async_with_url, enrollment, refusal_report};

/// What the server answers.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Rule {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub may_record: bool,
    #[serde(default)]
    pub must_record: bool,
    #[serde(default)]
    pub policy_forbids: bool,
    /// Whether a recording could start now (storage, size cap, key)
    #[serde(default = "yes")]
    pub can_record: bool,
    /// The code of why it can't (`recording_storage_full`)
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub reason_text: String,
}

fn yes() -> bool {
    true
}

lazy_static::lazy_static! {
    static ref RULE: Mutex<Option<(Instant, Rule)>> = Mutex::new(None);
    static ref LAST_POLL: Mutex<Option<Instant>> = Mutex::new(None);
    static ref REFUSAL_REPORTS: Mutex<refusal_report::Gate> = Mutex::new(Default::default());
}

/// How often the sync loop reads the rule.
const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// How long a rule read counts.
const RULE_TTL: Duration = Duration::from_secs(15 * 60);
/// How long a session waits for a fresh rule.
const FRESH_TIMEOUT: Duration = Duration::from_secs(5);

/// The refusal a caller sees when a recording can't start and the server gave
/// no reason. Every refusal starts with nd_login_error::RECORDING_REFUSAL,
/// which the viewer titles by.
pub const CANT_RECORD: &str =
    "This session must be recorded, and the recording can't start. Ask an administrator to check the recording storage.";

/// The API address and the device token, when this computer has both.
pub fn credentials() -> Option<(String, String)> {
    let base = crate::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    )
    .trim_end_matches('/')
    .to_owned();
    let device_id = Config::get_id();
    if base.is_empty() || device_id.is_empty() {
        return None;
    }
    let stored = enrollment::StoredToken::load();
    let token = stored.usable_for(&device_id, &base)?.to_owned();
    Some((base, token))
}

/// The `Authorization` header of the record upload, when there is a token.
pub fn authorization() -> Option<String> {
    credentials().map(|(_, token)| format!("Bearer {token}"))
}

/// Reads the rule now; None when there is no token, no answer, or a server
/// without recordings.
pub async fn fetch() -> Option<Rule> {
    use super::signed_answer::{self, Kind};
    let (base, token) = credentials()?;
    let device_id = Config::get_id();
    let (nonce, nonce_text) = signed_answer::nonce();
    let url = format!("{base}/api/nd/recording-rule?nonce={nonce_text}");
    let text = match super::sealed_rule::read(Kind::RecordingRule, &url, "GET", None, &token, FRESH_TIMEOUT).await {
        super::sealed_rule::Read::Opened { status, body } => {
            if !(200..300).contains(&status) {
                log::debug!("recording rule HTTP {status}");
                return without_a_rule(&mut RULE.lock().unwrap(), status, Instant::now());
            }
            super::neodesk::note_if_body_seals_rule_reads(body.as_bytes());
            body
        }
        super::sealed_rule::Read::Hold => {
            // The server was reached but wouldn't seal (set back to a version
            // that doesn't seal): keep the last rule in force, so a required
            // recording isn't dropped for the mark's 24 hours (#1297). Refresh
            // it and act on it.
            return hold(&mut RULE.lock().unwrap(), Instant::now());
        }
        // No answer from the server: behave as today — the last rule keeps its
        // own fifteen-minute window, no longer (`current()`).
        super::sealed_rule::Read::Unreachable => return current(),
        super::sealed_rule::Read::Unsealed => {
            let client = create_http_client_async_with_url(&url).await;
            let resp = client
                .get(&url)
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                .header("X-Device-Id", &device_id)
                .timeout(FRESH_TIMEOUT)
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                log::debug!("recording rule HTTP {status}");
                return without_a_rule(&mut RULE.lock().unwrap(), status, Instant::now());
            }
            let status = resp.status().as_u16();
            let (signature, signed_at) = signed_answer::read_signature(&resp);
            let text = resp.text().await.ok()?;
            // A server that has shown a hybrid key must sign; an unsigned
            // answer from such a server is ignored (docs/signed-answers.md).
            // GET: no request body.
            if !signed_answer::trusted(Kind::RecordingRule, &device_id, &nonce, b"", status, &signature, &signed_at, text.as_bytes()) {
                log::warn!("recording rule not signed by the server; ignoring it");
                return None;
            }
            super::neodesk::note_if_body_seals_rule_reads(text.as_bytes());
            text
        }
    };
    let rule = serde_json::from_str::<Rule>(&text).ok()?;
    *RULE.lock().unwrap() = Some((Instant::now(), rule.clone()));
    Some(rule)
}

/// Keeps the last rule in force and counts its time anew.
fn hold(last: &mut Option<(Instant, Rule)>, now: Instant) -> Option<Rule> {
    let (at, rule) = last.as_mut()?;
    *at = now;
    Some(rule.clone())
}

/// What an answer without a rule leaves: a server from before recordings
/// answers 404, and the rule goes. With a 5xx the server can't tell now, and
/// the last rule stays in force. After any other refusal the last rule keeps
/// its own time (`current()`).
fn without_a_rule(last: &mut Option<(Instant, Rule)>, status: u16, now: Instant) -> Option<Rule> {
    match status {
        404 => {
            *last = None;
            None
        }
        500..=599 => hold(last, now),
        _ => None,
    }
}

/// The sync loop's read, once a minute.
pub async fn sync() {
    {
        let mut last = LAST_POLL.lock().unwrap();
        if last.map_or(false, |t| t.elapsed() < POLL_INTERVAL) {
            return;
        }
        *last = Some(Instant::now());
    }
    fetch().await;
}

/// The last rule read, while it counts.
pub fn current() -> Option<Rule> {
    RULE.lock()
        .unwrap()
        .as_ref()
        .filter(|(at, _)| at.elapsed() < RULE_TTL)
        .map(|(_, rule)| rule.clone())
}

/// "Allow recording session" on this computer (on unless switched off).
pub fn computer_allows() -> bool {
    config::option2bool(
        keys::OPTION_ENABLE_RECORD_SESSION,
        &Config::get_option(keys::OPTION_ENABLE_RECORD_SESSION),
    )
}

/// The recordings of incoming sessions go up to the server.
pub fn upload_enabled() -> bool {
    current().map_or(false, |r| r.may_record) && credentials().is_some()
}

/// This computer records every incoming session itself ("always", and the
/// computer allows recording).
pub fn records_incoming() -> bool {
    must_record(current().as_ref(), computer_allows())
}

pub(crate) fn must_record(rule: Option<&Rule>, computer_allows: bool) -> bool {
    computer_allows && rule.map_or(false, |r| r.must_record)
}

/// Why a new session must be refused: it must be recorded, the computer
/// allows recording, and the server says a recording can't start now.
pub(crate) fn refusal(rule: Option<&Rule>, computer_allows: bool) -> Option<String> {
    let rule = rule?;
    if !must_record(Some(rule), computer_allows) || rule.can_record {
        return None;
    }
    Some(if rule.reason_text.is_empty() {
        CANT_RECORD.to_owned()
    } else {
        format!(
            "{}the recording can't start: {}",
            crate::nd_login_error::RECORDING_REFUSAL,
            rule.reason_text
        )
    })
}

/// The session runs unrecorded although the rule says always, because this
/// computer doesn't allow recording: the server keeps that on record for
/// the session history and the audit log (`POST /api/record?type=unrecorded`).
pub(crate) fn unrecorded(rule: Option<&Rule>, computer_allows: bool) -> bool {
    !computer_allows && rule.map_or(false, |r| r.must_record)
}

/// Tells the server that a session runs unrecorded (see `unrecorded`).
pub async fn report_unrecorded() {
    let Some((base, token)) = credentials() else {
        return;
    };
    let url = format!("{base}/api/record?type=unrecorded");
    let client = create_http_client_async_with_url(&url).await;
    if let Err(err) = client
        .post(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("Content-Type", "application/octet-stream")
        .timeout(FRESH_TIMEOUT)
        .send()
        .await
    {
        log::debug!("unrecorded session not reported: {err}");
    }
}

/// The report of a session refused by `refusal` (the path and query of
/// `POST /api/record?type=refused`), so the server writes it to the audit log.
pub(crate) fn refusal_report_path(rule: Option<&Rule>, computer_allows: bool) -> Option<String> {
    refusal(rule, computer_allows)?;
    Some(refusal_report::path(&rule?.reason))
}

/// Tells the server that a session was refused (see `refusal_report_path`), unless
/// a report is on its way or one failed a moment ago (`refusal_report::Gate`).
pub async fn report_refused(path: String) {
    if !REFUSAL_REPORTS.lock().unwrap().open(Instant::now()) {
        log::debug!("refused session not reported: the last report failed or is on its way");
        return;
    }
    let delivered = match credentials() {
        // Nothing to send without a token: that isn't the server failing
        None => true,
        Some((base, token)) => {
            let url = format!("{base}{path}");
            let client = create_http_client_async_with_url(&url).await;
            match client
                .post(&url)
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                .header("Content-Type", "application/octet-stream")
                .timeout(FRESH_TIMEOUT)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_server_error() => {
                    log::debug!("refused session report HTTP {}", resp.status());
                    false
                }
                Ok(_) => true,
                Err(err) => {
                    log::debug!("refused session not reported: {err}");
                    false
                }
            }
        }
    };
    REFUSAL_REPORTS.lock().unwrap().close(delivered, Instant::now());
}

/// Before a remote session starts: a fresh rule (or the last one when the
/// server doesn't answer in time), and the refusal when the session can't be
/// recorded.
pub async fn check_session() -> Option<String> {
    let rule = match fetch().await {
        Some(rule) => Some(rule),
        None => current(),
    };
    let allows = computer_allows();
    if unrecorded(rule.as_ref(), allows) {
        tokio::spawn(report_unrecorded());
    }
    if let Some(path) = refusal_report_path(rule.as_ref(), allows) {
        tokio::spawn(report_refused(path));
    }
    refusal(rule.as_ref(), allows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(mode: &str, can: bool) -> Rule {
        Rule {
            mode: mode.to_owned(),
            may_record: mode != "off",
            must_record: mode == "always",
            can_record: can,
            ..Default::default()
        }
    }

    #[test]
    fn always_records_unless_the_computer_says_no() {
        assert!(must_record(Some(&rule("always", true)), true));
        assert!(!must_record(Some(&rule("always", true)), false));
        assert!(!must_record(Some(&rule("on_request", true)), true));
        assert!(!must_record(None, true));
    }

    #[test]
    fn a_session_that_cannot_be_recorded_is_refused() {
        let mut full = rule("always", false);
        full.reason_text = "The recording storage is full.".to_owned();
        assert_eq!(
            refusal(Some(&full), true).as_deref(),
            Some("This session must be recorded, and the recording can't start: The recording storage is full.")
        );
        assert_eq!(refusal(Some(&rule("always", false)), true).as_deref(), Some(CANT_RECORD));
        // The computer's switch wins, and "on request" never refuses
        assert_eq!(refusal(Some(&full), false), None);
        assert_eq!(refusal(Some(&rule("on_request", false)), true), None);
        assert_eq!(refusal(Some(&rule("always", true)), true), None);
        // A server without recordings refuses nothing
        assert_eq!(refusal(None, true), None);
    }

    #[test]
    fn an_unrecorded_session_is_reported_only_under_always_with_the_switch_off() {
        assert!(unrecorded(Some(&rule("always", true)), false));
        assert!(!unrecorded(Some(&rule("always", true)), true));
        assert!(!unrecorded(Some(&rule("on_request", true)), false));
        assert!(!unrecorded(None, false));
    }

    #[test]
    fn a_refused_session_is_reported_with_the_reason_of_the_rule() {
        let full: Rule = serde_json::from_str(
            r#"{"mode":"always","may_record":true,"must_record":true,"can_record":false,
                "reason":"recording_storage_full","reason_text":"The recording storage is full."}"#,
        )
        .unwrap();
        assert_eq!(
            refusal_report_path(Some(&full), true).as_deref(),
            Some("/api/record?type=refused&reason=recording_storage_full")
        );
        assert_eq!(
            refusal_report_path(Some(&rule("always", false)), true).as_deref(),
            Some("/api/record?type=refused")
        );
        // No refusal, no report
        assert_eq!(refusal_report_path(Some(&full), false), None);
        assert_eq!(refusal_report_path(Some(&rule("always", true)), true), None);
        assert_eq!(refusal_report_path(Some(&rule("on_request", false)), true), None);
        assert_eq!(refusal_report_path(None, true), None);
    }

    #[test]
    fn a_server_that_cannot_tell_keeps_the_last_rule_in_force() {
        let read = Instant::now();
        let now = read + RULE_TTL * 2;
        for status in [500, 503, 599] {
            let mut last = Some((read, rule("always", true)));
            assert_eq!(without_a_rule(&mut last, status, now), Some(rule("always", true)), "{status}");
            assert_eq!(last, Some((now, rule("always", true))), "{status}");
        }
    }

    #[test]
    fn a_server_that_cannot_tell_makes_no_rule() {
        let mut last = None;
        assert_eq!(without_a_rule(&mut last, 503, Instant::now()), None);
        assert_eq!(last, None);
    }

    #[test]
    fn a_server_without_recordings_ends_the_rule() {
        let mut last = Some((Instant::now(), rule("always", true)));
        assert_eq!(without_a_rule(&mut last, 404, Instant::now()), None);
        assert_eq!(last, None);
    }

    #[test]
    fn another_refusal_leaves_the_rule_its_own_time() {
        let read = Instant::now();
        let mut last = Some((read, rule("always", true)));
        assert_eq!(without_a_rule(&mut last, 401, read + RULE_TTL), None);
        assert_eq!(last, Some((read, rule("always", true))));
    }

    #[test]
    fn the_answer_of_an_older_server_reads_as_can_record() {
        let rule: Rule = serde_json::from_str(r#"{"mode":"always","may_record":true,"must_record":true}"#).unwrap();
        assert!(rule.can_record);
    }
}
