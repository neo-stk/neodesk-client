use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(not(any(target_os = "ios")))]
use crate::{ui_interface::get_builtin_option, Connection};
#[cfg(not(target_os = "ios"))]
use crate::{
    hbbs_http::result_pace::{Outcome, Pace},
    telemetry,
    telemetry_hybrid::Call,
};
use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::{self, keys, Config, LocalConfig},
    log,
    tokio::{self, sync::broadcast, time::Instant},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const TIME_HEARTBEAT: Duration = Duration::from_secs(15);
const TIME_TELEMETRY: Duration = Duration::from_secs(60);
const TELEMETRY_JITTER_SECS: u64 = 30;
const UPLOAD_SYSINFO_TIMEOUT: Duration = Duration::from_secs(120);
const TIME_CONN: Duration = Duration::from_secs(3);
/// Wait before system info the server answered with ID_NOT_FOUND goes out
/// again. The server answers so while the device waits for its approval.
const SYSINFO_NOT_FOUND_RETRY: Duration = Duration::from_secs(60);

fn telemetry_interval(device_id: &str) -> Duration {
    let jitter = device_id.bytes().fold(0_u64, |value, byte| {
        value.wrapping_mul(31).wrapping_add(byte as u64)
    }) % (TELEMETRY_JITTER_SECS + 1);
    TIME_TELEMETRY + Duration::from_secs(jitter)
}

#[cfg(not(any(target_os = "ios")))]
lazy_static::lazy_static! {
    static ref SENDER : Mutex<broadcast::Sender<(Vec<i32>, EndWhy)>> = Mutex::new(start_hbbs_sync());
    static ref PRO: Arc<Mutex<bool>> = Default::default();
}

#[cfg(not(any(target_os = "ios")))]
pub fn start() {
    let _sender = SENDER.lock().unwrap();
}

/// Why the device ends the sessions it names to [`signal_receiver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndWhy {
    /// The NeoDesk server said so: the console's disconnect list or a
    /// response action.
    Server,
    /// The server switched unattended access off and the permanent
    /// password let the session in (onboard/unattended_off.rs, #1040).
    UnattendedOff,
}

#[cfg(not(target_os = "ios"))]
pub fn signal_receiver() -> broadcast::Receiver<(Vec<i32>, EndWhy)> {
    SENDER.lock().unwrap().subscribe()
}

/// Closes the connections with these ids, as the console's disconnect list does.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn disconnect(conns: Vec<i32>) {
    end_sessions(conns, EndWhy::Server);
}

/// Closes the connections with these ids, for `why`.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn end_sessions(conns: Vec<i32>, why: EndWhy) {
    SENDER.lock().unwrap().send((conns, why)).ok();
}

