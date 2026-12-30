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

/// Loads the kept copy into the enforcement's cache at start, so the rules hold
/// offline and across a restart before the first fetch of this run.
pub fn load_kept() {
    let Some(text) = std::fs::read_to_string(dataprotection::kept_path()).ok() else {
        return;
    };
    if let Ok(answer) = serde_json::from_str::<Value>(&text) {
        let parsed = dataprotection::parse(&answer);
        dataprotection::set_file_policies(parsed.file_policies);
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
    let Some(text) = read_policies(base, device_id, token).await else {
        // Unreachable or not the server's answer: keep the last rules in force.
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

async fn read_policies(base: &str, device_id: &str, token: &str) -> Option<String> {
    let url = format!("{base}/api/nd/dlp-policies");
    let client = http_client(&url).await?;
    let resp = client
        .get(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|err| hbb_common::log::debug!("[dataprotection] policies skipped: {err}"))
        .ok()?;
    if !resp.status().is_success() || reqwest::Url::parse(&url).ok().as_ref() != Some(resp.url()) {
        hbb_common::log::debug!("[dataprotection] policies HTTP {}", resp.status());
        return None;
    }
    resp.text().await.ok()
}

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
/// what it couldn't send for the next tick.
async fn flush_events(base: &str, device_id: &str, token: &str) {
    let events: Vec<Value> = {
        let Ok(mut q) = QUEUE.lock() else { return };
        if q.is_empty() {
            return;
        }
        std::mem::take(&mut *q)
    };
    let url = format!("{base}/api/nd/dlp-events");
    let Some(client) = http_client(&url).await else {
        requeue(events);
        return;
    };
    let mut sent = 0usize;
    for event in &events {
        let mut body = event.clone();
        if let Value::Object(ref mut map) = body {
            map.insert("device_id".into(), json!(device_id));
        }
        let ok = client
            .post(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .header("X-Device-Id", device_id)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .timeout(TIMEOUT)
            .send()
            .await
            .map(|resp| resp.status().is_success())
            .unwrap_or(false);
        if !ok {
            // Keep this one and the rest for the next tick, in order.
            requeue(events[sent..].to_vec());
            return;
        }
        sent += 1;
    }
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
}
