//! The server's resource control rules for this computer
//! (neodeskapp/neodesk#481): `GET {api}/api/nd/resource-policy` with the
//! device token, at start and then every five minutes in the sync loop,
//! applied by crate::resource_control, and the outcome per kind sent back
//! with `POST {api}/api/nd/resource-policy/report` whenever it differs
//! from the last report this process sent.
//!
//! The installed Unix desktop host hands the root service its device
//! token. Root fetches and applies the policy from its configured server.
//! An unavailable server leaves existing restrictions active; an accepted
//! empty policy lifts them. Headless and Windows apply policy in the
//! host process. Desktop follows policies from HTTPS servers.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use hbb_common::{
    config::{keys::OPTION_KEY, Config},
    lazy_static, log, tokio,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::ipc::{self, Data, ResourcePolicyToken};
use serde_json::Value;

use super::{create_http_client_async_with_url, enrollment};
use crate::resource_control::{self, Policy};

lazy_static::lazy_static! {
    static ref LAST_POLL: Mutex<Option<Instant>> = Mutex::new(None);
    /// The body of the last report the server took
    static ref LAST_REPORT: Mutex<Option<Value>> = Mutex::new(None);
}

/// How often the sync loop reads the rules.
const POLL_INTERVAL: Duration = Duration::from_secs(300);
const TIMEOUT: Duration = Duration::from_secs(15);

/// Whether the sync loop reads the rules now: the first time in this
/// process, then every POLL_INTERVAL.
fn due(last: Option<Instant>) -> bool {
    last.map_or(true, |t| t.elapsed() >= POLL_INTERVAL)
}

/// Whether a report goes out: the server hasn't taken this one yet.
pub(crate) fn report_due(last: Option<&Value>, body: &Value) -> bool {
    last != Some(body)
}

/// Applies the rules on a thread that may wait for the system.
async fn apply(policy: Policy) -> Option<Value> {
    tokio::task::spawn_blocking(move || resource_control::run(&policy))
        .await
        .map_err(|err| log::warn!("resource rules not applied: {err}"))
        .ok()
}

/// Between policy reads the screens follow the last monitor rule again
/// (resource_control::monitors), in the process that applies the rules.
async fn hold_monitors() {
    if resource_control::is_elevated() {
        let _ = tokio::task::spawn_blocking(resource_control::monitors::hold).await;
    }
}

/// The sync loop's turn.
pub async fn sync() {
    if crate::onboard::is_quick_support() {
        return;
    }
    let companion = crate::onboard::is_installed_companion();
    let base = api_base();
    let device_id = Config::get_id();
    let stored = enrollment::StoredToken::load();
    let token = (!base.is_empty() && !device_id.is_empty())
        .then(|| stored.usable_for(&device_id, &base).map(str::to_owned))
        .flatten();
    let reads = super::neodesk::policy_reader(
        companion || crate::headless::ENABLED,
        &base,
        token.is_some(),
    );
    // Without the word of an administrator the server's rules count as none
    let token = token.filter(|_| reads && !crate::server_rights::withheld());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if uses_root_service() {
        // Only the service reports. It fetches policy itself from the
        // server in its own config, with no rule body accepted over IPC.
        if let Some(token) = token {
            send_service_token(base, device_id, token).await;
        }
        return;
    }
    if !poll_due() {
        if token.is_some() {
            hold_monitors().await;
        }
        if let Some(token) = token.as_deref() {
            send_drive_events(&base, &device_id, token).await;
        }
        #[cfg(windows)]
        if let Some(token) = token {
            windows_hotplug(&base, &device_id, &token).await;
        }
        return;
    }
    let Some(token) = token else {
        #[cfg(windows)]
        {
            *WINDOWS_POLICY.lock().unwrap() = None;
        }
        // No server sends rules any more: what earlier rules changed goes
        apply(Policy::default()).await;
        *LAST_REPORT.lock().unwrap() = None;
        return;
    };
    fetch_and_report(&base, &device_id, &token).await;
}

pub(crate) fn api_base() -> String {
    crate::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    )
    .trim_end_matches('/')
    .to_owned()
}