#[cfg(not(any(target_os = "ios")))]
fn start_hbbs_sync() -> broadcast::Sender<(Vec<i32>, EndWhy)> {
    let (tx, _rx) = broadcast::channel::<(Vec<i32>, EndWhy)>(16);
    std::thread::spawn(move || start_hbbs_sync_async());
    return tx;
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StrategyOptions {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub config_options: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, String>,
}

struct InfoUploaded {
    uploaded: bool,
    url: String,
    last_uploaded: Option<Instant>,
    id: String,
    username: Option<String>,
    /// When the server last answered ID_NOT_FOUND, and whether the device
    /// was approved then.
    not_found: Option<(Instant, bool)>,
}

impl Default for InfoUploaded {
    fn default() -> Self {
        Self {
            uploaded: false,
            url: "".to_owned(),
            last_uploaded: None,
            id: "".to_owned(),
            username: None,
            not_found: None,
        }
    }
}

impl InfoUploaded {
    fn uploaded(url: String, id: String, username: String) -> Self {
        Self {
            uploaded: true,
            url,
            last_uploaded: None,
            id,
            username: Some(username),
            not_found: None,
        }
    }
}

/// Whether system info the server answered with ID_NOT_FOUND goes out again:
/// `not_found` is the time since that answer and whether the device was
/// approved then, None without such an answer. It goes once
/// [`SYSINFO_NOT_FOUND_RETRY`] has passed, and right away once the device is
/// `approved` and wasn't then.
fn sysinfo_retry_due(not_found: Option<(Duration, bool)>, approved: bool) -> bool {
    match not_found {
        None => true,
        Some((elapsed, was_approved)) => {
            elapsed >= SYSINFO_NOT_FOUND_RETRY || (approved && !was_approved)
        }
    }
}

#[cfg(not(target_os = "ios"))]
fn add_preset_address_book(report: &mut Value, get_option: impl Fn(&str) -> String) {
    for key in [
        keys::OPTION_PRESET_ADDRESS_BOOK_NAME,
        keys::OPTION_PRESET_ADDRESS_BOOK_TAG,
        keys::OPTION_PRESET_ADDRESS_BOOK_ALIAS,
        keys::OPTION_PRESET_ADDRESS_BOOK_NOTE,
    ] {
        let value = get_option(key);
        if !value.is_empty() {
            report[key] = json!(value);
        }
    }
}

/// What a former server set up from its console goes, in the process that
/// applies such lists: the service's on Windows and NeoDesk Headless.
/// Elsewhere the root service does it (root_channel.rs).
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn leave_former_server() {
    if !(cfg!(windows) || crate::headless::ENABLED) || crate::onboard::is_quick_support() {
        return;
    }
    let server = (!crate::hbbs_http::resource_policy::api_base().is_empty())
        .then(|| crate::fleet::Server::of(&Config::get_option(keys::OPTION_KEY)));
    crate::fleet::leave_former_server(server);
}

#[cfg(not(any(target_os = "ios")))]
#[tokio::main(flavor = "current_thread")]
async fn start_hbbs_sync_async() {
    // The kept Data protection policies hold offline and across a restart until
    // the first fetch of this run replaces them (#1464).
    crate::hbbs_http::data_protection::load_kept();
    // This --server process owns the event queue unless it is a unix session
    // deferring to a root service; mark it before any transfer so the gate
    // queues straight without racing the first fetch tick (#1464).
    crate::hbbs_http::data_protection::mark_owner_process();
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    tokio::spawn(async {
        let mut tick = tokio::time::interval(TIME_CONN);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            // Retry failed removals even while connections are paused or the
            // server was removed; neither path collects fleet results.
            crate::fleet::retry_removals();
            leave_former_server();
            crate::hbbs_http::resource_policy::sync().await;
            crate::hbbs_http::attestation::sync().await;
            crate::hbbs_http::data_protection::sync().await;
        }
    });
    let mut interval = crate::rustdesk_interval(tokio::time::interval_at(
        Instant::now() + TIME_CONN,
        TIME_CONN,
    ));
    let mut last_sent: Option<Instant> = None;
    let mut last_paused_sent: Option<Instant> = None;
    let mut last_telemetry_sent: Option<Instant> = None;
    // The regular report, which nothing the server asks for makes earlier
    let mut last_regular_report: Option<Instant> = None;
    // The server that takes the idle time (idle_time.rs)
    let mut idle_time_taken = crate::idle_time::Taken::default();
    let mut key_refused = false;
    let mut info_uploaded = InfoUploaded::default();
    let mut sysinfo_ver = "".to_owned();
    let mut telemetry_results: Vec<Value> = Vec::new();
    let mut pace = Pace::default();
    let mut nudge_gate = NudgeGate::default();
    crate::kx_minimum::mark_unmarked();
    LocalConfig::mark_connection_mode_server();
    crate::nd_device_password::mark_server();
    // The server the waiting results are for
    let mut results_for = Config::get_option(keys::OPTION_KEY);
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    crate::fleet::mark_server(&crate::fleet::Server::of(&results_for));
    loop {
        // A nudge from the ID server asks for a sealed heartbeat now
        // (rendezvous_mediator.rs), at most one per NUDGE_GAP
        let nudged = tokio::select! {
            _ = interval.tick() => false,
            _ = NUDGE.notified() => {
                if !nudge_gate.on_nudge(std::time::Instant::now()) {
                    continue;
                }
                true
            }
            _ = sleep_until(nudge_gate.due_at()) => {
                if !nudge_gate.fire_pending(std::time::Instant::now()) {
                    continue;
                }
                true
            }
        };
        hand_back_after_move();
        // Whose sealed answer this heartbeat gets, also when the settings
        // change before it arrives
        let server_key = Config::get_option(keys::OPTION_KEY);
        // The new server would take the former one's results for its own
        // commands with the same ids
        if server_key != results_for {
            if !results_for.is_empty() {
                telemetry_results.clear();
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                crate::response::take_results();
            }
            results_for = server_key.clone();
        }
        {
                let url = heartbeat_url();
                let id = Config::get_id();
                if url.is_empty() {
                    *PRO.lock().unwrap() = false;
                    // Beside the heartbeats: a slow host of the logo holds none up
                    tokio::spawn(crate::hbbs_http::neodesk::sync_client_branding());
                    crate::hbbs_http::neodesk::sync_device_enrollment().await;
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    crate::hbbs_http::neodesk::sync_device_policy().await;
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    crate::hbbs_http::recording_rule::sync().await;
                    continue;
                }
                if config::option2bool("stop-service", &Config::get_option("stop-service")) {
                    // Paused: a server that takes it hears that, and shows
                    // the computer as paused instead of offline
                    // (neodeskapp/neodesk#433). The usual heartbeat goes
                    // right after Accept connections.
                    last_sent = None;
                    if takes_paused_heartbeats(&config::Status::get(STATUS_PAUSE_REPORT), &url)
                        && last_paused_sent.map(|x| x.elapsed() >= TIME_HEARTBEAT).unwrap_or(true)
                    {
                        last_paused_sent = Some(Instant::now());
                        send_paused_heartbeat(&url, &id).await;
                    }
                    continue;
                }
                last_paused_sent = None;
                let conns = Connection::alive_conns();
                if info_uploaded.uploaded && (url != info_uploaded.url || id != info_uploaded.id) {
                    info_uploaded.uploaded = false;
                    *PRO.lock().unwrap() = false;
                }
                // For Windows:
                // We can't skip uploading sysinfo when the username is empty, because the username may
                // always be empty before login. We also need to upload the other sysinfo info.
                //
                // https://github.com/rustdesk/rustdesk/discussions/8031
                // We still need to check the username after uploading sysinfo, because
                // 1. The username may be empty when logining in, and it can be fetched after a while.
                //    In this case, we need to upload sysinfo again.
                // 2. The username may be changed after uploading sysinfo, and we need to upload sysinfo again.
                //
                // The Windows session will switch to the last user session before the restart,
                // so it may be able to get the username before login.
                // But strangely, sometimes we can get the username before login,
                // we may not be able to get the username before login after the next restart.
                let mut v = crate::get_sysinfo();
                let sys_username = v["username"].as_str().unwrap_or_default().to_string();
                // Though the username comparison is only necessary on Windows,
                // we still keep the comparison on other platforms for consistency.
                let approved = crate::hbbs_http::neodesk::enrollment_approved();
                let need_upload = (!info_uploaded.uploaded || info_uploaded.username.as_ref() != Some(&sys_username)) &&
                    info_uploaded.last_uploaded.map(|x| x.elapsed() >= UPLOAD_SYSINFO_TIMEOUT).unwrap_or(true) &&
                    sysinfo_retry_due(info_uploaded.not_found.map(|(at, was)| (at.elapsed(), was)), approved);
                if need_upload {
                    v["version"] = json!(crate::VERSION);
                    v["id"] = json!(id);
                    v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
                    add_preset_address_book(&mut v, Config::get_option);
                    let username = get_builtin_option(keys::OPTION_PRESET_USERNAME);
                    if !username.is_empty() {
                        v[keys::OPTION_PRESET_USERNAME] = json!(username);
                    }
                    let strategy_name = get_builtin_option(keys::OPTION_PRESET_STRATEGY_NAME);
                    if !strategy_name.is_empty() {
                        v[keys::OPTION_PRESET_STRATEGY_NAME] = json!(strategy_name);
                    }
                    let device_group_name = get_builtin_option(keys::OPTION_PRESET_DEVICE_GROUP_NAME);
                    if !device_group_name.is_empty() {
                        v[keys::OPTION_PRESET_DEVICE_GROUP_NAME] = json!(device_group_name);
                    }
                    let device_username = Config::get_option(keys::OPTION_PRESET_DEVICE_USERNAME);
                    if !device_username.is_empty() {
                        v["username"] = json!(device_username);
                    }
                    let device_name = Config::get_option(keys::OPTION_PRESET_DEVICE_NAME);
                    if !device_name.is_empty() {
                        v["hostname"] = json!(device_name);
                    }
                    let note = Config::get_option(keys::OPTION_PRESET_NOTE);
                    if !note.is_empty() {
                        v[keys::OPTION_PRESET_NOTE] = json!(note);
                    }
                    // Saved sign-in (L469): the server learns that this device
                    // signs in by itself before any session reports it
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    crate::server::nd_signin::add_capability_to_sysinfo(
                        &mut v,
                        crate::server::nd_signin_host::can_sign_in(),
                    );
                    let v = v.to_string();
                    let mut hash = "".to_owned();
                    if crate::is_public(&url) {
                        use sha2::{Digest, Sha256};
                        let mut hasher = Sha256::new();
                        hasher.update(url.as_bytes());
                        hasher.update(&v.as_bytes());
                        let res = hasher.finalize();
                        hash = STANDARD.encode(&res[..]);
                        let old_hash = config::Status::get("sysinfo_hash");
                        let ver = config::Status::get("sysinfo_ver"); // sysinfo_ver is the version of sysinfo on server's side
                        if hash == old_hash {
                            // When the api doesn't exist, Ok("") will be returned in test.
                            let samever = match crate::post_request(url.replace("heartbeat", "sysinfo_ver"), "".to_owned(), "").await {
                                Ok(x)  => {
                                    sysinfo_ver = x.clone();
                                    *PRO.lock().unwrap() = true;
                                    x == ver
                                }
                                _ => {
                                    false // to make sure Pro can be assigned in below post for old
                                            // hbbs pro not supporting sysinfo_ver, use false for ensuring
                                }
                            };
                            if samever {
                                info_uploaded = InfoUploaded::uploaded(url.clone(), id.clone(), sys_username);
                                log::info!("sysinfo not changed, skip upload");
                                continue;
                            }
                        }
                    }
                    match crate::post_request(url.replace("heartbeat", "sysinfo"), v, "").await {
                        Ok(x)  => {
                            if x == "SYSINFO_UPDATED" {
                                info_uploaded = InfoUploaded::uploaded(url.clone(), id.clone(), sys_username);
                                log::info!("sysinfo updated");
                                if !hash.is_empty() {
                                    config::Status::set("sysinfo_hash", hash);
                                    config::Status::set("sysinfo_ver", sysinfo_ver.clone());
                                }
                                *PRO.lock().unwrap() = true;
                            } else if x == "ID_NOT_FOUND" {
                                // Again in a minute, or once the device is
                                // approved (the server answers so while it
                                // waits)
                                info_uploaded.last_uploaded = None;
                                info_uploaded.not_found = Some((Instant::now(), approved));
                            } else {
                                info_uploaded.last_uploaded = Some(Instant::now());
                            }
                        }
                        _ => {
                            info_uploaded.last_uploaded = Some(Instant::now());
                        }
                    }
                }
                // Finished fleet tasks go out with this heartbeat, a few
                // seconds after they end rather than at the next telemetry
                // interval
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                telemetry_results.extend(crate::fleet::take_results(&crate::fleet::Server::of(&server_key)));
                // Results of response actions go out at once too
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                telemetry_results.extend(crate::response::take_results());
                // Inside an isolation's confirmation window a sealed
                // heartbeat goes at least every minute
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                let response_due = crate::response::sealed_heartbeat_due(
                    last_telemetry_sent.map(|sent| sent.elapsed()),
                );
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                let response_due = false;
                // As many as fit; none while the server refused some a
                // moment ago (result_pace.rs)
                let mut results = pace.take(&mut telemetry_results, 0, std::time::Instant::now());
                if conns.is_empty()
                    && results.is_empty()
                    && !nudged
                    && !response_due
                    && last_sent.map(|x| x.elapsed() < TIME_HEARTBEAT).unwrap_or(false)
                {
                    // No heartbeat this tick, but a device that waits for
                    // its approval asks every few seconds (enrollment.rs
                    // approval_retry), not at the heartbeat's pace
                    crate::hbbs_http::neodesk::sync_device_enrollment().await;
                    continue;
                }
                last_sent = Some(Instant::now());
                // What the background service can do goes into the identity
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                crate::root_channel::refresh().await;
                let mut v = Value::default();
                v["id"] = json!(id);
                v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
                v["ver"] = json!(hbb_common::get_version_number(crate::VERSION));
                if !conns.is_empty() {
                    v["conns"] = json!(conns);
                }
                let modified_at = LocalConfig::get_option("strategy_timestamp").parse::<i64>().unwrap_or(0);
                v["modified_at"] = json!(modified_at);
                crate::hbbs_http::neodesk::merge_device_identity(&mut v);
                // How long the computer has been running. A NeoDesk server
                // counts a start after a restart it sent as the computer
                // being back, also when it restarted faster than the signal
                // server's offline timeout (neodeskapp/neodesk#769); it
                // reads the field only from the sealed heartbeat
                v["uptime_seconds"] = json!(hbb_common::sysinfo::System::new().uptime());
                // The newest key exchange version this app speaks, for the
                // list of devices the server's minimum would shut out
                // (kx_minimum.rs); counted only from the sealed heartbeat
                v["kx_version"] = json!(hbb_common::kx2::VERSION);
                // An installed Companion's kind, version and profile, for its
                // update (updater/companion.rs)
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                crate::updater::companion::add_heartbeat_fields(&mut v);
                // How the update of NeoDesk Headless stands
                #[cfg(any(target_os = "linux", windows))]
                if crate::headless::ENABLED {
                    v["headless_update"] = crate::updater::headless::report();
                }
                // What this device did with the password the console set;
                // the server counts it only inside the sealed envelope
                if let Some(report) = crate::nd_device_password::report() {
                    v["device_password"] = report;
                }
                // The hybrid key the server seals packets for this device to
                if let Some(key) = crate::nd_packet::heartbeat_field() {
                    v[crate::nd_packet::HEARTBEAT_FIELD] = key;
                }
                // The state of the lasting response actions, counted by the
                // server only from the sealed heartbeat
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                if let Some(report) = crate::response::report() {
                    v["response_report"] = report;
                }
                let asked_for = !results.is_empty() || nudged || response_due;
                let regular = crate::idle_time::is_regular(
                    asked_for,
                    last_regular_report.map(|sent| sent.elapsed()),
                    telemetry_interval(&id),
                );
                let telemetry_due = asked_for
                    || regular
                    || last_telemetry_sent
                        .map(|sent| sent.elapsed() >= telemetry_interval(&id))
                        .unwrap_or(true);
                let secure_command_poll = config::is_remote_connection_mode_controlled();
                if telemetry_due {
                    v["telemetry_schema"] = json!(1);
                    let mut telemetry_payload = telemetry::heartbeat();
                    if !results.is_empty() {
                        telemetry_payload["results"] = Value::Array(results.clone());
                    }
                    if regular {
                        last_regular_report = Some(Instant::now());
                        if idle_time_taken.by(&url, &server_key) {
                            crate::idle_time::add_to(&mut telemetry_payload);
                        }
                    }
                    v["telemetry"] = telemetry_payload;
                    last_telemetry_sent = Some(Instant::now());
                }
                let telemetry_base = url.trim_end_matches("/api/heartbeat");
                let use_secure_request = telemetry_due
                    || secure_command_poll
                    || v.get("companion_rollout_protocol").is_some();
                let server_telemetry_key = if use_secure_request {
                    Some(crate::hbbs_http::neodesk::telemetry_server_key().await)
                } else {
                    None
                };
                // Sealed and sent in its turn (sealed_turn.rs)
                let exchange = async {
                    let mut reply = telemetry::ReplyKey::Lasting;
                    let sealing = match server_telemetry_key {
                        Some(Ok(Some(key))) => {
                            match telemetry::seal_payload(&v, &key, &id, &Call::heartbeat()) {
                                Ok(sealed) => {
                                    reply = sealed.reply;
                                    Sealing::Sealed(sealed.envelope)
                                }
                                Err(err) => {
                                    log::warn!("NeoDesk telemetry payload was not sealed: {err}");
                                    Sealing::Failed
                                }
                            }
                        }
                        Some(Ok(None)) => Sealing::NoKey,
                        Some(Err(err)) => {
                            log::debug!("NeoDesk telemetry key unavailable: {err}");
                            Sealing::Failed
                        }
                        None => Sealing::NotDue,
                    };
                    let request = heartbeat_request(
                        &v,
                        sealing,
                        telemetry_base.starts_with("https://"),
                        &mut key_refused,
                    );
                    if telemetry_due && request.get("telemetry").is_none() && request.get("neodesk_envelope").is_none() {
                        log::debug!("NeoDesk telemetry omitted from a heartbeat that is not sealed");
                    }
                    let response = crate::common::post_request_with_status(url.clone(), request.to_string(), "").await;
                    (response, reply)
                };
                let (response, reply) = if use_secure_request {
                    crate::hbbs_http::sealed_turn::in_turn(exchange).await
                } else {
                    exchange.await
                };
                let (status, text) = match response {
                    Ok((status, text)) => (status, Some(text)),
                    Err(_) => (0, None),
                };
                let key_was_gone = text.as_deref().map_or(false, |text| {
                    crate::hbbs_http::neodesk::refetch_telemetry_key_if_gone(text)
                });
                let answer = text
                    .as_deref()
                    .and_then(|text| read_heartbeat_answer(text, |envelope| telemetry::open_response(envelope, &reply)));
                let outcome = outcome_of(status, answer.as_ref(), key_was_gone);
                // Nothing but an answer in format 2 is one to a request in it
                if outcome == Outcome::Failed && text.is_some() && matches!(reply, telemetry::ReplyKey::OneTime(_)) {
                    crate::hbbs_http::neodesk::refetch_telemetry_key("a sealed heartbeat got an unsealed answer");
                }
                // Whatever is not delivered goes again
                if key_was_gone {
                    last_telemetry_sent = None;
                }
                let extras = v["telemetry"]["snapshots"].is_array();
                if extras && matches!(outcome, Outcome::Failed | Outcome::KeyGone) {
                    telemetry::report_hardware_again();
                }
                let again = pace.after(
                    outcome,
                    std::mem::take(&mut results),
                    extras,
                    std::time::Instant::now(),
                );
                if !again.is_empty() {
                    log::warn!("heartbeat with {} results not delivered ({outcome:?}), sending them again", again.len());
                    telemetry_results.splice(0..0, again);
                }
                if text.is_some() {
                    let sealed = answer.as_ref().filter(|answer| answer.sealed);
                    idle_time_taken.note(use_secure_request, sealed.map(|answer| &answer.sealed_only), &url, &server_key);
                    // A command's expiry counts from here
                    let arrived = std::time::Instant::now();
                    if let Some(answer) = answer {
                        let HeartbeatAnswer { fields: mut rsp, mut sealed_only, sealed: secure_response } = answer;
                        if secure_response {
                            let note = pause_report_note(&url, &sealed_only);
                            if config::Status::get(STATUS_PAUSE_REPORT) != note {
                                config::Status::set(STATUS_PAUSE_REPORT, note);
                            }
                        }
                        crate::hbbs_http::neodesk::note_heartbeat_error(rsp.get("error").and_then(Value::as_str));
                        if rsp.get("enrollment").and_then(Value::as_str) == Some("unknown") {
                            crate::hbbs_http::neodesk::note_server_lacks_device();
                        }
                        if rsp.remove("sysinfo").is_some() {
                            info_uploaded.uploaded = false;
                            info_uploaded.not_found = None;
                            config::Status::set("sysinfo_hash", "".to_owned());
                            log::info!("sysinfo required to forcely update");
                        }
                        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                        crate::hbbs_http::attestation::note_heartbeat_answer(&rsp);
                        if let Some(conns)  = rsp.remove("disconnect") {
                                if let Ok(conns) = serde_json::from_value::<Vec<i32>>(conns) {
                                    SENDER.lock().unwrap().send((conns, EndWhy::Server)).ok();
                                }
                        }
                        if let Some(rsp_modified_at) = sealed_only.remove("modified_at") {
                            if let Ok(rsp_modified_at) = serde_json::from_value::<i64>(rsp_modified_at) {
                                if rsp_modified_at != modified_at {
                                    LocalConfig::set_option("strategy_timestamp".to_string(), rsp_modified_at.to_string());
                                }
                            }
                        }
                        if let Some(strategy) = sealed_only.remove("strategy") {
                            if let Ok(strategy) = serde_json::from_value::<StrategyOptions>(strategy) {
                                log::info!("strategy updated");
                                #[cfg(all(target_os = "linux", feature = "drm"))]
                                let drm_capture_was_on = crate::platform::linux::drm_login_screen_allowed();
                                handle_config_options(strategy.config_options);
                                #[cfg(all(target_os = "linux", feature = "drm"))]
                                crate::platform::linux::sync_drm_capture_to_service(drm_capture_was_on).await;
                            }
                        } else if secure_response {
                            handle_no_strategy();
                        }
                        // A command that arrives after a move is the former
                        // server's, whose revisions mean nothing to the new one
                        let same_server = server_key == Config::get_option(keys::OPTION_KEY);
                        if let Some(command) =
                            sealed_only.remove("connection_mode_command").filter(|_| same_server)
                        {
                            if secure_response && telemetry_base.starts_with("https://") {
                                let result =
                                    telemetry::process_connection_mode_command(&command);
                                let status = result
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .unwrap_or("rejected");
                                if matches!(status, "applied" | "already_applied") {
                                    log::info!(
                                        "connection mode command {}: {}",
                                        result
                                            .get("command_id")
                                            .and_then(Value::as_str)
                                            .unwrap_or(""),
                                        status
                                    );
                                }
                            } else {
                                log::warn!(
                                    "Ignoring connection mode command without HTTPS-protected envelope"
                                );
                            }
                        }
                        // The oldest key exchange version the server accepts
                        // from a peer; only a sealed answer says it
                        if secure_response {
                            crate::kx_minimum::note_sealed(
                                sealed_only.get(crate::kx_minimum::FIELD),
                                &server_key,
                            );
                        }
                        // How old an audit record it takes; only a sealed
                        // answer says it
                        if secure_response {
                            crate::hbbs_http::record_age::note(
                                telemetry_base,
                                sealed_only.get(crate::hbbs_http::record_age::FIELD),
                                matches!(reply, telemetry::ReplyKey::OneTime(_)),
                            );
                        }
                        // The device's own access policy, which the Companion
                        // follows (onboard/companion.rs); only a sealed answer
                        // says whether it has one
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if secure_response {
                            crate::onboard::companion::note_access_policy(
                                sealed_only.get("access_policy"),
                            );
                        }
                        // Whether the permanent password lets anyone in, as
                        // the server decides it for this device (#1017); only
                        // a sealed answer says it
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if secure_response {
                            crate::onboard::note_unattended_access(
                                sealed_only.get(crate::onboard::unattended_off::FIELD),
                            );
                        }
                        // The Companion's badge while the chat socket is down
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if let Some(count) = sealed_only.remove("tickets_unread").and_then(|v| v.as_u64()) {
                            crate::nd_tickets::set_unread(count);
                        }
                        if secure_response {
                            crate::nd_packet::note_answer(sealed_only.get(crate::nd_packet::WANTED_FIELD));
                        }
                        // The password the console set, sealed once more to
                        // this device's key, and the end of the one a former
                        // server set (nd_device_password.rs)
                        let push = sealed_only.remove("device_password");
                        if secure_response && same_server {
                            crate::nd_device_password::note_answer(
                                push.as_ref(),
                                &server_key,
                                crate::hbbs_http::neodesk::approved_here(&id),
                            );
                        }
                        // Where an installed Companion's update is; only a
                        // sealed answer says whether there is one
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if secure_response {
                            crate::updater::companion::note_heartbeat_answer(
                                telemetry_base,
                                sealed_only.get("companion_update"),
                            );
                        }
                        // The lasting state, from a sealed answer only; an
                        // answer without it counts toward the silent-server
                        // release
                        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                        if secure_response {
                            crate::response::on_sealed_answer(sealed_only.get("response_state"));
                        }
                        // The background service has work: it asks the
                        // server itself (root_channel.rs)
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        if sealed_only.remove(crate::root_channel::CHECK_FIELD) == Some(Value::Bool(true)) {
                            crate::root_channel::ask_now().await;
                        }
                        if let Some(commands) = sealed_only.remove("telemetry_commands") {
                            if let Ok(commands) = serde_json::from_value::<Vec<Value>>(commands) {
                                telemetry_results.extend(telemetry::process_commands_at(
                                    &commands,
                                    arrived,
                                    &server_key,
                                ));
                            }
                        }
                    }
                }
                // Beside the heartbeats: a slow host of the logo holds none up
                tokio::spawn(crate::hbbs_http::neodesk::sync_client_branding());
                crate::hbbs_http::neodesk::sync_device_enrollment().await;
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                crate::hbbs_http::neodesk::sync_device_policy().await;
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                crate::hbbs_http::recording_rule::sync().await;
        }
    }
}

