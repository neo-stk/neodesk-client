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

use super::{create_http_client_async_with_url, enrollment};
use crate::dataprotection;
use hbb_common::config::Config;
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(300);
const TIMEOUT: Duration = Duration::from_secs(15);

static LAST_POLL: Mutex<Option<Instant>> = Mutex::new(None);
/// Events raised while offline, sent on the next reach of the server. No file
/// names by default — type, action and a count only.
static QUEUE: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn due(last: Option<Instant>) -> bool {
    last.map_or(true, |t| t.elapsed() >= POLL_INTERVAL)
}

fn poll_due() -> bool {
    let mut last = LAST_POLL.lock().unwrap();
    if !due(*last) {
        return false;
    }
    *last = Some(Instant::now());
    true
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
    if let Ok(mut q) = QUEUE.lock() {
        // Bound the queue so a long offline spell can't grow it without end.
        if q.len() >= 1000 {
            q.remove(0);
        }
        q.push(json!({
            "event_source": "file",
            "event_type": event_type,
            "action": action,
            "details": details,
        }));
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
    match kept_outcome(std::fs::read_to_string(dataprotection::kept_path())) {
        KeptOutcome::Load(answer) => {
            dataprotection::set_file_policies(dataprotection::parse(&answer).file_policies);
            *KEPT_DAMAGE_REPORTED.lock().unwrap() = false;
        }
        KeptOutcome::Absent => {}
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
    let base = api_base();
    let device_id = Config::get_id();
    let stored = enrollment::StoredToken::load();
    let token = (!base.is_empty() && !device_id.is_empty())
        .then(|| stored.usable_for(&device_id, &base).map(str::to_owned))
        .flatten()
        // Without an administrator's word the server's rules count as none.
        .filter(|_| !crate::server_rights::withheld());
    let Some(token) = token else {
        // No server governs this computer any more: stop enforcing and drop the
        // kept copy, as resource_control undoes its rules.
        dataprotection::forget();
        let _ = std::fs::remove_file(dataprotection::kept_path());
        return;
    };
    if !poll_due() {
        // Still send anything queued while offline, even between polls.
        flush_events(&base, &device_id, &token).await;
        return;
    }
    fetch_and_apply(&base, &device_id, &token).await;
    flush_events(&base, &device_id, &token).await;
}

async fn fetch_and_apply(base: &str, device_id: &str, token: &str) {
    let Some(text) = read_policies(base, token).await else {
        // Unsigned, badly signed, replayed, foreign or unreachable: keep the
        // last rules in force, never switch enforcement off on an unsigned
        // answer.
        return;
    };
    let Ok(answer) = serde_json::from_str::<Value>(&text) else {
        hbb_common::log::debug!("[dataprotection] policies unreadable");
        return;
    };
    let parsed = dataprotection::parse(&answer);
    dataprotection::set_file_policies(parsed.file_policies.clone());
    // Keep the raw answer, root-owned and world-readable, for offline + restart
    // and for the session server to read.
    if let Err(err) = dataprotection::write_kept(text.as_bytes()) {
        hbb_common::log::debug!("[dataprotection] keeping the policies: {err}");
    }
    dataprotection::log_support(&parsed.support);
    report_support(base, device_id, token, &parsed.support).await;
}

/// Reads the policies sealed and signed the same way `resource_policy` reads
/// its rules (#1297): the answer is authenticated by the server's seal before
/// it is acted on. Only a signed answer is taken; there is no unsigned
/// fallback, since no released app reads these rules yet.
async fn read_policies(base: &str, token: &str) -> Option<String> {
    use super::signed_answer::{self, Kind};
    let (_, nonce_text) = signed_answer::nonce();
    let url = format!("{base}/api/nd/dlp-policies?nonce={nonce_text}");
    policy_read_outcome(
        super::sealed_rule::read(Kind::DlpPolicies, &url, "GET", None, token, TIMEOUT).await,
    )
}

/// What to do with a sealed DLP read. Only a signed `2xx` answer is acted on;
/// everything else keeps the rules already in force. The four ways an answer
/// can fail all land here as "no answer": the server doesn't seal these
/// (`Unsealed`), a badly signed, replayed or foreign answer (the seal won't
/// open, so the read holds), and an unreachable server. An empty list counts
/// only on a signed answer.
fn policy_read_outcome(read: super::sealed_rule::Read) -> Option<String> {
    use super::sealed_rule::Read;
    match read {
        Read::Opened { status, body } if (200..300).contains(&status) => {
            *UNSEALED_REPORTED.lock().unwrap() = false;
            Some(body)
        }
        Read::Opened { status, .. } => {
            hbb_common::log::debug!("[dataprotection] policies HTTP {status}");
            None
        }
        // The server doesn't seal these rules: keep the last copy, never read
        // them unsigned, and say so once (a held bad/replayed/foreign answer is
        // already logged by sealed_rule; an unreachable server is normal).
        Read::Unsealed => {
            if !std::mem::replace(&mut *UNSEALED_REPORTED.lock().unwrap(), true) {
                hbb_common::log::warn!(
                    "[dataprotection] the server doesn't sign the data protection rules; keeping the last copy"
                );
            }
            None
        }
        Read::Hold | Read::Unreachable => None,
    }
}

/// Reports once that the server left the rules unsigned, until a signed read.
static UNSEALED_REPORTED: Mutex<bool> = Mutex::new(false);

/// Reports which types this device can apply, so the page can show a type as
/// unsupported instead of looking applied. Sent only when there is something to
/// say, with any queued events.
async fn report_support(base: &str, device_id: &str, token: &str, support: &[dataprotection::TypeSupport]) {
    let unsupported: Vec<Value> = support
        .iter()
        .filter(|t| !t.supported)
        .map(|t| json!({"policy_type": t.policy_type, "reason": t.reason}))
        .collect();
    if unsupported.is_empty() {
        return;
    }
    queue_event(
        "support_report",
        "log",
        json!({"unsupported": unsupported}),
    );
    flush_events(base, device_id, token).await;
}

/// Sends the queued events to POST /api/nd/dlp-events, oldest first, keeping
/// what it couldn't send for the next tick. Each event is sealed the same way
/// resource-policy's reports are (#1297): sealed when the server seals these
/// calls, else over https. The events carry no file name, so the seal is for
/// privacy on the wire, not a signature the device acts on.
async fn flush_events(base: &str, device_id: &str, token: &str) {
    let events: Vec<Value> = {
        let Ok(mut q) = QUEUE.lock() else { return };
        if q.is_empty() {
            return;
        }
        std::mem::take(&mut *q)
    };
    let mut sent = 0usize;
    for event in &events {
        if send_event(base, device_id, token, event).await {
            sent += 1;
        } else {
            // Keep this one and the rest for the next tick, in order.
            requeue(events[sent..].to_vec());
            return;
        }
    }
}

/// Sends one event, sealed when the server seals these calls, else over https.
async fn send_event(base: &str, device_id: &str, token: &str, event: &Value) -> bool {
    use super::signed_answer::Kind;
    let url = format!("{base}/api/nd/dlp-events");
    let body = event.to_string();
    match super::sealed_rule::read(Kind::DlpPolicies, &url, "POST", Some(body.clone()), token, TIMEOUT)
        .await
    {
        super::sealed_rule::Read::Opened { status, .. } if (200..300).contains(&status) => true,
        super::sealed_rule::Read::Opened { status, .. } => {
            hbb_common::log::debug!("[dataprotection] event HTTP {status}");
            false
        }
        // Held or unreachable: keep the event for the next tick.
        super::sealed_rule::Read::Hold | super::sealed_rule::Read::Unreachable => false,
        // The server doesn't seal these: send it over https as before.
        super::sealed_rule::Read::Unsealed => event_over_https(&url, device_id, token, &body).await,
    }
}

async fn event_over_https(url: &str, device_id: &str, token: &str, body: &str) -> bool {
    let Some(client) = http_client(url).await else {
        return false;
    };
    client
        .post(url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_owned())
        .timeout(TIMEOUT)
        .send()
        .await
        .map(|resp| resp.status().is_success())
        .unwrap_or(false)
}

fn requeue(mut events: Vec<Value>) {
    if let Ok(mut q) = QUEUE.lock() {
        events.append(&mut q);
        *q = events;
    }
}

/// Takes and clears the queued events, for tests that drive the enforcement and
/// check the (nameless) events it raised.
#[cfg(test)]
pub(crate) fn take_queued_for_test() -> Vec<Value> {
    std::mem::take(&mut *QUEUE.lock().unwrap())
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
    fn the_policies_are_read_at_start_and_every_five_minutes() {
        assert!(due(None));
        assert!(!due(Some(Instant::now())));
        assert!(due(Instant::now().checked_sub(POLL_INTERVAL)));
    }

    #[test]
    fn events_queue_oldest_first_and_carry_no_file_name() {
        QUEUE.lock().unwrap().clear();
        queue_event("transfer_blocked", "block", json!({"count": 1}));
        let q = QUEUE.lock().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0]["event_source"], "file");
        assert_eq!(q[0]["action"], "block");
        assert!(q[0].get("file_name").is_none() && q[0]["details"].get("name").is_none());
    }

    /// The four ways a policy answer can be wrong are all taken for "no answer",
    /// so the rules already in force are kept. Only a signed 2xx answer is
    /// acted on, and then an empty list is a real "no rules". Mirrors how
    /// resource-policy reads its rules, minus the unsigned fallback.
    #[test]
    fn only_a_signed_answer_is_acted_on() {
        use super::super::sealed_rule::Read;
        let opened = |status, body: &str| Read::Opened { status, body: body.to_owned() };
        // A signed 2xx answer is acted on, an empty list included.
        assert_eq!(policy_read_outcome(opened(200, "[{\"policy_type\":\"file_transfer\"}]")).as_deref(),
            Some("[{\"policy_type\":\"file_transfer\"}]"));
        assert_eq!(policy_read_outcome(opened(200, "[]")).as_deref(), Some("[]"));
        // A signed non-2xx answer (e.g. the device was removed) keeps the rules.
        assert_eq!(policy_read_outcome(opened(403, "")), None);
        // unsigned (the server doesn't seal these) -> keep.
        assert_eq!(policy_read_outcome(Read::Unsealed), None);
        // badly signed, replayed or foreign: the seal won't open, so the read
        // holds -> keep.
        assert_eq!(policy_read_outcome(Read::Hold), None);
        // an unreachable server -> keep.
        assert_eq!(policy_read_outcome(Read::Unreachable), None);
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
        let _ = take_queued_for_test();
        *KEPT_DAMAGE_REPORTED.lock().unwrap() = false;
        report_kept_damage("doesn't parse");
        report_kept_damage("doesn't parse");
        let events = take_queued_for_test();
        assert_eq!(events.len(), 1, "reported once: {events:?}");
        assert_eq!(events[0]["event_source"], "file");
        assert!(events[0]["details"].get("name").is_none());
    }
}