fn poll_due() -> bool {
    let mut last = LAST_POLL.lock().unwrap();
    if !due(*last) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn uses_root_service() -> bool {
    #[cfg(target_os = "linux")]
    let installed = crate::platform::linux::has_installed_service();
    #[cfg(target_os = "macos")]
    let installed = crate::platform::macos::is_installed_daemon(false);
    installed && !crate::headless::ENABLED
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn send_service_token(api: String, device_id: String, token: String) {
    // Limit IPC retries while still picking up enrollment and service restarts.
    // A new registration doesn't wait that long: the server may refuse
    // sessions until the service has proven the chip.
    let gap = if super::attestation::registration_waits() {
        2
    } else {
        10
    };
    static LAST_SEND: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST_SEND.lock().unwrap();
        if last.map_or(false, |t| t.elapsed() < Duration::from_secs(gap)) {
            return;
        }
        *last = Some(Instant::now());
    }
    let Ok(mut conn) = ipc::connect_service(1000).await else {
        return;
    };
    let recheck = super::attestation::recheck_wanted();
    // Handed back below when it doesn't arrive; one that comes meanwhile counts
    let registered = super::attestation::take_registration();
    let mut arrived = false;
    let offer = Data::ResourcePolicyToken(ResourcePolicyToken {
        api,
        device_id,
        token,
        recheck,
        registered,
    });
    if conn.send(&offer).await.is_err() {
        super::attestation::hand_back_registration(registered);
        return;
    }
    // Waits for the service's answer: it checks who sent the token, and on
    // macOS it can't see that process once the connection is closed
    // (neodeskapp/neodesk#837)
    static REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    match conn.next_timeout(3000).await {
        Ok(Some(Data::ResourcePolicyTokenTaken(taken))) => {
            arrived = taken;
            if !taken && !REFUSED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::warn!(
                    "The root service doesn't read the resource rules with this device token: its server or ID differs"
                );
            }
            if taken && recheck {
                super::attestation::recheck_handed_over();
            }
            if taken {
                REFUSED.store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }
        _ => log::debug!("The root service didn't answer the device token"),
    }
    super::attestation::hand_back_registration(registered && !arrived);
}

/// The root service takes the session host's device token when it was
/// issued for this service's server and ID: whether it reads the rules with
/// it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn take_service_token(offer: ResourcePolicyToken) -> bool {
    let base = api_base();
    let id = Config::get_id();
    if offer.api != base
        || offer.device_id != id
        || offer.token.len() > 512
        || !super::neodesk::policy_reader(
            crate::onboard::is_installed_companion(),
            &base,
            !offer.token.is_empty(),
        )
    {
        return false;
    }
    let stored = enrollment::StoredToken::load();
    if stored.usable_for(&id, &base) != Some(&offer.token) {
        enrollment::store_token(&offer.token, &id, &base);
        *LAST_POLL.lock().unwrap() = None;
        *LAST_REPORT.lock().unwrap() = None;
        log::info!("The resource rules are read from {base} with the session host's device token");
    }
    super::attestation::take_recheck(offer.recheck);
    if offer.registered {
        super::attestation::poll_soon();
    }
    true
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn start_root_service() {
    if !resource_control::is_elevated() {
        return;
    }
    std::thread::spawn(service_loop);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
async fn service_loop() {
    #[cfg(target_os = "macos")]
    resource_control::macos::restore();
    loop {
        let base = api_base();
        let device_id = Config::get_id();
        let stored = enrollment::StoredToken::load();
        let usable = stored.usable_for(&device_id, &base).filter(|_| crate::server_rights::granted());
        if let Some(token) = usable {
            if poll_due() {
                fetch_and_report(&base, &device_id, token).await;
            } else {
                hold_monitors().await;
                send_drive_events(&base, &device_id, token).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn resource_client(url: &str) -> Option<reqwest::Client> {
    if url.to_ascii_lowercase().starts_with("https://") {
        super::create_http_client_async_with_url_strict(url)
            .await
            .map_err(|err| log::warn!("resource policy TLS: {err}"))
            .ok()
    } else {
        Some(create_http_client_async_with_url(url).await)
    }
}

async fn fetch_and_report(base: &str, device_id: &str, token: &str) {
    let Some(text) = read_resource_policy(base, device_id, token).await else {
        return;
    };
    let Some(policy) = serde_json::from_str::<Value>(&text).ok().and_then(|answer| {
        if answer.get("device_id").and_then(Value::as_str) != Some(device_id) {
            return None;
        }
        Policy::from_answer(&answer)
    }) else {
        log::debug!("resource rules unreadable");
        return;
    };
    #[cfg(windows)]
    {
        let whitelist = policy
            .rules
            .get("usb")
            .and_then(|rule| rule.get("storage_policy"))
            .and_then(Value::as_str)
            == Some("whitelist");
        *WINDOWS_POLICY.lock().unwrap() = (whitelist && resource_control::is_elevated())
            .then(|| (base.to_owned(), device_id.to_owned(), policy.clone()));
    }
    let Some(body) = apply(policy).await else {
        return;
    };
    report(base, device_id, token, body).await;
}

/// Reads the rules, sealed when this server seals them (#1297), else signed
/// over https as before. None keeps the last rules in force (held, or an
/// answer that wasn't the server's).
async fn read_resource_policy(base: &str, device_id: &str, token: &str) -> Option<String> {
    use super::signed_answer::{self, Kind};
    let (nonce, nonce_text) = signed_answer::nonce();
    let url = format!("{base}/api/nd/resource-policy?nonce={nonce_text}");
    match super::sealed_rule::read(Kind::ResourcePolicy, &url, "GET", None, token, TIMEOUT).await {
        super::sealed_rule::Read::Opened { status, body } => {
            if !(200..300).contains(&status) {
                log::debug!("resource rules HTTP {status}");
                return None;
            }
            super::neodesk::note_if_body_seals_rule_reads(body.as_bytes());
            Some(body)
        }
        // Held or unreachable: keep the rules already applied.
        super::sealed_rule::Read::Hold | super::sealed_rule::Read::Unreachable => None,
        super::sealed_rule::Read::Unsealed => {
            let client = resource_client(&url).await?;
            let resp = match client
                .get(&url)
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
                .header("X-Device-Id", device_id)
                .timeout(TIMEOUT)
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    log::debug!("resource rules skipped: {err}");
                    return None;
                }
            };
            if !resp.status().is_success()
                || reqwest::Url::parse(&url).ok().as_ref() != Some(resp.url())
            {
                log::debug!("resource rules HTTP {}", resp.status());
                return None;
            }
            let status = resp.status().as_u16();
            let (signature, signed_at) = signed_answer::read_signature(&resp);
            let Ok(text) = resp.text().await else {
                log::debug!("resource rules unreadable");
                return None;
            };
            // A server that has shown a hybrid key must sign; an unsigned
            // answer from such a server is ignored (docs/signed-answers.md).
            // GET: no request body.
            if !signed_answer::trusted(Kind::ResourcePolicy, device_id, &nonce, b"", status, &signature, &signed_at, text.as_bytes()) {
                log::warn!("resource rules not signed by the server; ignoring them");
                return None;
            }
            super::neodesk::note_if_body_seals_rule_reads(text.as_bytes());
            Some(text)
        }
    }
}

#[cfg(windows)]
static WINDOWS_POLICY: Mutex<Option<(String, String, Policy)>> = Mutex::new(None);

#[cfg(windows)]
async fn windows_hotplug(base: &str, device_id: &str, token: &str) {
    // Reconcile newly enumerated instances between server polls, using
    // the last policy authenticated for this server and device.
    let cached = WINDOWS_POLICY
        .lock()
        .unwrap()
        .as_ref()
        .filter(|(api, id, _)| api == base && id == device_id)
        .map(|(_, _, policy)| policy.clone());
    if let Some(policy) = cached {
        if let Some(body) = apply(policy).await {
            report(base, device_id, token, body).await;
        }
    }
}

/// Reports the drives plugged in since the last look while the rules'
/// log switches are on (resource_control::drives), from the process that
/// applies the rules. A server without the route (404) drops them.
async fn send_drive_events(base: &str, device_id: &str, token: &str) {
    if !resource_control::is_elevated() {
        return;
    }
    let key = Config::get_option(OPTION_KEY);
    let server = if key.trim().is_empty() { base.to_owned() } else { key.trim().to_owned() };
    let Ok(events) = tokio::task::spawn_blocking(move || resource_control::drives::due(&server)).await
    else {
        return;
    };
    if events.is_empty() {
        return;
    }
    let url = format!("{base}/api/nd/resource-policy/events");
    let body = resource_control::drives::body(&events);
    // Sealed when this server seals these calls (#1297), else over https. A
    // held or failed send leaves them to go again.
    let status = match super::sealed_rule::read(
        super::signed_answer::Kind::ResourcePolicy,
        &url,
        "POST",
        Some(body.to_string()),
        token,
        TIMEOUT,
    )
    .await
    {
        super::sealed_rule::Read::Opened { status, .. } => Some(status),
        super::sealed_rule::Read::Hold | super::sealed_rule::Read::Unreachable => None,
        super::sealed_rule::Read::Unsealed => {
            send_drive_events_over_https(&url, device_id, token, &body).await
        }
    };
    let Some(status) = status else {
        return;
    };
    if (200..300).contains(&status) || status == 404 {
        log::info!("drive events reported: {}", serde_json::Value::Array(events.clone()));
    } else {
        log::debug!("drive events HTTP {status}");
    }
    resource_control::drives::answered(events.len(), status);
}

/// Sends the drive events over https, as before: the status of the server's
/// answer, None without one.
async fn send_drive_events_over_https(
    url: &str,
    device_id: &str,
    token: &str,
    body: &Value,
) -> Option<u16> {
    match resource_client(url)
        .await?
        .post(url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .json(body)
        .timeout(TIMEOUT)
        .send()
        .await
    {
        Ok(resp) if reqwest::Url::parse(url).ok().as_ref() != Some(resp.url()) => {
            log::debug!("drive events: redirected");
            None
        }
        Ok(resp) => Some(resp.status().as_u16()),
        Err(err) => {
            log::debug!("drive events skipped: {err}");
            None
        }
    }
}

/// Reports the outcome of the rules, sealed when this server seals these calls
/// (#1297), else over https as before. A held report waits for the next tick.
async fn report(base: &str, device_id: &str, token: &str, body: Value) {
    if !report_due(LAST_REPORT.lock().unwrap().as_ref(), &body) {
        return;
    }
    let url = format!("{base}/api/nd/resource-policy/report");
    let body_text = body.to_string();
    let sent = match super::sealed_rule::read(
        super::signed_answer::Kind::ResourcePolicy,
        &url,
        "POST",
        Some(body_text.clone()),
        token,
        TIMEOUT,
    )
    .await
    {
        super::sealed_rule::Read::Opened { status, .. } if (200..300).contains(&status) => true,
        super::sealed_rule::Read::Opened { status, .. } => {
            log::debug!("resource report HTTP {status}");
            false
        }
        // Held or unreachable: keep LAST_REPORT as it was so the next tick
        // sends it again.
        super::sealed_rule::Read::Hold | super::sealed_rule::Read::Unreachable => false,
        super::sealed_rule::Read::Unsealed => {
            report_over_https(&url, device_id, token, &body_text).await
        }
    };
    if sent {
        log::info!("resource rules reported: {body}");
        *LAST_REPORT.lock().unwrap() = Some(body);
    }
}

/// The report over https, as before: whether the server took it.
async fn report_over_https(url: &str, device_id: &str, token: &str, body_text: &str) -> bool {
    let Some(client) = resource_client(url).await else {
        return false;
    };
    match client
        .post(url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
        .header("X-Device-Id", device_id)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body_text.to_owned())
        .timeout(TIMEOUT)
        .send()
        .await
    {
        Ok(resp)
            if resp.status().is_success()
                && reqwest::Url::parse(url).ok().as_ref() == Some(resp.url()) =>
        {
            true
        }
        Ok(resp) => {
            log::debug!("resource report HTTP {}", resp.status());
            false
        }
        Err(err) => {
            log::debug!("resource report skipped: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_rules_are_read_at_start_and_every_five_minutes() {
        assert!(due(None));
        assert!(!due(Some(Instant::now())));
        assert!(due(Instant::now().checked_sub(POLL_INTERVAL)));
    }

    #[test]
    fn a_report_goes_out_when_it_differs_from_the_last_one_taken() {
        let body = json!({"updated_at": "t1", "kinds": {"usb": {"state": "compliant"}}});
        assert!(report_due(None, &body));
        assert!(!report_due(Some(&body), &body));
        let newer = json!({"updated_at": "t2", "kinds": {"usb": {"state": "compliant"}}});
        assert!(report_due(Some(&body), &newer));
    }
}