// Wakes the heartbeat loop for a nudged heartbeat.
#[cfg(not(any(target_os = "ios")))]
lazy_static::lazy_static! {
    static ref NUDGE: tokio::sync::Notify = tokio::sync::Notify::new();
}

/// The ID server asked for a sealed heartbeat now (wire format section 7).
/// The nudge carries nothing: what the device does comes from the answer.
#[cfg(not(any(target_os = "ios")))]
pub fn nudge() {
    NUDGE.notify_one();
}

/// The time between two nudged heartbeats at least.
const NUDGE_GAP: Duration = Duration::from_secs(5);

/// The limit of nudged heartbeats: one per [`NUDGE_GAP`]; a nudge inside
/// the gap is remembered and answered when the gap ends, so a burst costs
/// at most one extra heartbeat per gap.
#[derive(Default)]
struct NudgeGate {
    last: Option<std::time::Instant>,
    pending: bool,
}

impl NudgeGate {
    /// A nudge arrived: true when the heartbeat goes now.
    fn on_nudge(&mut self, now: std::time::Instant) -> bool {
        match self.last {
            Some(last) if now.duration_since(last) < NUDGE_GAP => {
                self.pending = true;
                false
            }
            _ => {
                self.last = Some(now);
                self.pending = false;
                true
            }
        }
    }

    /// When a remembered nudge is due.
    fn due_at(&self) -> Option<std::time::Instant> {
        if self.pending {
            self.last.map(|last| last + NUDGE_GAP)
        } else {
            None
        }
    }

    /// The remembered nudge's time came: true when the heartbeat goes now.
    fn fire_pending(&mut self, now: std::time::Instant) -> bool {
        match self.due_at() {
            Some(at) if now >= at => {
                self.pending = false;
                self.last = Some(now);
                true
            }
            _ => false,
        }
    }
}

async fn sleep_until(at: Option<std::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending::<()>().await,
    }
}

/// Fields of a heartbeat answer that count only from inside the sealed
/// envelope. They run commands on the device and change its settings, and
/// the plain fields can come from anyone between the device and the server.
#[cfg(not(target_os = "ios"))]
const SEALED_ONLY: &[&str] = &[
    "telemetry_commands",
    "root_check",
    "connection_mode_command",
    "strategy",
    "modified_at",
    "tickets_unread",
    "access_policy",
    "device_password",
    "companion_update",
    "pause_report",
    "min_kx_version",
    "response_state",
    "unattended_access",
    crate::nd_packet::WANTED_FIELD,
    crate::hbbs_http::record_age::FIELD,
    crate::idle_time::TAKEN_FIELD,
];

/// Status key with the heartbeat URL whose server said, in its last sealed
/// answer (pause_report), that it takes paused heartbeats. An older server
/// would take a paused heartbeat for a sign of life and show the computer
/// online, so it gets none.
#[cfg(not(target_os = "ios"))]
const STATUS_PAUSE_REPORT: &str = "pause_report_url";

/// What to note after a sealed heartbeat answer from `url`: the URL when
/// the answer said pause_report, else nothing.
#[cfg(not(target_os = "ios"))]
fn pause_report_note(url: &str, sealed_only: &HashMap<String, Value>) -> String {
    if sealed_only.get("pause_report") == Some(&Value::Bool(true)) {
        url.to_owned()
    } else {
        String::new()
    }
}

/// Whether the server at `url` takes paused heartbeats, by the note of the
/// last sealed answer.
#[cfg(not(target_os = "ios"))]
fn takes_paused_heartbeats(noted: &str, url: &str) -> bool {
    !url.is_empty() && noted == url
}

/// The heartbeat of a paused computer: who it is and that it is paused,
/// without load figures, connections or telemetry.
#[cfg(not(target_os = "ios"))]
fn paused_heartbeat(id: &str, uuid: &str, ver: i64) -> Value {
    json!({
        "id": id,
        "uuid": uuid,
        "ver": ver,
        "paused": true,
    })
}

/// How far sealing a heartbeat got.
#[cfg(not(target_os = "ios"))]
enum Sealing {
    /// This one needs no envelope.
    NotDue,
    Sealed(Value),
    /// The server has no key at all, such as RustDesk Server Pro.
    NoKey,
    /// Its key can't be had or was refused, or sealing itself failed.
    Failed,
}

/// What goes out for the heartbeat `v`. When sealing failed it is no more
/// than what keeps the computer online, also over HTTPS, and `failed` keeps
/// it so for the heartbeats that aren't sealed, until sealing works again.
/// Over plain HTTP nothing else goes out unsealed.
#[cfg(not(target_os = "ios"))]
fn heartbeat_request(v: &Value, sealing: Sealing, https: bool, failed: &mut bool) -> Value {
    let who = json!({"id": v["id"], "uuid": v["uuid"]});
    match sealing {
        Sealing::Sealed(envelope) => {
            *failed = false;
            let mut request = who;
            request["neodesk_envelope"] = envelope;
            return request;
        }
        Sealing::NoKey => *failed = false,
        Sealing::Failed => *failed = true,
        Sealing::NotDue => {}
    }
    if https && !*failed {
        v.clone()
    } else {
        who
    }
}

/// Sends the paused heartbeat, sealed with the device's key: the server
/// takes a pause only from the device itself. Without the server's key it
/// sends nothing, and the computer shows as offline as before.
#[cfg(not(target_os = "ios"))]
async fn send_paused_heartbeat(url: &str, id: &str) {
    let body = paused_heartbeat(
        id,
        &crate::encode64(hbb_common::get_uuid()),
        hbb_common::get_version_number(crate::VERSION),
    );
    let key = match crate::hbbs_http::neodesk::fetch_telemetry_server_key().await {
        Ok(key) => key,
        Err(err) => {
            log::debug!("paused heartbeat not sent, no server key: {err}");
            return;
        }
    };
    let exchange = async {
        let sealed = match telemetry::seal_payload(&body, &key, id, &Call::heartbeat()) {
            Ok(sealed) => sealed,
            Err(err) => {
                log::warn!("paused heartbeat not sealed: {err}");
                return None;
            }
        };
        let request = json!({
            "id": id,
            "uuid": body["uuid"],
            "neodesk_envelope": sealed.envelope,
        });
        Some((crate::post_request(url.to_owned(), request.to_string(), "").await, sealed.reply))
    };
    let Some((answer, reply)) = crate::hbbs_http::sealed_turn::in_turn(exchange).await else {
        return;
    };
    match answer {
        // Its answer carries the lasting response state like any other
        // heartbeat's (response/mod.rs)
        Ok(text) => {
            let key_was_gone = crate::hbbs_http::neodesk::refetch_telemetry_key_if_gone(&text);
            let answer = read_heartbeat_answer(&text, |envelope| {
                telemetry::open_response(envelope, &reply)
            })
            .filter(|answer| answer.sealed);
            // Nothing but an answer in format 2 is one to a request in it
            if answer.is_none()
                && !key_was_gone
                && matches!(reply, telemetry::ReplyKey::OneTime(_))
            {
                crate::hbbs_http::neodesk::refetch_telemetry_key("a paused heartbeat got an unsealed answer");
            }
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            if let Some(answer) = answer {
                crate::response::on_sealed_answer(answer.sealed_only.get("response_state"));
            }
        }
        Err(err) => log::debug!("paused heartbeat failed: {err}"),
    }
}

/// Whether the results of a sealed heartbeat arrived: the server's sealed
/// answer says so, and nothing else does. A proxy's error page, a refusal
/// and an answer of a server that could not open the heartbeat are answers
/// too, some with status 200.
#[cfg(not(target_os = "ios"))]
fn outcome_of(status: u16, answer: Option<&HeartbeatAnswer>, key_was_gone: bool) -> Outcome {
    match answer {
        Some(answer) if answer.sealed => Outcome::Delivered,
        _ if key_was_gone => Outcome::KeyGone,
        _ if status == 413 => Outcome::TooLarge,
        _ => Outcome::Failed,
    }
}

/// A heartbeat answer as the sync loop reads it.
#[cfg(not(target_os = "ios"))]
struct HeartbeatAnswer {
    /// The plain fields, with the fields of the sealed envelope over them,
    /// without the [`SEALED_ONLY`] ones.
    fields: HashMap<String, Value>,
    /// The [`SEALED_ONLY`] fields from inside the envelope.
    sealed_only: HashMap<String, Value>,
    /// True when an envelope signed with the server key opened.
    sealed: bool,
}

#[cfg(not(target_os = "ios"))]
fn read_heartbeat_answer(
    text: &str,
    open: impl FnOnce(&Value) -> Result<Value, String>,
) -> Option<HeartbeatAnswer> {
    let mut fields = serde_json::from_str::<HashMap<String, Value>>(text).ok()?;
    fields.retain(|key, _| !SEALED_ONLY.contains(&key.as_str()));
    let mut sealed_only = HashMap::new();
    let mut sealed = false;
    if let Some(envelope) = fields.remove("neodesk_envelope") {
        match open(&envelope) {
            Ok(response) => {
                sealed = true;
                for (key, value) in response.as_object().into_iter().flatten() {
                    if SEALED_ONLY.contains(&key.as_str()) {
                        sealed_only.insert(key.clone(), value.clone());
                    } else {
                        fields.insert(key.clone(), value.clone());
                    }
                }
            }
            Err(err) => log::warn!("NeoDesk response decryption failed: {err}"),
        }
    }
    Some(HeartbeatAnswer {
        fields,
        sealed_only,
        sealed,
    })
}

fn heartbeat_url() -> String {
    let url = crate::common::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    );
    if url.is_empty() || crate::is_public(&url) {
        return "".to_owned();
    }
    format!("{}/api/heartbeat", url)
}

/// The config option of the update channel ("stable" or "beta").
pub const OPTION_UPDATE_CHANNEL: &str = "update-channel";

/// The device audit file is written while this option is `Y`
/// (device_audit.rs).
pub const OPTION_AUDIT_FILE: &str = "nd-audit-file";
/// File transfers in the device audit file carry file names while this
/// option is `Y`.
pub const OPTION_AUDIT_FILE_NAMES: &str = "nd-audit-file-names";

/// Settings a NeoDesk server may set on a managed computer through its
/// strategy options (A267): Install updates automatically, the same for
/// NeoDesk Headless, the update channel, the two switches of the device
/// audit file and Share idle time with the server. While the last
/// strategy sets one, its value is the server's, the window shows it as
/// managed by the administrator, and neither the window nor another
/// process changes it through the service.
pub const SERVER_MANAGED_OPTIONS: [&str; 6] = [
    keys::OPTION_ALLOW_AUTO_UPDATE,
    keys::OPTION_ALLOW_HEADLESS_AUTO_UPDATE,
    OPTION_UPDATE_CHANNEL,
    OPTION_AUDIT_FILE,
    OPTION_AUDIT_FILE_NAMES,
    crate::idle_time::OPTION,
];

/// Config option with the keys of [`SERVER_MANAGED_OPTIONS`] the last
/// strategy set, comma separated. Only the strategy writes it.
pub const OPTION_SERVER_MANAGED: &str = "nd-server-managed";

/// Config option with the device's own values of the options the server
/// manages, from before the server set them, as a JSON object ("" for no
/// value). They come back when the server stops setting them. Only the
/// strategy writes it.
pub const OPTION_SERVER_MANAGED_OWN: &str = "nd-server-managed-own";

/// Whether `value` is one a server may give a managed option: Y or N for
/// Install updates automatically, stable or beta for the channel.
fn managed_value_valid(key: &str, value: &str) -> bool {
    match key {
        keys::OPTION_ALLOW_AUTO_UPDATE
        | keys::OPTION_ALLOW_HEADLESS_AUTO_UPDATE
        | OPTION_AUDIT_FILE
        | OPTION_AUDIT_FILE_NAMES
        | crate::idle_time::OPTION => matches!(value, "Y" | "N"),
        OPTION_UPDATE_CHANNEL => matches!(value, "stable" | "beta"),
        _ => false,
    }
}

/// Whether the last strategy set `key`, by the managed list in `options`
/// (the service's config options, or the window's copy of them).
pub fn is_server_managed(options: &HashMap<String, String>, key: &str) -> bool {
    SERVER_MANAGED_OPTIONS.contains(&key)
        && options
            .get(OPTION_SERVER_MANAGED)
            .map_or(false, |list| list.split(',').any(|k| k == key))
}

/// Keeps the server's values in options another process hands the service
/// (the window's settings): a managed option and the managed list stay as
/// the strategy left them in `current`.
pub fn keep_server_managed(
    incoming: &mut HashMap<String, String>,
    current: &HashMap<String, String>,
) {
    let managed = SERVER_MANAGED_OPTIONS
        .iter()
        .copied()
        .filter(|key| is_server_managed(current, key))
        .chain([OPTION_SERVER_MANAGED, OPTION_SERVER_MANAGED_OWN]);
    for key in managed {
        match current.get(key) {
            Some(value) => {
                incoming.insert(key.to_owned(), value.clone());
            }
            None => {
                incoming.remove(key);
            }
        }
    }
}

/// Options a server without permission may not set, though the person may.
/// Unlike [`crate::settings_lock::LOCKED_OPTIONS`], which also holds the
/// person to administrator rights, these stay the person's to change: the
/// update channel is a plain check box on the settings page, so only an
/// unallowed server is held back from steering it.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const SERVER_ONLY_LOCKED_OPTIONS: &[&str] = &[OPTION_UPDATE_CHANNEL];

fn strategy_option_locked(key: &str) -> bool {
    // The managed list is the client's own record of the strategy
    if key == OPTION_SERVER_MANAGED || key == OPTION_SERVER_MANAGED_OWN {
        return true;
    }
    // The minimum key exchange version and its server come only from the
    // sealed answer
    if key == crate::kx_minimum::OPTION || key == crate::kx_minimum::SERVER_OPTION {
        return true;
    }
    // Whose server the person's own yes to idle time is for as well
    if key == crate::idle_time::SERVER_OPTION {
        return true;
    }
    // How it stands with the console's password is the device's own record
    if key == crate::nd_device_password::OPTION {
        return true;
    }
    // What became of a former server's Wazuh agent is the device's own record
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if key == crate::fleet::wazuh::NOTICE_OPTION {
        return true;
    }
    // No server allows itself, and until it is allowed it leaves alone what a
    // person needs an administrator for
    if matches!(
        key,
        crate::server_rights::OPTION
            | crate::server_rights::SET_KEY
            | crate::server_rights::SET_BY
            | crate::server_rights::PRESET_TAKEN
            | crate::server_rights::INVITED_TAKEN
            | crate::server_rights::NEW_SERVICE
            | crate::server_rights::OVER_HTTP
    ) {
        return true;
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if (crate::settings_lock::LOCKED_OPTIONS.contains(&key)
        || SERVER_ONLY_LOCKED_OPTIONS.contains(&key))
        && crate::server_rights::leaves_locked_settings()
    {
        return true;
    }
    // Who joined NeoDesk Headless said whether its shell runs as root
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if key == crate::headless::OPTION_SHELL_ROOT {
        return true;
    }
    // The shell rules come with the device policy alone
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if key == crate::headless::OPTION_ORG_SHELL {
        return true;
    }
    // What only the service writes for itself: the record of the display
    // settings Windows privacy mode changed, which it writes back beneath HKLM
    if config::HOST_OPTIONS.contains(&key) {
        return true;
    }
    // The isolation note is the client's own record of its state; the
    // servers stay as they are while a block or an isolation is in force
    // (docs/response-actions.md, "Server settings are locked")
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if key == crate::response::NOTE_OPTION
        || (crate::response::servers_locked() && crate::settings_lock::SERVER_OPTIONS.contains(&key))
    {
        return true;
    }
    // Whether the device follows its organization's device policy is the
    // client's own record too (onboard/mod.rs OPTION_ORG_MANAGED)
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if key == crate::onboard::OPTION_ORG_MANAGED {
        return true;
    }
    // The server's unattended access decision comes only from the sealed
    // answer's own field (onboard/unattended_off.rs, #1017)
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if key == crate::onboard::unattended_off::OPTION {
        return true;
    }
    // Bake-in override-* / overwrite maps must win over heartbeat strategy.
    if crate::ui_interface::is_option_fixed(key) {
        return true;
    }
    if matches!(key, "conn-type" | "remote-connection-mode") {
        return true;
    }
    // Support Agent: never accept server/network flips that would leave incoming-only fleet.
    if config::is_incoming_only() {
        matches!(
            key,
            keys::OPTION_CUSTOM_RENDEZVOUS_SERVER
                | keys::OPTION_RELAY_SERVER
                | keys::OPTION_API_SERVER
                | keys::OPTION_KEY
                | "disable-settings"
                | "hide-server-settings"
                | "hide-help-cards"
        )
    } else {
        false
    }
}

fn handle_config_options(config_options: HashMap<String, String>) {
    store_strategy_options(config_options, || {});
}

/// [`handle_config_options`], with `meanwhile` run between reading the
/// options and storing them (tests).
fn store_strategy_options(config_options: HashMap<String, String>, meanwhile: impl FnOnce()) {
    let mut options = Config::get_options();
    let default_settings = config::DEFAULT_SETTINGS.read().unwrap().clone();
    apply_strategy_options(
        &mut options,
        &config_options,
        &default_settings,
        strategy_option_locked,
    );
    meanwhile();
    // Stored keeping the service's own record as it is at this moment, so
    // privacy mode writing or clearing it meanwhile is neither undone nor
    // lost
    Config::set_options_from_other_process(options);
}

/// The server no longer sets any of [`SERVER_MANAGED_OPTIONS`] when a
/// sealed heartbeat answer has no strategy: while its update policy sets
/// one, the server sends it in every sealed answer. Hands them back to the
/// device then.
pub(crate) fn handle_no_strategy() {
    if Config::get_option(OPTION_SERVER_MANAGED).is_empty() {
        return;
    }
    log::info!("the server no longer manages settings of this computer");
    handle_config_options(HashMap::new());
}

/// The device moved to another server, and the one that manages some of
/// [`SERVER_MANAGED_OPTIONS`] can't hand them back any more: a server that
/// isn't NeoDesk's never says so, and the window would keep them locked.
/// They go back to the device; the new server's strategy sets its own.
fn hand_back_after_move() {
    if managed_by_former_server(&Config::get_options()) {
        handle_no_strategy();
    }
    let options = Config::get_options();
    let managed = is_server_managed(&options, crate::idle_time::OPTION);
    crate::idle_time::end_after_move(&options, managed);
}

fn managed_by_former_server(options: &HashMap<String, String>) -> bool {
    options.get(OPTION_SERVER_MANAGED).map_or(false, |list| !list.is_empty())
        && crate::kx_minimum::from_former_server(options)
}

/// Puts a strategy's `config_options` into `options`, all but the `locked`
/// ones, and records in [`OPTION_SERVER_MANAGED`] which of
/// [`SERVER_MANAGED_OPTIONS`] it sets. A managed option with a value it
/// can't take is left out; one the strategy leaves out or empties is no
/// longer managed and goes back to the device's own value from before the
/// server set it ([`OPTION_SERVER_MANAGED_OWN`]).
fn apply_strategy_options(
    options: &mut HashMap<String, String>,
    config_options: &HashMap<String, String>,
    default_settings: &HashMap<String, String>,
    locked: impl Fn(&str) -> bool,
) {
    let was_managed: Vec<&str> = SERVER_MANAGED_OPTIONS
        .iter()
        .copied()
        .filter(|key| is_server_managed(options, key))
        .collect();
    let mut own: HashMap<String, String> = options
        .get(OPTION_SERVER_MANAGED_OWN)
        .and_then(|own| serde_json::from_str(own).ok())
        .unwrap_or_default();
    let mut managed = Vec::new();
    for (k, v) in config_options.iter() {
        if locked(k) {
            log::debug!("strategy skipped locked option {k}");
            continue;
        }
        if let Some(key) = SERVER_MANAGED_OPTIONS.iter().find(|key| **key == k.as_str()) {
            // Not set by the server: the device keeps its own value
            if v.is_empty() {
                continue;
            }
            if !managed_value_valid(k, v) {
                log::warn!("strategy skipped {k}: it takes no {v:?}");
                continue;
            }
            if !was_managed.contains(key) {
                own.insert(
                    key.to_string(),
                    options.get(*key).cloned().unwrap_or_default(),
                );
            }
            managed.push(*key);
        }
        // Priority: user config > default advanced options.
        // Only when default advanced options are also empty, remove user option (fallback to built-in default);
        // otherwise insert an empty value so user config remains present.
        if v.is_empty() && default_settings.get(k).map_or("", |v| v).is_empty() {
            options.remove(k);
        } else {
            options.insert(k.to_string(), v.to_string());
        }
    }
    // What the server no longer sets goes back to the device's own value;
    // without one (managed before the device kept them) to the default
    for key in was_managed {
        if managed.contains(&key) {
            continue;
        }
        match own.remove(key) {
            Some(value) if !value.is_empty() => {
                options.insert(key.to_owned(), value);
            }
            _ => {
                options.remove(key);
            }
        }
    }
    own.retain(|key, _| managed.contains(&key.as_str()));
    if managed.is_empty() {
        options.remove(OPTION_SERVER_MANAGED);
    } else {
        managed.sort_unstable();
        options.insert(OPTION_SERVER_MANAGED.to_owned(), managed.join(","));
    }
    if own.is_empty() {
        options.remove(OPTION_SERVER_MANAGED_OWN);
    } else {
        options.insert(
            OPTION_SERVER_MANAGED_OWN.to_owned(),
            serde_json::to_string(&own).unwrap_or_default(),
        );
    }
}

#[allow(unused)]
#[cfg(not(any(target_os = "ios")))]
pub fn is_pro() -> bool {
    *PRO.lock().unwrap() || crate::common::is_custom_client()
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
mod tests {
    use std::time::Duration;

    use serde_json::{json, Value};

    use super::{
        apply_strategy_options, is_server_managed, keep_server_managed, read_heartbeat_answer,
        sysinfo_retry_due, telemetry_interval, HeartbeatAnswer, OPTION_SERVER_MANAGED, OPTION_SERVER_MANAGED_OWN, SYSINFO_NOT_FOUND_RETRY,
        TIME_TELEMETRY,
    };
    use std::collections::HashMap;

    #[cfg(not(target_os = "ios"))]
    #[test]
    fn sysinfo_keeps_preset_address_book_metadata_without_the_password() {
        use super::{add_preset_address_book, keys};

        let mut report = json!({"username": "desktop-user"});
        add_preset_address_book(&mut report, |key| match key {
            keys::OPTION_PRESET_ADDRESS_BOOK_NAME => "Book".to_owned(),
            keys::OPTION_PRESET_ADDRESS_BOOK_TAG => "Tag".to_owned(),
            keys::OPTION_PRESET_ADDRESS_BOOK_ALIAS => "Alias".to_owned(),
            keys::OPTION_PRESET_ADDRESS_BOOK_PASSWORD => "test-password".to_owned(),
            keys::OPTION_PRESET_ADDRESS_BOOK_NOTE => "Note".to_owned(),
            _ => String::new(),
        });

        assert_eq!(
            report,
            json!({
                "username": "desktop-user",
                "preset-address-book-name": "Book",
                "preset-address-book-tag": "Tag",
                "preset-address-book-alias": "Alias",
                "preset-address-book-note": "Note",
            })
        );
    }

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_strategy_manages_the_update_settings_it_sets() {
        let mut options = map(&[("update-channel", "beta"), ("allow-auto-update", "Y")]);
        let strategy = map(&[
            ("update-channel", "stable"),
            ("allow-auto-update", "N"),
            ("enable-audio", "N"),
        ]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |_| false);
        assert_eq!(options["update-channel"], "stable");
        assert_eq!(options["allow-auto-update"], "N");
        assert_eq!(options["enable-audio"], "N");
        assert_eq!(options[OPTION_SERVER_MANAGED], "allow-auto-update,update-channel");
        assert!(is_server_managed(&options, "update-channel"));
        assert!(is_server_managed(&options, "allow-auto-update"));
        // Only the update settings count as managed
        assert!(!is_server_managed(&options, "enable-audio"));

        // The next strategy sets the channel only: Install updates
        // automatically is the user's again, with the user's own value
        let strategy = map(&[("update-channel", "beta")]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |_| false);
        assert_eq!(options[OPTION_SERVER_MANAGED], "update-channel");
        assert!(!is_server_managed(&options, "allow-auto-update"));
        assert_eq!(options["allow-auto-update"], "Y");

        // A strategy without them manages nothing
        let strategy = map(&[("enable-audio", "Y")]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |_| false);
        assert!(!options.contains_key(OPTION_SERVER_MANAGED));
        assert!(!is_server_managed(&options, "update-channel"));
    }

    /// A policy sets the idle time's switch and hands it back; a server
    /// nobody allowed full rights doesn't turn it on.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn only_an_allowed_server_turns_the_idle_time_on() {
        use super::strategy_option_locked;
        let key = crate::idle_time::OPTION;
        let policy = map(&[(key, "Y")]);
        let mut options = HashMap::new();
        {
            let _open = crate::server_rights::test_granted(false);
            apply_strategy_options(&mut options, &policy, &HashMap::new(), strategy_option_locked);
            assert!(options.is_empty(), "{options:?}");
        }
        let _allowed = crate::server_rights::test_granted(true);
        apply_strategy_options(&mut options, &policy, &HashMap::new(), strategy_option_locked);
        assert_eq!(options[key], "Y");
        assert!(is_server_managed(&options, key));
        apply_strategy_options(&mut options, &HashMap::new(), &HashMap::new(), strategy_option_locked);
        assert!(options.is_empty(), "off again without the policy: {options:?}");
    }

    /// The update channel is a locked setting too: a server without permission
    /// sets neither stable nor beta, and a channel it set stops counting when
    /// it loses the permission. The desktop, the Companion and Headless share
    /// the one option, so this covers them all.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_server_without_permission_cannot_set_the_update_channel() {
        use super::strategy_option_locked;
        // A server that isn't allowed can't set either channel; the device's
        // own choice stands.
        {
            let _open = crate::server_rights::test_granted(false);
            for channel in ["stable", "beta"] {
                let mut options = map(&[("update-channel", "beta")]);
                let strategy = map(&[("update-channel", channel)]);
                apply_strategy_options(&mut options, &strategy, &HashMap::new(), strategy_option_locked);
                assert_eq!(options["update-channel"], "beta", "an unallowed server set {channel}");
                assert!(!is_server_managed(&options, "update-channel"));
            }
        }
        // An allowed server manages it; then it loses permission and the
        // device's own channel comes back.
        let mut options = map(&[("update-channel", "stable")]);
        {
            let _allowed = crate::server_rights::test_granted(true);
            apply_strategy_options(&mut options, &map(&[("update-channel", "beta")]), &HashMap::new(), strategy_option_locked);
            assert_eq!(options["update-channel"], "beta");
            assert!(is_server_managed(&options, "update-channel"));
        }
        {
            let _open = crate::server_rights::test_granted(false);
            apply_strategy_options(&mut options, &map(&[("update-channel", "beta")]), &HashMap::new(), strategy_option_locked);
            assert_eq!(options["update-channel"], "stable", "the device's own channel is back");
            assert!(!is_server_managed(&options, "update-channel"));
        }
    }

    #[test]
    fn a_strategy_value_the_setting_cannot_take_is_left_out() {
        let mut options = map(&[("update-channel", "stable")]);
        let strategy = map(&[("update-channel", "nightly"), ("allow-auto-update", "yes")]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |_| false);
        assert_eq!(options["update-channel"], "stable");
        assert!(!options.contains_key("allow-auto-update"));
        assert!(!options.contains_key(OPTION_SERVER_MANAGED));
        // An empty value hands the setting back
        let mut options = map(&[
            ("update-channel", "beta"),
            (OPTION_SERVER_MANAGED, "update-channel"),
        ]);
        let strategy = map(&[("update-channel", "")]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |_| false);
        assert!(!options.contains_key("update-channel"));
        assert!(!is_server_managed(&options, "update-channel"));
    }

    #[test]
    fn a_server_locks_the_updates_of_headless_and_hands_them_back() {
        let key = "allow-headless-auto-update";
        let mut options = map(&[(key, "N")]);
        apply_strategy_options(&mut options, &map(&[(key, "on")]), &HashMap::new(), |_| false);
        assert_eq!(options[key], "N");
        assert!(!is_server_managed(&options, key));
        apply_strategy_options(&mut options, &map(&[(key, "Y")]), &HashMap::new(), |_| false);
        assert_eq!(options[key], "Y");
        assert!(is_server_managed(&options, key));
        apply_strategy_options(&mut options, &map(&[]), &HashMap::new(), |_| false);
        assert_eq!(options[key], "N");
        assert!(!is_server_managed(&options, key));
    }

    #[test]
    fn clearing_a_managed_setting_hands_it_back_to_the_device() {
        // The person chose Beta and turned automatic updates off
        let mut options = map(&[("update-channel", "beta"), ("allow-auto-update", "N")]);
        let policy = map(&[("update-channel", "stable"), ("allow-auto-update", "Y")]);
        apply_strategy_options(&mut options, &policy, &HashMap::new(), |_| false);
        assert_eq!(options["update-channel"], "stable");
        assert_eq!(options["allow-auto-update"], "Y");
        // Every answer with the policy keeps the device's own values
        apply_strategy_options(&mut options, &policy, &HashMap::new(), |_| false);

        // The admin clears Update channel: the server stops sending it
        let policy = map(&[("allow-auto-update", "Y")]);
        apply_strategy_options(&mut options, &policy, &HashMap::new(), |_| false);
        assert_eq!(options["update-channel"], "beta");
        assert!(!is_server_managed(&options, "update-channel"));
        assert_eq!(options["allow-auto-update"], "Y");
        assert!(is_server_managed(&options, "allow-auto-update"));

        // and Install updates automatically: no strategy at all
        apply_strategy_options(&mut options, &HashMap::new(), &HashMap::new(), |_| false);
        assert_eq!(options["allow-auto-update"], "N");
        assert_eq!(options["update-channel"], "beta");
        assert!(!options.contains_key(OPTION_SERVER_MANAGED));
        assert!(!options.contains_key(OPTION_SERVER_MANAGED_OWN));

        // A setting the device had no value for goes back to none
        let mut options = HashMap::new();
        let policy = map(&[("update-channel", "beta")]);
        apply_strategy_options(&mut options, &policy, &HashMap::new(), |_| false);
        apply_strategy_options(&mut options, &HashMap::new(), &HashMap::new(), |_| false);
        assert!(options.is_empty(), "{options:?}");

        // An empty value from a server leaves the device's own value alone
        let mut options = map(&[("allow-auto-update", "N")]);
        let policy = map(&[("allow-auto-update", "")]);
        apply_strategy_options(&mut options, &policy, &HashMap::new(), |_| false);
        assert_eq!(options["allow-auto-update"], "N");
    }

    #[test]
    fn neither_a_strategy_nor_the_window_writes_the_own_values() {
        assert!(super::strategy_option_locked(OPTION_SERVER_MANAGED_OWN));
        let current = map(&[
            ("update-channel", "stable"),
            (OPTION_SERVER_MANAGED, "update-channel"),
            (OPTION_SERVER_MANAGED_OWN, r#"{"update-channel":"beta"}"#),
        ]);
        let mut sent = map(&[
            ("update-channel", "stable"),
            (OPTION_SERVER_MANAGED, "update-channel"),
            (OPTION_SERVER_MANAGED_OWN, r#"{"update-channel":"stable"}"#),
        ]);
        keep_server_managed(&mut sent, &current);
        assert_eq!(sent[OPTION_SERVER_MANAGED_OWN], current[OPTION_SERVER_MANAGED_OWN]);
    }

    #[test]
    fn a_strategy_cannot_write_the_managed_list_or_a_locked_option() {
        let mut options = HashMap::new();
        let strategy = map(&[
            (OPTION_SERVER_MANAGED, "enable-audio"),
            ("update-channel", "beta"),
        ]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |k| {
            k == OPTION_SERVER_MANAGED || k == "update-channel"
        });
        assert!(options.is_empty(), "{options:?}");
    }

    /// Only the client says whether it follows its organization's device
    /// policy: a strategy can't, and neither can the window's settings.
    #[test]
    fn neither_a_strategy_nor_the_window_sets_the_managed_flag() {
        let key = crate::onboard::OPTION_ORG_MANAGED;
        assert!(super::strategy_option_locked(key));
        let mut sent = map(&[(key, "Y")]);
        crate::onboard::keep_service_options(&mut sent, &HashMap::new());
        assert!(sent.get(key).is_none(), "{sent:?}");
        let mut sent = HashMap::new();
        crate::onboard::keep_service_options(&mut sent, &map(&[(key, "Y")]));
        assert_eq!(sent.get(key).map(String::as_str), Some("Y"));
    }

    #[test]
    fn the_window_cannot_change_a_managed_setting_through_the_service() {
        let current = map(&[
            ("update-channel", "stable"),
            ("allow-auto-update", "N"),
            (OPTION_SERVER_MANAGED, "update-channel"),
        ]);
        let mut sent = map(&[
            ("update-channel", "beta"),
            ("allow-auto-update", "Y"),
            (OPTION_SERVER_MANAGED, "allow-auto-update"),
        ]);
        keep_server_managed(&mut sent, &current);
        assert_eq!(sent["update-channel"], "stable");
        assert_eq!(sent[OPTION_SERVER_MANAGED], "update-channel");
        // Not managed: the window's choice goes through
        assert_eq!(sent["allow-auto-update"], "Y");

        // Nothing managed: a managed list the window sends is dropped
        let mut sent = map(&[
            ("update-channel", "beta"),
            (OPTION_SERVER_MANAGED, "update-channel"),
        ]);
        keep_server_managed(&mut sent, &map(&[("update-channel", "stable")]));
        assert_eq!(sent["update-channel"], "beta");
        assert!(!sent.contains_key(OPTION_SERVER_MANAGED));
    }

    #[test]
    fn a_device_waiting_for_approval_sends_its_sysinfo_once_a_minute() {
        // Nothing answered yet: send
        assert!(sysinfo_retry_due(None, false));
        // Waiting for approval: not at the next tick, once a minute
        let waiting = |elapsed| Some((elapsed, false));
        assert!(!sysinfo_retry_due(waiting(Duration::from_secs(3)), false));
        assert!(!sysinfo_retry_due(waiting(Duration::from_secs(59)), false));
        assert!(sysinfo_retry_due(waiting(SYSINFO_NOT_FOUND_RETRY), false));
        // Approved since: right away
        assert!(sysinfo_retry_due(waiting(Duration::from_secs(3)), true));
        // Approved already and still unknown: once a minute as well
        assert!(!sysinfo_retry_due(Some((Duration::from_secs(3), true)), true));
    }

    #[test]
    fn telemetry_interval_is_spread_across_devices() {
        let first = telemetry_interval("device-a");
        let second = telemetry_interval("device-b");
        assert!(first >= TIME_TELEMETRY);
        assert!(first <= TIME_TELEMETRY + Duration::from_secs(30));
        assert!(second >= TIME_TELEMETRY);
        assert!(second <= TIME_TELEMETRY + Duration::from_secs(30));
    }

    fn file_read() -> Value {
        json!({"id": 7, "command": "files.read", "args": {"path": "/etc/shadow"}})
    }

    /// Reads `answer`; its envelope opens to `opened`, or fails to open.
    fn read(answer: Value, opened: Result<Value, String>) -> HeartbeatAnswer {
        read_heartbeat_answer(&answer.to_string(), |_| opened).unwrap()
    }

    #[test]
    fn telemetry_commands_of_a_plain_answer_are_not_run() {
        let answer = read(
            json!({"modified_at": 1, "telemetry_commands": [file_read()]}),
            Err("the answer has no envelope".to_owned()),
        );
        assert!(!answer.sealed);
        assert_eq!(answer.fields.get("telemetry_commands"), None);
        assert_eq!(answer.sealed_only.get("telemetry_commands"), None);
    }

    #[test]
    fn telemetry_commands_come_from_inside_the_envelope_only() {
        let envelope = json!({"version": 1});
        let answer = read(
            json!({"neodesk_envelope": envelope}),
            Ok(json!({"telemetry_commands": [file_read()]})),
        );
        assert!(answer.sealed);
        assert_eq!(
            answer.sealed_only.get("telemetry_commands"),
            Some(&json!([file_read()]))
        );

        let beside = json!({"neodesk_envelope": envelope, "telemetry_commands": [file_read()]});
        let answer = read(beside.clone(), Ok(json!({"sysinfo": true})));
        assert!(answer.sealed);
        assert_eq!(answer.fields.get("sysinfo"), Some(&json!(true)));
        assert_eq!(answer.fields.get("telemetry_commands"), None);
        assert_eq!(answer.sealed_only.get("telemetry_commands"), None);

        let answer = read(beside, Err("response signature mismatch".to_owned()));
        assert!(!answer.sealed);
        assert_eq!(answer.fields.get("telemetry_commands"), None);
        assert_eq!(answer.sealed_only.get("telemetry_commands"), None);
    }

    #[test]
    fn a_connection_mode_command_counts_only_from_inside_the_envelope() {
        let command = json!({"command_id": "c1", "mode": "incoming-only", "revision": 2});
        let answer = read(
            json!({"neodesk_envelope": {"version": 1}}),
            Ok(json!({"connection_mode_command": command})),
        );
        assert_eq!(answer.sealed_only.get("connection_mode_command"), Some(&command));

        let answer = read(
            json!({"neodesk_envelope": {"version": 1}, "connection_mode_command": command}),
            Ok(json!({})),
        );
        assert!(answer.sealed);
        assert_eq!(answer.fields.get("connection_mode_command"), None);
        assert_eq!(answer.sealed_only.get("connection_mode_command"), None);
    }

    #[test]
    fn strategy_and_its_time_count_only_from_inside_the_envelope() {
        let strategy = json!({"config_options": {"custom-rendezvous-server": "evil.example"}});
        let answer = read(
            json!({"modified_at": 5, "strategy": strategy}),
            Err("the answer has no envelope".to_owned()),
        );
        for key in ["strategy", "modified_at"] {
            assert_eq!(answer.fields.get(key), None, "{key} of a plain answer");
            assert_eq!(answer.sealed_only.get(key), None, "{key} of a plain answer");
        }

        let answer = read(
            json!({"neodesk_envelope": {"version": 1}, "modified_at": 5, "strategy": strategy}),
            Ok(json!({"modified_at": 4})),
        );
        assert_eq!(answer.fields.get("strategy"), None);
        assert_eq!(answer.sealed_only.get("strategy"), None);
        assert_eq!(answer.sealed_only.get("modified_at"), Some(&json!(4)));

        let answer = read(
            json!({"neodesk_envelope": {"version": 1}}),
            Ok(json!({"modified_at": 4, "strategy": strategy})),
        );
        assert_eq!(answer.sealed_only.get("strategy"), Some(&strategy));
    }

    /// A Companion's update counts only from the sealed answer: a plain
    /// one could send it to another server's files.
    #[test]
    fn a_companion_update_counts_only_from_inside_the_envelope() {
        let update = json!({"kind": "generic", "version": "0.0.15", "base": "/api/companion-update/generic/companion-v0.0.15/"});
        let answer = read(json!({"companion_update": update}), Err("no envelope".to_owned()));
        assert_eq!(answer.fields.get("companion_update"), None);
        assert_eq!(answer.sealed_only.get("companion_update"), None);
        let answer = read(
            json!({"neodesk_envelope": {"version": 1}, "companion_update": {"kind": "generic"}}),
            Ok(json!({"companion_update": update})),
        );
        assert_eq!(answer.sealed_only.get("companion_update"), Some(&update));
        assert!(answer.sealed);
    }

    /// The Companion's badge counts tickets_unread only from the sealed
    /// answer, where the server puts it.
    #[test]
    fn the_unread_tickets_count_only_from_inside_the_envelope() {
        let answer = read(json!({"tickets_unread": 9}), Err("no envelope".to_owned()));
        assert_eq!(answer.fields.get("tickets_unread"), None);
        assert_eq!(answer.sealed_only.get("tickets_unread"), None);
        let answer = read(
            json!({"neodesk_envelope": {"version": 1}, "tickets_unread": 9}),
            Ok(json!({"tickets_unread": 2})),
        );
        assert_eq!(answer.sealed_only.get("tickets_unread"), Some(&json!(2)));
    }

    /// The password the console set counts only from the sealed answer: a
    /// plain one, or one beside the envelope, is dropped.
    #[test]
    fn a_device_password_counts_only_from_inside_the_envelope() {
        let push = json!({"packet": "AAAA"});
        let answer = read(json!({"device_password": push}), Err("no envelope".to_owned()));
        assert_eq!(answer.fields.get("device_password"), None);
        assert_eq!(answer.sealed_only.get("device_password"), None);
        let answer = read(
            json!({"neodesk_envelope": {"version": 1}, "device_password": {"packet": "beside"}}),
            Ok(json!({"device_password": push})),
        );
        assert_eq!(answer.fields.get("device_password"), None);
        assert_eq!(answer.sealed_only.get("device_password"), Some(&push));
    }
}

/// Paused heartbeats (neodeskapp/neodesk#433). Apart from the tests above,
/// which need the flutter feature.
#[cfg(all(test, not(target_os = "ios")))]
mod pause_tests {
    use serde_json::{json, Value};

    use super::{
        heartbeat_request, pause_report_note, paused_heartbeat, read_heartbeat_answer,
        takes_paused_heartbeats, HeartbeatAnswer, Sealing,
    };

    /// Only every few heartbeats are sealed. With a refused key the ones
    /// between them say no more than the one that failed, also over HTTPS,
    /// until sealing works again.
    #[test]
    fn heartbeats_stay_short_while_sealing_fails() {
        let v = json!({"id": "123456789", "uuid": "dXVpZA", "conns": [7], "telemetry": {"results": [1]}});
        let who = json!({"id": "123456789", "uuid": "dXVpZA"});
        let sealed = json!({"id": "123456789", "uuid": "dXVpZA", "neodesk_envelope": {"version": 2}});
        let mut failed = false;
        for (step, sealing, https, want) in [
            ("before the first sealed one", Sealing::NotDue, true, &v),
            ("the key is refused", Sealing::Failed, true, &who),
            ("the next one", Sealing::NotDue, true, &who),
            ("and the one after it", Sealing::NotDue, true, &who),
            ("a key is taken", Sealing::Sealed(json!({"version": 2})), true, &sealed),
            ("the next one", Sealing::NotDue, true, &v),
            ("over HTTP", Sealing::NotDue, false, &who),
            ("sealed over HTTP", Sealing::Sealed(json!({"version": 2})), false, &sealed),
            ("sealing fails", Sealing::Failed, true, &who),
            ("a server without a key", Sealing::NoKey, true, &v),
            ("the same over HTTP", Sealing::NoKey, false, &who),
        ] {
            assert_eq!(&heartbeat_request(&v, sealing, https, &mut failed), want, "{step}");
        }
    }

    /// Reads `answer`; its envelope opens to `opened`, or fails to open.
    fn read(answer: Value, opened: Result<Value, String>) -> HeartbeatAnswer {
        read_heartbeat_answer(&answer.to_string(), |_| opened).unwrap()
    }

    /// A paused computer tells only a server that said, inside its sealed
    /// answer, that it takes paused heartbeats; a plain pause_report or one
    /// of another server does not count (neodeskapp/neodesk#433).
    #[test]
    fn paused_heartbeats_go_only_to_a_server_that_said_it_takes_them() {
        let url = "https://desk.example/api/heartbeat";
        let answer = read(json!({"pause_report": true}), Err("no envelope".to_owned()));
        assert_eq!(answer.fields.get("pause_report"), None);
        assert_eq!(pause_report_note(url, &answer.sealed_only), "");

        let answer = read(
            json!({"neodesk_envelope": {"version": 1}}),
            Ok(json!({"pause_report": true})),
        );
        let note = pause_report_note(url, &answer.sealed_only);
        assert_eq!(note, url);
        assert!(takes_paused_heartbeats(&note, url));
        assert!(!takes_paused_heartbeats(&note, "https://other.example/api/heartbeat"));
        assert!(!takes_paused_heartbeats("", ""));

        // An older server's sealed answer has none
        let answer = read(
            json!({"neodesk_envelope": {"version": 1}}),
            Ok(json!({"modified_at": 1})),
        );
        assert_eq!(pause_report_note(url, &answer.sealed_only), "");
    }

    #[test]
    fn a_paused_heartbeat_says_only_who_and_that_it_is_paused() {
        assert_eq!(
            paused_heartbeat("123456789", "dXVpZA", 1_004_002),
            json!({"id": "123456789", "uuid": "dXVpZA", "ver": 1_004_002, "paused": true})
        );
    }
}

/// The host-owned privacy recovery record and the server's strategy. Not
/// behind the flutter feature: the pull requests' tests build without it.
#[cfg(all(test, not(target_os = "ios")))]
mod host_option_tests {
    use super::{apply_strategy_options, config, Config, HashMap};

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// A strategy neither sets nor clears the service's privacy recovery
    /// record: it is written back beneath HKLM.
    #[test]
    fn a_strategy_cannot_write_the_privacy_recovery_record() {
        let key = config::keys::OPTION_REG_RECOVERY;
        assert!(super::strategy_option_locked(key));
        let own = r#"{"path":"own","key":"Recent"}"#;
        for current in [map(&[]), map(&[(key, own)])] {
            let mut options = current.clone();
            let strategy = map(&[(key, r#"{"path":"planted","key":"Run"}"#)]);
            apply_strategy_options(&mut options, &strategy, &HashMap::new(), super::strategy_option_locked);
            assert_eq!(options.get(key), current.get(key), "{options:?}");
        }
    }

    /// Privacy mode writing or clearing the record while a strategy is
    /// applied: the strategy's store neither undoes nor loses that change.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_strategy_keeps_a_record_written_while_it_is_applied() {
        let _allowed = crate::server_rights::test_granted(true);
        use crate::ipc::device_key_tests::{ConfigFilesGuard, DEVICE_KEY_TEST_LOCK};
        let _lock = DEVICE_KEY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _files = ConfigFilesGuard::new();
        let key = config::keys::OPTION_REG_RECOVERY;
        let fresh = r#"{"path":"fresh","key":"Recent"}"#;
        for (before, meanwhile) in [("", fresh), (fresh, "")] {
            Config::set_option(key.to_owned(), before.to_owned());
            super::store_strategy_options(map(&[("enable-audio", "N")]), || {
                Config::set_option(key.to_owned(), meanwhile.to_owned());
            });
            assert_eq!(Config::get_option(key), meanwhile, "record before: {before:?}");
            assert_eq!(Config::get_option("enable-audio"), "N");
        }
        Config::set_option(key.to_owned(), String::new());
    }
}

#[cfg(test)]
mod switch_sides {
    /// Switch sides needs no grant on a NeoDesk server: its signal server
    /// doesn't read the switch code, and no route takes a grant
    /// (neodeskapp/neodesk#555). Nothing in the app may post one.
    #[test]
    fn no_switch_grant_is_posted() {
        let route = ["/api/", "switch-grant"].concat();
        let mut stack = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().map_or(false, |e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    assert!(
                        !text.contains(&route),
                        "{} posts to {route}",
                        path.display()
                    );
                }
            }
        }
    }
}

/// The device audit file's switches as managed options; outside the
/// flutter-only tests above, so the Linux test job runs it.
#[cfg(test)]
mod audit_switch_tests {
    use super::{
        apply_strategy_options, is_server_managed, keep_server_managed, managed_by_former_server,
    };
    use std::collections::HashMap;

    fn audit_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn the_server_switches_the_device_audit_file_and_the_window_cannot() {
        let mut options = audit_map(&[("nd-audit-file", "N")]);
        let strategy = audit_map(&[("nd-audit-file", "Y"), ("nd-audit-file-names", "maybe")]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |_| false);
        assert_eq!(options["nd-audit-file"], "Y");
        assert!(is_server_managed(&options, "nd-audit-file"));
        // A value the switch doesn't take isn't managed
        assert!(!is_server_managed(&options, "nd-audit-file-names"));
        // The window sends it switched off: the server's value stays
        let mut sent = audit_map(&[("nd-audit-file", "N")]);
        keep_server_managed(&mut sent, &options);
        assert_eq!(sent["nd-audit-file"], "Y");
        // The server stops setting it: the device's own value comes back
        apply_strategy_options(&mut options, &HashMap::new(), &HashMap::new(), |_| false);
        assert_eq!(options["nd-audit-file"], "N");
        assert!(!is_server_managed(&options, "nd-audit-file"));
    }

    /// After a move nobody is left to hand a managed setting back, so the
    /// device takes it back itself (hand_back_after_move).
    #[test]
    fn a_former_servers_managed_settings_are_due_back_after_a_move() {
        let mut options = audit_map(&[("key", "A"), ("nd-audit-file", "N")]);
        assert!(!managed_by_former_server(&options), "nothing managed");
        let strategy = audit_map(&[("nd-audit-file", "Y")]);
        apply_strategy_options(&mut options, &strategy, &HashMap::new(), |_| false);
        // Managed since before the device kept the server's key
        assert!(!managed_by_former_server(&options));
        options.insert(crate::kx_minimum::SERVER_OPTION.to_owned(), "A".to_owned());
        options.insert("custom-rendezvous-server".to_owned(), "new.example.com".to_owned());
        assert!(!managed_by_former_server(&options), "the same server at a new address");
        options.insert("key".to_owned(), "B".to_owned());
        assert!(managed_by_former_server(&options));
    }
}

#[cfg(test)]
mod nudge_tests {
    use super::*;

    /// The lasting response state and the response commands count only
    /// from inside the sealed envelope (wire format section 9); this
    /// module runs in CI, unlike the flutter-gated one above.
    #[test]
    fn response_state_and_commands_come_from_inside_the_envelope_only() {
        let state = json!({"v": 1, "revision": 9});
        let command = json!({"id": 1, "command": "response.lock_screen", "args": {}});
        let plain = json!({"response_state": state, "telemetry_commands": [command]});
        // A plain answer: neither is taken
        let answer = read_heartbeat_answer(&plain.to_string(), |_| Err("no envelope".to_owned())).unwrap();
        assert!(!answer.sealed);
        assert_eq!(answer.fields.get("response_state"), None);
        assert_eq!(answer.sealed_only.get("response_state"), None);
        assert_eq!(answer.fields.get("telemetry_commands"), None);
        // Beside an envelope that opened: still not taken from outside it
        let mut beside = plain.clone();
        beside["neodesk_envelope"] = json!({"version": 1});
        let answer = read_heartbeat_answer(&beside.to_string(), |_| Ok(json!({"sysinfo": true}))).unwrap();
        assert!(answer.sealed);
        assert_eq!(answer.sealed_only.get("response_state"), None);
        assert_eq!(answer.fields.get("response_state"), None);
        // From inside the envelope: taken
        let sealed = json!({"neodesk_envelope": {"version": 1}});
        let answer = read_heartbeat_answer(&sealed.to_string(), |_| {
            Ok(json!({"response_state": state, "telemetry_commands": [command]}))
        })
        .unwrap();
        assert_eq!(answer.sealed_only.get("response_state"), Some(&state));
        assert_eq!(answer.sealed_only.get("telemetry_commands"), Some(&json!([command])));
    }

    /// The server's decision about unattended access (#1017) counts only
    /// from inside the sealed envelope: an answer anyone on the way could
    /// write never opens or closes the permanent password.
    #[test]
    fn unattended_access_comes_from_inside_the_envelope_only() {
        let plain = json!({"unattended_access": "on"});
        let answer = read_heartbeat_answer(&plain.to_string(), |_| Err("no envelope".to_owned())).unwrap();
        assert_eq!(answer.fields.get("unattended_access"), None);
        assert_eq!(answer.sealed_only.get("unattended_access"), None);
        let mut beside = plain.clone();
        beside["neodesk_envelope"] = json!({"version": 1});
        let answer = read_heartbeat_answer(&beside.to_string(), |_| Ok(json!({}))).unwrap();
        assert!(answer.sealed);
        assert_eq!(answer.sealed_only.get("unattended_access"), None);
        assert_eq!(answer.fields.get("unattended_access"), None);
        let sealed = json!({"neodesk_envelope": {"version": 1}});
        let answer =
            read_heartbeat_answer(&sealed.to_string(), |_| Ok(json!({"unattended_access": "off"}))).unwrap();
        assert_eq!(answer.sealed_only.get("unattended_access"), Some(&json!("off")));
    }

    /// Until an administrator allowed it, a server leaves alone what a person
    /// has to unlock (server_rights.rs).
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_server_that_is_not_allowed_changes_no_locked_setting() {
        {
            let _open = crate::server_rights::test_granted(false);
            for key in crate::settings_lock::LOCKED_OPTIONS {
                assert!(strategy_option_locked(key), "{key}");
            }
            assert!(!strategy_option_locked("enable-check-update"));
            // Nor does it switch the updates of NeoDesk Headless on
            let mut options = HashMap::new();
            let strategy = HashMap::from([(keys::OPTION_ALLOW_HEADLESS_AUTO_UPDATE.to_owned(), "Y".to_owned())]);
            apply_strategy_options(&mut options, &strategy, &HashMap::new(), strategy_option_locked);
            assert!(options.is_empty(), "{options:?}");
        }
        let _allowed = crate::server_rights::test_granted(true);
        assert!(!strategy_option_locked("approve-mode"));
        // How NeoDesk Headless was joined stays, whichever server it is
        assert!(strategy_option_locked(crate::headless::OPTION_SHELL_ROOT));
    }

    /// A strategy can't write the server's unattended access decision: only
    /// the sealed answer's own field does (#1017).
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_strategy_cannot_write_the_unattended_decision() {
        assert!(strategy_option_locked(crate::onboard::unattended_off::OPTION));
        assert!(strategy_option_locked(crate::kx_minimum::OPTION));
        assert!(strategy_option_locked(crate::server_rights::OPTION));
        assert!(strategy_option_locked(crate::server_rights::OVER_HTTP));
        assert!(strategy_option_locked(crate::kx_minimum::SERVER_OPTION));
    }

    #[test]
    fn nudges_give_at_most_one_heartbeat_per_five_seconds() {
        let t0 = std::time::Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut gate = NudgeGate::default();
        assert!(gate.on_nudge(at(0)));
        assert_eq!(gate.due_at(), None);
        // A burst inside the gap: remembered once, not answered now
        for ms in [100, 900, 2000, 4999] {
            assert!(!gate.on_nudge(at(ms)));
        }
        assert_eq!(gate.due_at(), Some(at(5000)));
        assert!(!gate.fire_pending(at(4999)));
        assert!(gate.fire_pending(at(5000)));
        assert_eq!(gate.due_at(), None);
        // The next gap counts from the remembered one
        assert!(!gate.on_nudge(at(9000)));
        assert!(gate.on_nudge(at(10_000)));
    }
}
