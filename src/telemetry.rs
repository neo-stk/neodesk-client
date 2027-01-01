//! NeoDesk device telemetry and heartbeat-delivered command support.
//!
//! Collection is deliberately best-effort: unsupported or restricted host
//! APIs become compact status codes instead of preventing the main heartbeat.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::PathBuf,
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::{self, keys, Config, LocalConfig},
    log,
    sodiumoxide::crypto::{box_, secretbox, sign},
};
use serde_json::{json, Value};

use crate::{
    hbbs_http::neodesk::SealingKey,
    telemetry_hybrid::{self, Call},
};

lazy_static::lazy_static! {
    static ref SEEN_COMMANDS: Mutex<HashSet<(String, i64)>> = Mutex::new(HashSet::new());
    static ref LAST_ACTIVITY_COLLECTION: Mutex<Option<Instant>> = Mutex::new(None);
    static ref LAST_HARDWARE_COLLECTION: Mutex<Option<Instant>> = Mutex::new(None);
    static ref ACTIVITY_WINDOW: Mutex<ActivityWindow> = Mutex::new(ActivityWindow::default());
    static ref REFUSED_CONNECTION_MODE: Mutex<Option<RefusedConnectionMode>> = Mutex::new(None);
}

const MAX_PROCESS_ROWS: usize = 500;
const MAX_DIRECTORY_ROWS: usize = 500;
const MAX_COMMAND_OUTPUT: usize = 16_000;
/// A file read takes at most 1 MB and 64 kB without a length, decimal as
/// the server's limits (1 MB is 1,000,000 bytes).
const MAX_FILE_READ: usize = 1_000_000;
const DEFAULT_FILE_READ: usize = 64_000;
/// How long a restart waits for a service to stop
#[cfg(windows)]
const SERVICE_STOP_WAIT: Duration = Duration::from_secs(30);
const MAX_EVENTS: usize = 100;
const MAX_EVENT_CHARS: usize = 1_000;
const HARDWARE_COLLECTION_INTERVAL: Duration = Duration::from_secs(3600);
const TELEMETRY_SEQUENCE: &str = "neodesk-telemetry-sequence";
const TELEMETRY_RESPONSE_SEQUENCE: &str = "neodesk-telemetry-response-sequence";
const RESPONSE_PUBLIC_KEY: &str = "neodesk-telemetry-response-public-key";
const RESPONSE_SECRET_KEY: &str = "neodesk-telemetry-response-secret-key";
const TELEMETRY_SERVER_KEY_ID: &str = "neodesk-telemetry-server-key-id";
/// The channel of the root service's sealed requests (root_channel.rs)
pub(crate) const ROOT_CHANNEL: &str = "root";
/// The channel of a device service's sealed rule reads and reports (#1297):
/// the Linux and macOS background service seals these with the device's key
/// but a count of its own, so it never shares the heartbeat process's number.
pub(crate) const SERVICE_CHANNEL: &str = "service";
const CONNECTION_MODE_NORMAL: &str = "normal";
const CONNECTION_MODE_INCOMING_ONLY: &str = "incoming-only";
const CONNECTION_MODE_COMMAND_ID_MAX: usize = 128;
const CONNECTION_MODE_CLOCK_SKEW_SECS: i64 = 300;

#[derive(Default)]
struct ActivityWindow {
    last_sample: Option<Instant>,
    last_app: Option<String>,
    seconds: BTreeMap<String, u64>,
}

fn trim_output(value: String) -> String {
    value.chars().take(MAX_COMMAND_OUTPUT).collect()
}

/// Now as RFC 3339 in UTC with milliseconds: "2026-12-02T14:03:05.123Z".
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Bytes per second as whole bits per second.
fn bits_per_second(bytes_per_second: f64) -> u64 {
    (bytes_per_second * 8.0).round().max(0.0) as u64
}

/// An RFC 3339 time of the server as unix seconds.
fn unix_seconds(value: Option<&Value>) -> Option<i64> {
    let text = value?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp())
}

/// The used part of all disks together and of the fullest one, in percent.
fn collect_disk_percent() -> (Option<f64>, Option<f64>) {
    let disks = hbb_common::sysinfo::Disks::new_with_refreshed_list();
    let fullest = fullest_disk_percent(disks.iter().map(|disk| DiskSpace {
        total: disk.total_space(),
        available: disk.available_space(),
        removable: disk.is_removable(),
        file_system: disk.file_system().to_string_lossy().into_owned(),
    }));
    let total = disks.iter().map(|disk| disk.total_space()).sum::<u64>();
    let available = disks.iter().map(|disk| disk.available_space()).sum::<u64>();
    let together = if total == 0 {
        None
    } else {
        Some(total.saturating_sub(available) as f64 / total as f64 * 100.0)
    };
    (together, fullest)
}

/// A disk as the fullest one is picked.
struct DiskSpace {
    total: u64,
    available: u64,
    removable: bool,
    file_system: String,
}

/// Whether a mount says something about a disk of this computer. sysinfo leaves
/// network drives out on Windows and macOS, and NFS and snap packages on Linux,
/// but lists other shares there, and images that are always full: AppImages
/// (FUSE), and the root of an image-based system (erofs, or an overlay without
/// any room).
fn is_own_disk(disk: &DiskSpace) -> bool {
    let name = disk.file_system.to_ascii_lowercase();
    let elsewhere = match name.as_str() {
        "cifs" | "smb" | "smb2" | "smb3" | "smbfs" | "nfs" | "nfs4" | "ncpfs" | "afs" | "9p"
        | "ceph" | "glusterfs" | "davfs" | "erofs" | "udf" => true,
        "overlay" => disk.available == 0,
        // One pool of the computer's own disks; NTFS is "fuseblk"
        "fuse.mergerfs" => false,
        fuse => fuse.starts_with("fuse."),
    };
    disk.total > 0 && !disk.removable && !elsewhere
}

/// The used part of the fullest disk in percent. A USB stick or a share
/// says nothing about the computer's own disks, so only those count
/// ([`is_own_disk`]).
fn fullest_disk_percent(disks: impl IntoIterator<Item = DiskSpace>) -> Option<f64> {
    disks
        .into_iter()
        .filter(is_own_disk)
        .map(|disk| disk.total.saturating_sub(disk.available) as f64 / disk.total as f64 * 100.0)
        .reduce(f64::max)
}

/// One reading of the usage counters. sysinfo measures CPU load between two
/// refreshes of the same System, so `cpu_percent` means something only when
/// an earlier reading of the same sampler came before it.
#[derive(Clone, Debug)]
struct UsageReading {
    at: Instant,
    cpu_percent: Option<f32>,
    /// Bytes received and sent since boot, per interface
    network: BTreeMap<String, (u64, u64)>,
}

/// CPU load and network rates over the time between two readings.
#[derive(Debug, Default, PartialEq)]
struct Usage {
    cpu_percent: Option<f64>,
    window_seconds: Option<f64>,
    received_bytes: Option<u64>,
    transmitted_bytes: Option<u64>,
    received_per_second: Option<f64>,
    transmitted_per_second: Option<f64>,
}

/// What the device did between `previous` and `now`. Without an earlier
/// reading, or with less than `min_gap` between the two, nothing is known:
/// a single refresh reads 100 % CPU on Windows and 0 % on Linux. Network
/// rates count only interfaces seen both times whose counters went up.
fn usage_between(previous: Option<&UsageReading>, now: &UsageReading, min_gap: Duration) -> Usage {
    let Some(previous) = previous else {
        return Usage::default();
    };
    let window = now.at.saturating_duration_since(previous.at);
    if window < min_gap || window.is_zero() {
        return Usage::default();
    }
    let seconds = window.as_secs_f64();
    let cpu_percent = now
        .cpu_percent
        .filter(|value| value.is_finite())
        .map(|value| (value as f64).clamp(0.0, 100.0));
    let mut received = 0_u64;
    let mut transmitted = 0_u64;
    let mut counted = false;
    for (name, (rx, tx)) in &now.network {
        if let Some((old_rx, old_tx)) = previous.network.get(name) {
            if rx >= old_rx && tx >= old_tx {
                received += rx - old_rx;
                transmitted += tx - old_tx;
                counted = true;
            }
        }
    }
    Usage {
        cpu_percent,
        window_seconds: Some(seconds),
        received_bytes: counted.then_some(received),
        transmitted_bytes: counted.then_some(transmitted),
        received_per_second: counted.then(|| received as f64 / seconds),
        transmitted_per_second: counted.then(|| transmitted as f64 / seconds),
    }
}

/// Loopback traffic is the computer talking to itself.
fn is_loopback(name: &str) -> bool {
    name == "lo" || name.starts_with("lo0") || name.to_ascii_lowercase().starts_with("loopback")
}

/// Keeps one System and one network list across heartbeats, so each
/// heartbeat reports the load since the one before.
struct UsageSampler {
    system: hbb_common::sysinfo::System,
    networks: hbb_common::sysinfo::Networks,
    last: Option<UsageReading>,
}

impl UsageSampler {
    fn new() -> Self {
        Self {
            system: hbb_common::sysinfo::System::new(),
            networks: hbb_common::sysinfo::Networks::new(),
            last: None,
        }
    }

    fn read(&mut self) -> UsageReading {
        self.system.refresh_cpu_usage();
        self.networks.refresh_list();
        let cpu_percent = if self.system.cpus().is_empty() {
            None
        } else {
            Some(self.system.global_cpu_info().cpu_usage())
        };
        let network = self
            .networks
            .iter()
            .filter(|(name, _)| !is_loopback(name))
            .map(|(name, data)| {
                (
                    name.clone(),
                    (data.total_received(), data.total_transmitted()),
                )
            })
            .collect();
        UsageReading {
            at: Instant::now(),
            cpu_percent,
            network,
        }
    }

    /// The usage since the previous call. The first call reads twice, the
    /// shortest gap sysinfo allows apart, so it has a value too.
    fn sample(&mut self) -> Usage {
        let min_gap = hbb_common::sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;
        if self.last.is_none() {
            self.last = Some(self.read());
            std::thread::sleep(min_gap);
        }
        let now = self.read();
        let usage = usage_between(self.last.as_ref(), &now, min_gap);
        self.last = Some(now);
        usage
    }
}

lazy_static::lazy_static! {
    static ref USAGE_SAMPLER: Mutex<UsageSampler> = Mutex::new(UsageSampler::new());
}

fn sample_usage() -> Usage {
    match USAGE_SAMPLER.lock() {
        Ok(mut sampler) => sampler.sample(),
        Err(_) => Usage::default(),
    }
}

/// The hourly hardware report did not arrive: the next heartbeat with
/// telemetry has it again.
pub fn report_hardware_again() {
    if let Ok(mut last) = LAST_HARDWARE_COLLECTION.lock() {
        *last = None;
    }
}

pub fn heartbeat() -> Value {
    let mut system = hbb_common::sysinfo::System::new();
    system.refresh_memory();
    let usage = sample_usage();
    let cpu_percent = usage.cpu_percent;
    let memory_percent = if system.total_memory() == 0 {
        None
    } else {
        Some(system.used_memory() as f64 / system.total_memory() as f64 * 100.0)
    };

    let mut status = serde_json::Map::new();
    status.insert("metrics".to_owned(), json!("ok"));
    status.insert("hardware".to_owned(), json!("ok"));
    status.insert("services".to_owned(), json!("on_demand"));
    status.insert("processes".to_owned(), json!("on_demand"));
    status.insert("events".to_owned(), json!("on_demand"));
    status.insert(
        "activity".to_owned(),
        json!(if Config::get_option("telemetry-activity-enabled") == "Y" {
            "on_demand"
        } else {
            "permission_denied"
        }),
    );
    let (disk_percent, fullest_disk) = collect_disk_percent();
    let network = usage.received_per_second.map(|_| {
        json!({
            "received_bytes": usage.received_bytes,
            "transmitted_bytes": usage.transmitted_bytes,
            "received_bps": usage.received_per_second.map(bits_per_second),
            "transmitted_bps": usage.transmitted_per_second.map(bits_per_second),
            "window_seconds": usage.window_seconds,
        })
    });
    status.insert(
        "disk".to_owned(),
        json!(if disk_percent.is_some() {
            "ok"
        } else {
            "unavailable"
        }),
    );
    status.insert(
        "network".to_owned(),
        json!(if network.is_some() {
            "ok"
        } else {
            "unavailable"
        }),
    );
    status.insert("gpu".to_owned(), json!("unavailable"));

    let metrics = json!({
        "cpu_percent": cpu_percent,
        // The time the CPU load and the network rates cover. Clients
        // before it sent the CPU value of a single refresh, which means
        // nothing, and no rates
        "cpu_window_seconds": cpu_percent.and(usage.window_seconds),
        "memory_percent": memory_percent,
        // All disks together, for the charts
        "disk_percent": disk_percent,
        // The one the server's alert rules on disk use watch. Always sent,
        // null when unknown: a server that finds the key doesn't fall back
        // to disk_percent
        "fullest_disk_percent": fullest_disk,
        "gpu_percent": Value::Null,
        "network": network,
    });

    let mut payload = json!({
        "telemetry_schema": 1,
        "sample_id": uuid::Uuid::new_v4().to_string(),
        "collected_at": now_rfc3339(),
        "metrics": metrics,
        "status": status,
    });

    let mut snapshots = Vec::new();
    let should_collect_hardware = match LAST_HARDWARE_COLLECTION.lock() {
        Ok(mut last) => {
            if last
                .map(|value| value.elapsed() >= HARDWARE_COLLECTION_INTERVAL)
                .unwrap_or(true)
            {
                *last = Some(Instant::now());
                true
            } else {
                false
            }
        }
        Err(_) => false,
    };
    if should_collect_hardware {
        snapshots.push(json!({
            "kind": "hardware",
            "sample_id": uuid::Uuid::new_v4().to_string(),
            "status": "ok",
            "collected_at": now_rfc3339(),
            "data": crate::common::get_sysinfo(),
        }));
        // The Wazuh agent's report goes with the hourly inventory
        // (docs/wazuh-agent-job.md)
        // The background service of a Mac, which can read it, sends it
        // itself (root_channel.rs)
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let sent_by_root = crate::root_channel::listed().ready;
        #[cfg(windows)]
        let sent_by_root = false;
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if !sent_by_root {
            snapshots.push(crate::fleet::wazuh::snapshot());
        }
    }

    if Config::get_option("telemetry-activity-enabled") == "Y" {
        let should_collect = match LAST_ACTIVITY_COLLECTION.lock() {
            Ok(mut last) => {
                if last
                    .map(|value| value.elapsed() >= Duration::from_secs(300))
                    .unwrap_or(true)
                {
                    *last = Some(Instant::now());
                    true
                } else {
                    false
                }
            }
            Err(_) => false,
        };
        if should_collect {
            snapshots.push(collect_activity());
        }
    }
    if !snapshots.is_empty() {
        payload["snapshots"] = Value::Array(snapshots);
    }
    payload
}

/// A sealed request and what opens its answer.
pub struct Sealed {
    pub envelope: Value,
    pub reply: ReplyKey,
}

/// What opens the answer to a sealed request. It goes with the request, so an
/// answer in the older format can't take the place of one in the newer.
pub enum ReplyKey {
    /// Format 1: the key in the local config, the same for every answer
    Lasting,
    /// Format 2: a key made for this request
    OneTime(telemetry_hybrid::Reply),
}

/// Seals a request to the server's key, in format 2 (telemetry_hybrid.rs)
/// when the server has a key for it. `call` is what the request is sent as;
/// format 2 opens only as that.
pub fn seal_payload(
    payload: &Value,
    key: &SealingKey,
    device_id: &str,
    call: &Call,
) -> Result<Sealed, String> {
    let Some(server_key) = &key.hybrid else {
        return Ok(Sealed {
            envelope: seal_payload_with_response_key(payload, &key.id, &key.public_key, device_id, None)?,
            reply: ReplyKey::Lasting,
        });
    };
    // Only the server process counts (hbbs_http/sealed_calls.rs, L500)
    if !crate::common::seals_neodesk_requests() {
        return Err("only the device's server process seals requests".to_owned());
    }
    let payload = serde_json::to_vec(payload).map_err(|err| err.to_string())?;
    let device_key = sign::SecretKey::from_slice(&Config::get_key_pair().0)
        .ok_or_else(|| "device signing key unavailable".to_owned())?;
    let (envelope, reply) = telemetry_hybrid::seal(
        &payload,
        device_id,
        &device_key,
        next_sequence()?,
        server_key,
        call,
    )?;
    Ok(Sealed {
        envelope,
        reply: ReplyKey::OneTime(reply),
    })
}

/// Seals a rule read or report (#1297) on the channel `call` names. On the
/// device channel (`Channel::App`) this is the usual [`seal_payload`], which
/// the heartbeat-sealing process runs with the device's sequence. On the
/// service channel (`Channel::Service`) the Linux or macOS background service
/// seals with the device's key but a count of its own, so it never shares the
/// heartbeat process's number; it needs no [`crate::common::seals_neodesk_requests`],
/// only the device's key. A rule read is sealed only when the server has a
/// hybrid key, so there is no format-1 branch here.
pub(crate) fn seal_rule_read(
    payload: &Value,
    key: &SealingKey,
    device_id: &str,
    call: &Call,
) -> Result<Sealed, String> {
    if call.channel != crate::telemetry_hybrid::Channel::Service {
        return seal_payload(payload, key, device_id, call);
    }
    let Some(server_key) = &key.hybrid else {
        return Err("the server has no hybrid key to seal the rule read with".to_owned());
    };
    let payload = serde_json::to_vec(payload).map_err(|err| err.to_string())?;
    let (envelope, reply) = telemetry_hybrid::seal(
        &payload,
        device_id,
        &device_signing_key()?,
        service_sequence()?,
        server_key,
        call,
    )?;
    Ok(Sealed {
        envelope,
        reply: ReplyKey::OneTime(reply),
    })
}

/// Seals a request in format 1. `response_key` is a key of the caller for
/// the answer; without one it goes to the key in the local config.
pub(crate) fn seal_payload_with_response_key(
    payload: &Value,
    server_key_id: &str,
    server_public_key: &str,
    device_id: &str,
    response_key: Option<&box_::PublicKey>,
) -> Result<Value, String> {
    // Only the server process counts (hbbs_http/sealed_calls.rs, L500)
    if !crate::common::seals_neodesk_requests() {
        return Err("only the device's server process seals requests".to_owned());
    }
    let response_public_key = match response_key {
        Some(key) => *key,
        None => response_keypair()?.0,
    };
    seal_envelope(
        payload,
        server_key_id,
        server_public_key,
        device_id,
        &response_public_key,
        next_sequence()?,
        "",
        &device_signing_key()?,
    )
}

fn device_signing_key() -> Result<sign::SecretKey, String> {
    sign::SecretKey::from_slice(&Config::get_key_pair().0)
        .ok_or_else(|| "device signing key unavailable".to_owned())
}

/// Seals `payload` to the server's key and signs it with `signer`. The
/// server answers to `response_public_key`. `channel` is empty for the app,
/// which signs with the device's key, and [`ROOT_CHANNEL`] for the root
/// service with a key of its own (root_channel.rs); each channel has a
/// counter of its own, which `sequence` comes from.
pub(crate) fn seal_envelope(
    payload: &Value,
    server_key_id: &str,
    server_public_key: &str,
    device_id: &str,
    response_public_key: &box_::PublicKey,
    sequence: u64,
    channel: &str,
    signer: &sign::SecretKey,
) -> Result<Value, String> {
    let server_public_bytes = STANDARD
        .decode(server_public_key)
        .map_err(|_| "invalid server telemetry key".to_owned())?;
    let server_public_key = box_::PublicKey::from_slice(&server_public_bytes)
        .ok_or_else(|| "invalid server telemetry key size".to_owned())?;
    let (ephemeral_public, ephemeral_secret) = box_::gen_keypair();
    let shared = box_::precompute(&server_public_key, &ephemeral_secret);
    let shared_key = secretbox::Key(shared.0);
    let nonce = secretbox::gen_nonce();
    let plaintext = serde_json::to_vec(payload).map_err(|err| err.to_string())?;
    let ciphertext = secretbox::seal(&plaintext, &nonce, &shared_key);

    let ephemeral_public = STANDARD.encode(ephemeral_public.0);
    let nonce_value = STANDARD.encode(nonce.0);
    let ciphertext_value = STANDARD.encode(ciphertext);
    let response_public_key_value = STANDARD.encode(response_public_key.0);
    let signing_message = format!(
        "1|{}|{}|{}|{}|{}|{}|{}",
        device_id,
        sequence,
        server_key_id,
        ephemeral_public,
        nonce_value,
        ciphertext_value,
        response_public_key_value
    );
    // In front, where the text of the app has its version: no other field can
    // take the channel's place, and a server from before the channel refuses it
    let signing_message = if channel.is_empty() {
        signing_message
    } else {
        format!("{channel}|{signing_message}")
    };
    let signature = sign::sign_detached(signing_message.as_bytes(), signer);

    let mut envelope = json!({
        "version": 1,
        "device_id": device_id,
        "sequence": sequence,
        "server_key_id": server_key_id,
        "ephemeral_public_key": ephemeral_public,
        "response_public_key": response_public_key_value,
        "nonce": nonce_value,
        "ciphertext": ciphertext_value,
        "signature": STANDARD.encode(signature.as_ref()),
    });
    if !channel.is_empty() {
        envelope["channel"] = json!(channel);
    }
    Ok(envelope)
}

/// The sequence number of the next sealed envelope, from the counter file
/// next to the config (hbbs_http/seal_sequence.rs). The local config's copy
/// is a floor, since older versions counted there, and is kept up to date
/// for them.
fn next_sequence() -> Result<u64, String> {
    let floor = [
        LocalConfig::get_option(TELEMETRY_SEQUENCE),
        LocalConfig::get_option_from_file(TELEMETRY_SEQUENCE),
    ]
    .iter()
    .filter_map(|value| value.parse::<u64>().ok())
    .max()
    .unwrap_or(0);
    let file = sequence_file();
    let sequence = crate::hbbs_http::seal_sequence::next(&file, floor)
        .map_err(|err| format!("sequence counter unavailable: {err} ({})", file.display()))?;
    LocalConfig::set_option(TELEMETRY_SEQUENCE.to_owned(), sequence.to_string());
    Ok(sequence)
}

/// `--import-config`: the service's counter goes up to the last number of
/// the profile whose config is `profile_config`, whose key pair the service
/// takes (hbbs_http/seal_sequence.rs `carry`).
pub fn carry_sequence_from_profile(profile_config: &std::path::Path) {
    let app = config::APP_NAME.read().unwrap().clone();
    match crate::hbbs_http::seal_sequence::carry(
        profile_config,
        &sequence_file(),
        &app,
        TELEMETRY_SEQUENCE,
    ) {
        Ok(sequence) => log::info!("import config: sealed requests continue above {sequence}"),
        Err(err) => log::error!("import config: sequence counter unavailable: {err}"),
    }
}

fn sequence_file() -> PathBuf {
    Config::path(format!("{}_sequence", *config::APP_NAME.read().unwrap()))
}

/// How far ahead of its own clock the server takes a service number, as the
/// root channel does (root_channel.rs).
const SERVICE_SEQUENCE_AHEAD: u64 = 24 * 3600 * 1000;

/// The next number of the service channel's sealed rule reads (#1297), from a
/// counter file of its own next to the config. It follows the clock, like the
/// root channel: a number the clock can't have reached is forgotten, so the
/// count stays in order over a restart and a clock that went backward, and a
/// lost counter starts above what the server has seen. The channel is new, so
/// there is no older-version floor to carry.
fn service_sequence() -> Result<u64, String> {
    let app = config::APP_NAME.read().unwrap().clone();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    crate::hbbs_http::seal_sequence::next_by_clock(
        &Config::path(format!("{app}_service_sequence")),
        now,
        SERVICE_SEQUENCE_AHEAD,
    )
    .map_err(|err| format!("service sequence counter unavailable: {err}"))
}

fn response_keypair() -> Result<(box_::PublicKey, box_::SecretKey), String> {
    let public = STANDARD
        .decode(LocalConfig::get_option(RESPONSE_PUBLIC_KEY))
        .ok()
        .and_then(|bytes| box_::PublicKey::from_slice(&bytes));
    let secret = STANDARD
        .decode(LocalConfig::get_option(RESPONSE_SECRET_KEY))
        .ok()
        .and_then(|bytes| box_::SecretKey::from_slice(&bytes));
    if let (Some(public), Some(secret)) = (public, secret) {
        return Ok((public, secret));
    }
    let (public, secret) = box_::gen_keypair();
    LocalConfig::set_option(RESPONSE_PUBLIC_KEY.to_owned(), STANDARD.encode(public.0));
    LocalConfig::set_option(RESPONSE_SECRET_KEY.to_owned(), STANDARD.encode(secret.0));
    Ok((public, secret))
}

/// Opens the answer to the request `reply` belongs to.
pub fn open_response(envelope: &Value, reply: &ReplyKey) -> Result<Value, String> {
    let ReplyKey::OneTime(reply) = reply else {
        return open_response_with_key(envelope, None);
    };
    let server_key = STANDARD
        .decode(Config::get_option(keys::OPTION_KEY))
        .ok()
        .and_then(|bytes| sign::PublicKey::from_slice(&bytes))
        .ok_or_else(|| "invalid NeoDesk server key".to_owned())?;
    let plaintext = telemetry_hybrid::open(envelope, &Config::get_id(), &server_key, reply)?;
    serde_json::from_slice(&plaintext).map_err(|_| "response JSON invalid".to_owned())
}

// A caller holding a one-time response key verifies the server signature
// and decrypts the answer without touching the device process's counter.
pub(crate) fn open_response_with_key(
    envelope: &Value,
    one_time_key: Option<&box_::SecretKey>,
) -> Result<Value, String> {
    let answer = SealedAnswer::read(envelope)?;
    if one_time_key.is_none() && answer.device_id != Config::get_id() {
        return Err("response envelope device mismatch".to_owned());
    }
    let expected_server_key_id = LocalConfig::get_option(TELEMETRY_SERVER_KEY_ID);
    if one_time_key.is_none()
        && !expected_server_key_id.is_empty()
        && answer.server_key_id != expected_server_key_id
    {
        return Err("response envelope server key mismatch".to_owned());
    }
    let server_key = STANDARD
        .decode(Config::get_option(keys::OPTION_KEY))
        .map_err(|_| "invalid NeoDesk server key".to_owned())?;
    let server_key = sign::PublicKey::from_slice(&server_key)
        .ok_or_else(|| "invalid NeoDesk server key size".to_owned())?;
    answer.verify(&server_key)?;
    if one_time_key.is_none() {
        let last_sequence = LocalConfig::get_option(TELEMETRY_RESPONSE_SEQUENCE)
            .parse::<u64>()
            .unwrap_or(0);
        if answer.sequence <= last_sequence {
            return Err("response envelope replay detected".to_owned());
        }
    }
    let response = match one_time_key {
        Some(key) => answer.open(key),
        None => answer.open(&response_keypair()?.1),
    }?;
    if one_time_key.is_none() {
        LocalConfig::set_option(
            TELEMETRY_RESPONSE_SEQUENCE.to_owned(),
            answer.sequence.to_string(),
        );
    }
    Ok(response)
}

/// The members of a sealed answer. Nothing in it counts before
/// [`SealedAnswer::verify`] checked the server's signature over all of them.
pub(crate) struct SealedAnswer<'a> {
    pub device_id: &'a str,
    pub sequence: u64,
    pub server_key_id: &'a str,
    ephemeral: &'a str,
    nonce: &'a str,
    ciphertext: &'a str,
    signature: &'a str,
}

impl<'a> SealedAnswer<'a> {
    pub fn read(envelope: &'a Value) -> Result<Self, String> {
        let text = |member: &str, name: &str| {
            envelope
                .get(member)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("response envelope {name} missing"))
        };
        if envelope.get("version").and_then(Value::as_u64) != Some(1) {
            return Err("response envelope version unknown".to_owned());
        }
        Ok(Self {
            device_id: text("device_id", "device")?,
            sequence: envelope
                .get("sequence")
                .and_then(Value::as_u64)
                .ok_or_else(|| "response envelope sequence missing".to_owned())?,
            server_key_id: text("server_key_id", "key id")?,
            ephemeral: text("ephemeral_public_key", "key")?,
            nonce: text("nonce", "nonce")?,
            ciphertext: text("ciphertext", "ciphertext")?,
            signature: text("signature", "signature")?,
        })
    }

    /// Whether the server with the signing key `server_key` made this
    /// answer as it is.
    pub fn verify(&self, server_key: &sign::PublicKey) -> Result<(), String> {
        let signing_message = format!(
            "1|{}|{}|{}|{}|{}|{}",
            self.device_id,
            self.sequence,
            self.server_key_id,
            self.ephemeral,
            self.nonce,
            self.ciphertext
        );
        let signed = STANDARD
            .decode(self.signature)
            .map_err(|_| "invalid response signature".to_owned())?;
        let verified = sign::verify(&signed, server_key)
            .map_err(|_| "response signature mismatch".to_owned())?;
        if verified != signing_message.as_bytes() {
            return Err("response envelope identity mismatch".to_owned());
        }
        Ok(())
    }

    /// The answer's content, for the holder of the response key.
    pub fn open(&self, key: &box_::SecretKey) -> Result<Value, String> {
        let ephemeral = STANDARD
            .decode(self.ephemeral)
            .map_err(|_| "invalid response ephemeral key".to_owned())?;
        let nonce = STANDARD
            .decode(self.nonce)
            .map_err(|_| "invalid response nonce".to_owned())?;
        let ciphertext = STANDARD
            .decode(self.ciphertext)
            .map_err(|_| "invalid response ciphertext".to_owned())?;
        let ephemeral = box_::PublicKey::from_slice(&ephemeral)
            .ok_or_else(|| "invalid response ephemeral key size".to_owned())?;
        let nonce = secretbox::Nonce::from_slice(&nonce)
            .ok_or_else(|| "invalid response nonce size".to_owned())?;
        let shared_key = secretbox::Key(box_::precompute(&ephemeral, key).0);
        let plaintext = secretbox::open(&ciphertext, &nonce, &shared_key)
            .map_err(|_| "response decryption failed".to_owned())?;
        serde_json::from_slice(&plaintext).map_err(|_| "response JSON invalid".to_owned())
    }
}

fn connection_mode_command_result(
    command_id: &str,
    status: &str,
    code: &str,
    revision: u64,
) -> Value {
    json!({
        "command_id": command_id,
        "status": status,
        "code": code,
        "revision": revision,
        "effective_conn_mode": config::connection_mode(),
    })
}

/// The last change of the connection mode this process refused, until it
/// takes another one. The server settles a change by its own ID and revision,
/// so the heartbeat names those (hbbs_http/neodesk.rs
/// `connection_policy_fields`), not the change taken before it. Only in
/// memory: after a restart the server sends an unsettled change again.
#[derive(Clone)]
pub struct RefusedConnectionMode {
    /// The key of the server that asked for it: no other one hears of it.
    server_key: String,
    pub command_id: String,
    pub revision: u64,
    pub code: String,
}

/// What the configured server has to hear about a change that was refused.
pub fn refused_connection_mode() -> Option<RefusedConnectionMode> {
    let refused = REFUSED_CONNECTION_MODE.lock().unwrap().clone();
    refused.filter(|refused| refused.server_key == Config::get_option(keys::OPTION_KEY))
}

/// Refuses `command`; the mode the device has stays as it is.
fn reject_connection_mode_command(command: &Value, code: &str) -> Value {
    let command_id = connection_mode_command_id(command).unwrap_or_default();
    log::warn!("Refused the server's change of the connection mode {command_id}: {code}");
    if !command_id.is_empty() {
        *REFUSED_CONNECTION_MODE.lock().unwrap() = Some(RefusedConnectionMode {
            server_key: Config::get_option(keys::OPTION_KEY),
            command_id: command_id.to_owned(),
            revision: command.get("revision").and_then(Value::as_u64).unwrap_or(0),
            code: code.to_owned(),
        });
    }
    let revision = config::LocalConfig::get_connection_mode_revision();
    connection_mode_command_result(command_id, "rejected", code, revision)
}

/// The ID of a change, None when it has none or one too long to be one.
fn connection_mode_command_id(command: &Value) -> Option<&str> {
    command
        .get("command_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= CONNECTION_MODE_COMMAND_ID_MAX)
}

pub fn process_connection_mode_command(command: &Value) -> Value {
    let Some(command_id) = connection_mode_command_id(command) else {
        return reject_connection_mode_command(command, "invalid_command_id");
    };
    if !config::is_remote_connection_mode_controlled() {
        return reject_connection_mode_command(command, "remote_control_not_enabled");
    }
    let target_id = command
        .get("target_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let target_uuid = command
        .get("target_uuid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if target_id != Config::get_id()
        || target_uuid != crate::encode64(hbb_common::get_uuid())
    {
        return reject_connection_mode_command(command, "target_mismatch");
    }
    let mode = command
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(mode, CONNECTION_MODE_NORMAL | CONNECTION_MODE_INCOMING_ONLY) {
        return reject_connection_mode_command(command, "unsupported_mode");
    }
    let revision = match command.get("revision").and_then(Value::as_u64) {
        Some(value) if value > 0 => value,
        _ => return reject_connection_mode_command(command, "invalid_revision"),
    };
    let issued_at = match unix_seconds(command.get("issued_at")) {
        Some(value) => value,
        None => return reject_connection_mode_command(command, "invalid_issued_at"),
    };
    let expires_at = match unix_seconds(command.get("expires_at")) {
        Some(value) => value,
        None => return reject_connection_mode_command(command, "invalid_expires_at"),
    };
    let now = hbb_common::get_time() / 1000;
    if issued_at > now.saturating_add(CONNECTION_MODE_CLOCK_SKEW_SECS)
        || expires_at <= now
        || expires_at <= issued_at
    {
        return reject_connection_mode_command(command, "command_expired_or_not_yet_valid");
    }

    let current_revision = config::LocalConfig::get_connection_mode_revision();
    let current_command_id = config::LocalConfig::get_connection_mode_command_id();
    if current_command_id == command_id && revision != current_revision {
        return reject_connection_mode_command(command, "duplicate_command_id");
    }
    if revision < current_revision {
        return reject_connection_mode_command(command, "stale_revision");
    }
    if revision == current_revision {
        if current_command_id == command_id {
            *REFUSED_CONNECTION_MODE.lock().unwrap() = None;
            return connection_mode_command_result(
                command_id,
                "already_applied",
                "duplicate",
                current_revision,
            );
        }
        return reject_connection_mode_command(command, "revision_conflict");
    }

    let previous_mode = config::connection_mode();
    config::LocalConfig::set_connection_mode_policy(
        mode,
        revision,
        command_id,
        "applied",
        "",
    );
    *REFUSED_CONNECTION_MODE.lock().unwrap() = None;
    let status = if previous_mode == mode {
        "already_applied"
    } else {
        "applied"
    };
    connection_mode_command_result(command_id, status, "ok", revision)
}

fn home_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(path) = std::env::var("USERPROFILE") {
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    std::env::var_os("HOME").map(PathBuf::from)
}

fn safe_file_path(raw: Option<&str>) -> Result<PathBuf, &'static str> {
    let root = home_directory()
        .ok_or("unavailable")?
        .canonicalize()
        .map_err(|_| "unavailable")?;
    let requested = raw
        .filter(|value| !value.trim().is_empty() && *value != "/" && *value != "\\")
        .unwrap_or(".");
    let path = PathBuf::from(requested);
    let candidate = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    let canonical = candidate.canonicalize().map_err(|_| "unavailable")?;
    if canonical == root || canonical.starts_with(&root) {
        Ok(canonical)
    } else {
        Err("permission_denied")
    }
}

fn collect_processes() -> Value {
    // A process's CPU use is measured between two refreshes too
    let mut system = hbb_common::sysinfo::System::new();
    system.refresh_processes();
    std::thread::sleep(hbb_common::sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    system.refresh_processes();
    let processes = system
        .processes()
        .iter()
        .take(MAX_PROCESS_ROWS)
        .map(|(pid, process)| {
            json!({
                "pid": pid.to_string(),
                "name": process.name(),
                "cpu_percent": process.cpu_usage(),
                "memory_bytes": process.memory(),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "kind": "processes",
        "sample_id": uuid::Uuid::new_v4().to_string(),
        "status": "ok",
        "collected_at": now_rfc3339(),
        "data": {"processes": processes},
    })
}

fn command_output(program: &str, args: &[&str]) -> Result<String, &'static str> {
    full_output(program, args).map(trim_output)
}

/// All a program printed, for a list that is read from it: a cut text
/// would miss its end.
fn full_output(program: &str, args: &[&str]) -> Result<String, &'static str> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|_| "unsupported")?;
    if !output.status.success() {
        return Err("permission_denied");
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn collect_services() -> Value {
    #[cfg(windows)]
    let result =
        full_output("sc.exe", &["query", "state=", "all"]).map(|raw| windows_services(&raw));
    #[cfg(target_os = "linux")]
    let result = full_output(
        "systemctl",
        &[
            "list-units",
            "--type=service",
            "--all",
            "--no-legend",
            "--no-pager",
            // Else a sign stands before the name of a failed unit
            "--plain",
        ],
    )
    .map(|raw| parse_service_rows(&raw));
    #[cfg(target_os = "macos")]
    let result = full_output("launchctl", &["list"]).map(|raw| parse_service_rows(&raw));
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let result: Result<Vec<Value>, &'static str> = Err("unsupported");

    match result {
        Ok(services) => json!({
            "kind": "services",
            "sample_id": uuid::Uuid::new_v4().to_string(),
            "status": "ok",
            "collected_at": now_rfc3339(),
            "data": {"services": services},
        }),
        Err(status) => json!({
            "kind": "services",
            "sample_id": uuid::Uuid::new_v4().to_string(),
            "status": status,
            "collected_at": now_rfc3339(),
            "data": {},
        }),
    }
}

/// The services `sc query` printed. Windows translates the labels, so only the
/// layout counts: a service starts with a line that isn't indented, its name,
/// and its state is the first indented value from 1 to 7 (the type before it
/// is 10 or more).
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_services(raw: &str) -> Vec<Value> {
    let mut services = Vec::new();
    let mut name = "";
    for line in raw.lines() {
        let Some((_, value)) = line.split_once(':') else {
            continue;
        };
        if name.is_empty() {
            if !line.starts_with(char::is_whitespace) {
                name = value.trim();
            }
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            continue;
        }
        let state = match value.split_whitespace().next() {
            Some("1") => "STOPPED",
            Some("2") => "START_PENDING",
            Some("3") => "STOP_PENDING",
            Some("4") => "RUNNING",
            Some("5") => "CONTINUE_PENDING",
            Some("6") => "PAUSE_PENDING",
            Some("7") => "PAUSED",
            _ => continue,
        };
        services.push(json!({
            "name": name,
            "display_name": name,
            "status": state,
            "start_type": "unknown",
        }));
        if services.len() >= MAX_PROCESS_ROWS {
            break;
        }
        name = "";
    }
    services
}

#[cfg(not(windows))]
fn parse_service_rows(raw: &str) -> Vec<Value> {
    let mut services = Vec::new();
    for line in raw.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        // One that another unit names and that isn't installed
        if fields.get(1) == Some(&"not-found") {
            continue;
        }
        if fields.len() >= 3 && fields[0].ends_with(".service") {
            services.push(json!({
                "name": fields[0],
                "display_name": fields[0],
                "status": fields[2],
                "start_type": "unknown",
            }));
        } else if fields.len() >= 3 && fields[2].contains('.') {
            services.push(json!({
                "name": fields[2],
                "display_name": fields[2],
                "status": fields[1],
                "start_type": "unknown",
            }));
        }
        if services.len() >= MAX_PROCESS_ROWS {
            break;
        }
    }
    services
}

/// The newest events of a log that ends with them, a line each
#[cfg_attr(windows, allow(dead_code))]
fn last_lines(raw: &str) -> Vec<String> {
    let lines: Vec<&str> = raw.lines().collect();
    lines[lines.len().saturating_sub(MAX_EVENTS)..]
        .iter()
        .map(|line| line.to_string())
        .collect()
}

/// The events `wevtutil /rd:true /f:text` printed, each in one line and the
/// newest last, as the other systems list them. An event has several lines
/// there, after one that numbers it ("Event[0]").
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_events(raw: &str) -> Vec<String> {
    let mut events: Vec<String> = Vec::new();
    for line in raw.lines() {
        let text = line.trim();
        if line.starts_with("Event[") {
            events.push(String::new());
        } else if let Some(event) = events.last_mut() {
            // Every event has the same log name
            if text.is_empty() || text.starts_with("Log Name:") {
                continue;
            }
            if !event.is_empty() {
                event.push(' ');
            }
            event.push_str(text);
        }
    }
    events.reverse();
    events
}

fn collect_events() -> Value {
    #[cfg(windows)]
    let result = full_output(
        "wevtutil.exe",
        &["qe", "System", "/c:100", "/rd:true", "/f:text"],
    )
    .map(|raw| windows_events(&raw));
    #[cfg(target_os = "linux")]
    let result = full_output(
        "journalctl",
        &["-n", "100", "--no-pager", "-o", "short-iso"],
    )
    .map(|raw| last_lines(&raw));
    #[cfg(target_os = "macos")]
    let result = full_output("log", &["show", "--last", "1h", "--style", "compact"])
        .map(|raw| last_lines(&raw));
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let result: Result<Vec<String>, &'static str> = Err("unsupported");

    match result {
        Ok(events) => json!({
            "kind": "events",
            "sample_id": uuid::Uuid::new_v4().to_string(),
            "status": "ok",
            "collected_at": now_rfc3339(),
            "data": {"events": events.iter().map(|event| json!({
                "level": "info",
                "source": "",
                "message": event.chars().take(MAX_EVENT_CHARS).collect::<String>(),
            })).collect::<Vec<_>>()},
        }),
        Err(status) => json!({
            "kind": "events",
            "sample_id": uuid::Uuid::new_v4().to_string(),
            "status": status,
            "collected_at": now_rfc3339(),
            "data": {},
        }),
    }
}

fn activity_snapshot(app_name: String) -> Value {
    let now = Instant::now();
    let mut window = match ACTIVITY_WINDOW.lock() {
        Ok(window) => window,
        Err(_) => {
            return json!({
                "kind": "activity",
                "sample_id": uuid::Uuid::new_v4().to_string(),
                "status": "unavailable",
                "collected_at": now_rfc3339(),
                "data": {},
            });
        }
    };
    let last_app = window.last_app.clone();
    if let (Some(last_sample), Some(last_app)) = (window.last_sample, last_app) {
        let seconds = now
            .saturating_duration_since(last_sample)
            .as_secs()
            .min(300);
        *window.seconds.entry(last_app).or_default() += seconds;
    }
    window.last_sample = Some(now);
    window.last_app = Some(app_name.clone());
    window.seconds.entry(app_name).or_default();
    let apps = window
        .seconds
        .iter()
        .map(|(name, seconds)| json!({"name": name, "seconds": seconds}))
        .collect::<Vec<_>>();
    window.seconds.clear();
    json!({
        "kind": "activity",
        "sample_id": uuid::Uuid::new_v4().to_string(),
        "status": "ok",
        "collected_at": now_rfc3339(),
        "data": {"apps": apps},
    })
}

/// The program of the window in front, asked of xdotool: the window's class,
/// and with an xdotool that can't tell it the name of the window's process.
/// Never the title, which names the document, page or mail that is open.
#[cfg(target_os = "linux")]
fn active_program(
    xdotool: impl Fn(&[&str]) -> Result<String, &'static str>,
) -> Result<String, &'static str> {
    if let Ok(class) = xdotool(&["getactivewindow", "getwindowclassname"]) {
        if !class.trim().is_empty() {
            return Ok(class);
        }
    }
    let pid = xdotool(&["getactivewindow", "getwindowpid"])?;
    let pid: u32 = pid.trim().parse().map_err(|_| "unavailable")?;
    // A window from a sandbox names its process by the sandbox's own numbers,
    // which are mostly the kernel's outside. Those have no command line.
    let read = |name: &str| fs::read_to_string(format!("/proc/{pid}/{name}")).unwrap_or_default();
    if read("cmdline").is_empty() {
        return Err("unavailable");
    }
    Ok(read("comm"))
}

fn collect_activity() -> Value {
    let result = {
        #[cfg(windows)]
        {
            command_output(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "(Get-Process | Where-Object MainWindowHandle -ne 0 | Select-Object -First 1 -ExpandProperty ProcessName)",
                ],
            )
        }
        #[cfg(target_os = "linux")]
        {
            active_program(|args| command_output("xdotool", args))
        }
        #[cfg(target_os = "macos")]
        {
            command_output(
                "osascript",
                &[
                    "-e",
                    "tell application \"System Events\" to get name of first application process whose frontmost is true",
                ],
            )
        }
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        {
            Err("unsupported")
        }
    };
    match result {
        Ok(app_name) if !app_name.trim().is_empty() => {
            activity_snapshot(app_name.trim().to_owned())
        }
        Ok(_) => json!({
            "kind": "activity",
            "sample_id": uuid::Uuid::new_v4().to_string(),
            "status": "unavailable",
            "collected_at": now_rfc3339(),
            "data": {},
        }),
        Err(status) => json!({
            "kind": "activity",
            "sample_id": uuid::Uuid::new_v4().to_string(),
            "status": status,
            "collected_at": now_rfc3339(),
            "data": {},
        }),
    }
}

fn browse_files(args: &Value) -> Value {
    let path = args.get("path").and_then(Value::as_str);
    let path = match safe_file_path(path) {
        Ok(path) => path,
        Err(status) => {
            return json!({"status": status, "data": {}});
        }
    };
    let mut entries = Vec::new();
    let read_dir = match fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(_) => return json!({"status": "permission_denied", "data": {}}),
    };
    for entry in read_dir.flatten().take(MAX_DIRECTORY_ROWS) {
        let entry_path = entry.path();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        entries.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "path": entry_path.to_string_lossy(),
            "is_dir": metadata.is_dir(),
            "size_bytes": if metadata.is_file() { metadata.len() } else { 0 },
        }));
    }
    json!({
        "status": "ok",
        "data": {
            "path": path.to_string_lossy(),
            "entries": entries,
        },
    })
}

/// At most `length` bytes of the file at `path` from `offset`, with where
/// they start and the size of the file.
fn read_part(path: &std::path::Path, offset: u64, length: u64) -> std::io::Result<(u64, u64, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let total = fs::metadata(path)?;
    if !total.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let total = total.len();
    let start = offset.min(total);
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes)?;
    Ok((start, total, bytes))
}

fn read_file(args: &Value) -> Value {
    let path = match safe_file_path(args.get("path").and_then(Value::as_str)) {
        Ok(path) => path,
        Err(status) => return json!({"status": status, "data": {}}),
    };
    let offset = args.get("offset_bytes").and_then(Value::as_u64).unwrap_or(0);
    let requested = args
        .get("length_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_FILE_READ as u64)
        .min(MAX_FILE_READ as u64);
    let (start, total, bytes) = match read_part(&path, offset, requested) {
        Ok(part) => part,
        Err(_) => return json!({"status": "permission_denied", "data": {}}),
    };
    json!({
        "status": "ok",
        "data": {
            "path": path.to_string_lossy(),
            "offset_bytes": start,
            "total_bytes": total,
            "data": STANDARD.encode(&bytes),
        },
    })
}

#[cfg(windows)]
fn service_stopped(name: &str) -> bool {
    command_output("sc.exe", &["query", name])
        .map_or(false, |raw| windows_services(&raw).iter().any(|row| row["status"] == "STOPPED"))
}

fn service_control(args: &Value) -> Value {
    let name = match args.get("name").and_then(Value::as_str) {
        Some(name) if !name.is_empty() && name.len() <= 128 => name,
        _ => return json!({"status": "error", "code": "service_name_required"}),
    };
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
    {
        return json!({"status": "error", "code": "invalid_service_name"});
    }
    let action = args.get("action").and_then(Value::as_str).unwrap_or("");
    #[cfg(windows)]
    let result = match action {
        "start" => command_output("sc.exe", &["start", name]),
        "stop" => command_output("sc.exe", &["stop", name]),
        "restart" => {
            // sc returns while the service still stops, and one that has not
            // stopped can't be started
            if command_output("sc.exe", &["stop", name]).is_ok() {
                let asked = Instant::now();
                while !service_stopped(name) {
                    if asked.elapsed() >= SERVICE_STOP_WAIT {
                        return json!({"status": "timeout", "data": {}});
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            command_output("sc.exe", &["start", name])
        }
        "startup" => {
            let startup = match args.get("startup_type").and_then(Value::as_str) {
                Some("auto") => "auto",
                Some("manual") => "demand",
                Some("disabled") => "disabled",
                _ => return json!({"status": "error", "code": "invalid_startup_type"}),
            };
            command_output("sc.exe", &["config", name, "start=", startup])
        }
        _ => Err("unsupported"),
    };
    #[cfg(target_os = "linux")]
    let result = match action {
        "start" | "stop" | "restart" => command_output("systemctl", &[action, name]),
        "startup" => match args.get("startup_type").and_then(Value::as_str) {
            Some("enabled") => command_output("systemctl", &["enable", name]),
            Some("disabled") => command_output("systemctl", &["disable", name]),
            _ => Err("error"),
        },
        _ => Err("unsupported"),
    };
    #[cfg(target_os = "macos")]
    let result: Result<String, &'static str> = Err("unsupported");
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let result: Result<String, &'static str> = Err("unsupported");

    match result {
        Ok(output) => json!({"status": "ok", "data": {"output": output}}),
        Err(status) => json!({"status": status, "data": {}}),
    }
}

fn terminate_process(args: &Value) -> Value {
    let pid = match args.get("pid").and_then(Value::as_u64) {
        Some(pid) if pid > 0 && pid <= usize::MAX as u64 => pid as usize,
        _ => return json!({"status": "error", "code": "pid_required"}),
    };
    let mut system = hbb_common::sysinfo::System::new();
    system.refresh_processes();
    let process = match system.process(pid.into()) {
        Some(process) => process,
        None => return json!({"status": "unavailable", "code": "process_not_found"}),
    };
    if process.kill() {
        json!({"status": "ok", "data": {"pid": pid}})
    } else {
        json!({"status": "permission_denied", "data": {"pid": pid}})
    }
}

fn execute_command(command: &str, args: &Value) -> Value {
    match command {
        "collect.hardware" => json!({
            "snapshot": {
                "kind": "hardware",
                "sample_id": uuid::Uuid::new_v4().to_string(),
                "status": "ok",
                "collected_at": now_rfc3339(),
                "data": crate::common::get_sysinfo(),
            }
        }),
        "collect.metrics" => {
            let envelope = heartbeat();
            json!({
                "snapshot": {
                    "kind": "metrics",
                    "sample_id": envelope["sample_id"],
                    "status": envelope["status"]["metrics"],
                    "collected_at": envelope["collected_at"],
                    "data": envelope["metrics"],
                }
            })
        }
        "collect.services" => json!({"snapshot": collect_services()}),
        "collect.processes" => json!({"snapshot": collect_processes()}),
        "collect.events" => json!({"snapshot": collect_events()}),
        "collect.activity" => {
            let enabled = Config::get_option("telemetry-activity-enabled");
            if enabled != "Y" {
                json!({"status": "permission_denied", "code": "activity_opt_in_required", "data": {}})
            } else {
                json!({"snapshot": collect_activity()})
            }
        }
        "files.browse" => {
            let listing = browse_files(args);
            json!({
                "snapshot": {
                    "kind": "files",
                    "sample_id": uuid::Uuid::new_v4().to_string(),
                    "status": listing["status"],
                    "collected_at": now_rfc3339(),
                    "data": listing["data"],
                }
            })
        }
        "files.read" => read_file(args),
        "service.control" => service_control(args),
        "process.terminate" => terminate_process(args),
        // Fleet tasks run on desktop computers only (fleet/mod.rs)
        "fleet.run" | "fleet.resources" | "fleet.compliance" => {
            let mut result = json!({"status": "unsupported", "code": "platform_not_supported"});
            if command == "fleet.run" {
                result["run_id"] = args.get("run_id").cloned().unwrap_or(Value::Null);
            }
            result
        }
        #[cfg(any(target_os = "linux", windows))]
        crate::updater::headless::UPDATE_NOW => crate::updater::headless::answer_update_now(),
        _ => json!({"status": "unsupported", "code": "command_not_supported", "data": {}}),
    }
}

/// Whether a telemetry command is refused with support_agent_restricted:
/// an incoming-only app runs collect.metrics alone, the Companion
/// the full client's commands (onboard/companion_policy.rs).
fn command_refused(command: &str) -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return refused_in(config::is_incoming_only(), command);
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return config::is_incoming_only() && command != "collect.metrics";
}

/// [`command_refused`] for whether the app is `incoming_only`.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn refused_in(incoming_only: bool, command: &str) -> bool {
    crate::onboard::companion_policy::telemetry_command_refused(
        incoming_only,
        crate::onboard::is_allowed_companion(),
        command,
    )
}

/// The same for fleet work.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn fleet_refused_in(incoming_only: bool) -> bool {
    crate::onboard::companion_policy::fleet_refused(incoming_only, crate::onboard::is_allowed_companion())
}

/// The commands the app answers at the sign-in screen of macOS and Linux
/// (`common::serves_sign_in_screen`), and for a server that may not use its
/// rights (server_rights.rs). It can have full rights at the sign-in
/// screen, for the screen, the keyboard and the mouse, while it runs as the
/// signed-in person otherwise. So whatever isn't named here, a new command too, waits for
/// somebody to sign in or is refused.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
const AT_SIGN_IN_SCREEN: &[&str] = &[
    "collect.hardware",
    "collect.metrics",
    "collect.processes",
    "collect.services",
    crate::response::wire::END_SESSIONS,
    crate::response::wire::LOCK_SCREEN,
    crate::response::wire::MESSAGE,
];

/// What becomes of a command at the sign-in screen.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq)]
enum AtSignInScreen {
    Runs,
    /// No answer: the server sends it again until somebody signs in or it
    /// expires. A fleet task that is refused once is over
    Waits,
    Refused,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn at_sign_in_screen(command: &str) -> AtSignInScreen {
    if AT_SIGN_IN_SCREEN.contains(&command) {
        AtSignInScreen::Runs
    } else if crate::fleet::is_fleet_command(command) {
        AtSignInScreen::Waits
    } else {
        AtSignInScreen::Refused
    }
}

pub fn process_commands(commands: &[Value]) -> Vec<Value> {
    let server_key = Config::get_option(config::keys::OPTION_KEY);
    process_commands_at(commands, std::time::Instant::now(), &server_key)
}

/// [`process_commands`] for commands of an answer that arrived at
/// `arrived`: a response command's expiry counts from then, however long
/// the rest of the answer took. `server_key` is the key of the server that
/// sent them: every server counts its ids from 1.
pub fn process_commands_at(
    commands: &[Value],
    arrived: std::time::Instant,
    server_key: &str,
) -> Vec<Value> {
    let _ = arrived;
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let server = crate::fleet::Server::of(server_key);
    let mut results = Vec::new();
    // Take the commands in the order of their ids, so a resources list gets a
    // later arrival number than the ones sent before it in the same heartbeat.
    // The server sends them so; sort to be sure.
    let mut commands = commands.to_vec();
    commands.sort_by_key(|command| command.get("id").and_then(Value::as_i64).unwrap_or(0));
    for command in &commands {
        let id = match command.get("id").and_then(Value::as_i64) {
            Some(id) if id > 0 => id,
            _ => continue,
        };
        let command_name = command.get("command").and_then(Value::as_str).unwrap_or("");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if crate::common::serves_sign_in_screen() {
            match at_sign_in_screen(command_name) {
                AtSignInScreen::Runs => {}
                AtSignInScreen::Waits => continue,
                AtSignInScreen::Refused => {
                    results.push(json!({
                        "id": id,
                        "status": "permission_denied",
                        "result": {"status": "permission_denied", "code": "no_user_session", "data": {}},
                    }));
                    continue;
                }
            }
        }
        // Until it is known whether the server is allowed, it hears nothing and
        // sends the command again
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if at_sign_in_screen(command_name) != AtSignInScreen::Runs && crate::server_rights::undecided() {
            continue;
        }
        // The same list where an administrator hasn't allowed the server to use
        // this process's rights. A fleet task hears so (fleet/mod.rs)
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if at_sign_in_screen(command_name) == AtSignInScreen::Refused && crate::server_rights::withheld() {
            results.push(json!({
                "id": id,
                "status": "permission_denied",
                "result": {"status": "permission_denied", "code": "not_elevated", "data": {}},
            }));
            continue;
        }
        // Fleet commands keep their own record of what ran, so a command the
        // server sends again while it runs, or after its result got lost, is
        // answered without running twice
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if crate::fleet::is_fleet_command(command_name) {
            let args = command.get("args").cloned().unwrap_or_else(|| json!({}));
            let refused = fleet_refused_in(config::is_incoming_only());
            if let Some(result) = crate::fleet::accept(&server, id, command_name, &args, refused) {
                results.push(result);
            }
            continue;
        }
        // Response actions keep their own record by action_id
        // (response/ledger.rs): a command sent again gets the first result
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        if crate::response::wire::is_command(command_name) {
            if let Some(result) =
                crate::response::process_command(id, command_name, command, arrived)
            {
                results.push(result);
            }
            continue;
        }
        {
            let mut seen = match SEEN_COMMANDS.lock() {
                Ok(seen) => seen,
                Err(_) => continue,
            };
            let command = (server_key.to_owned(), id);
            if seen.contains(&command) {
                continue;
            }
            if seen.len() >= 256 {
                seen.clear();
            }
            seen.insert(command);
        }

        let args = command.get("args").cloned().unwrap_or_else(|| json!({}));
        let result = if command_refused(command_name) {
            json!({"status": "permission_denied", "code": "support_agent_restricted", "data": {}})
        } else {
            execute_command(command_name, &args)
        };
        let status = result
            .get("status")
            .and_then(Value::as_str)
            .or_else(|| result.get("snapshot").and_then(|_| Some("ok")))
            .unwrap_or("error");
        results.push(json!({
            "id": id,
            "status": status,
            "result": result,
        }));
    }
    if !results.is_empty() {
        log::debug!("NeoDesk telemetry commands completed: {}", results.len());
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_services_are_read_in_any_language() {
        let raw = "\r\nNOMBRE_SERVICIO: Spooler\r\nNOMBRE_MOSTRAR: Cola: 1\r\n        TIPO               : 110  WIN32_OWN_PROCESS  (interactive)\r\n        ESTADO             : 4  RUNNING \r\n                                (STOPPABLE, NOT_PAUSABLE)\r\n        CÓD_SALIDA_WIN32   : 0  (0x0)\r\n        PUNTO_COMPROB.     : 0x0\r\n\r\nSERVICE_NAME: W32Time\r\n        TYPE               : 20  WIN32_SHARE_PROCESS  \r\n        STATE              : 1  STOPPED \r\n        WIN32_EXIT_CODE    : 1077  (0x435)\r\n        CHECKPOINT         : 0x0\r\n";
        let rows: Vec<String> = windows_services(raw)
            .iter()
            .map(|row| format!("{} {}", row["name"], row["status"]))
            .collect();
        assert_eq!(rows, ["\"Spooler\" \"RUNNING\"", "\"W32Time\" \"STOPPED\""]);
    }

    #[test]
    fn the_newest_events_are_kept() {
        let log: String = (0..300).map(|n| format!("{n} {}\n", "x".repeat(200))).collect();
        let lines = last_lines(&log);
        assert_eq!(lines.len(), MAX_EVENTS);
        assert!(lines[0].starts_with("200 ") && lines[99].starts_with("299 "));
        let windows = "Event[0]:\r\n  Log Name: System\r\n  Source: B\r\n  Description: \r\nnew\r\n\r\nEvent[1]:\r\n  Log Name: System\r\n  Source: A\r\n  Description: \r\nold\r\n";
        assert_eq!(
            windows_events(windows),
            ["Source: A Description: old", "Source: B Description: new"]
        );
    }

    /// The tests that read the shared CPU and network sampler take turns:
    /// a reading another test takes between a test's two would leave it
    /// less than the minimum window, and no value.
    fn sampler_turn() -> std::sync::MutexGuard<'static, ()> {
        static SAMPLER_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SAMPLER_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A file read takes the server's decimal limits: 1 MB at most and
    /// 64 kB without a length (1,000,000 and 64,000 bytes).
    #[test]
    fn file_reads_take_the_servers_decimal_limits() {
        let Some(home) = home_directory() else {
            return;
        };
        let path = home.join(format!(".neodesk-read-test-{}", std::process::id()));
        fs::write(&path, vec![b'x'; 1_100_000]).unwrap();
        let read = |args: Value| {
            let answer = read_file(&args);
            let data = answer["data"]["data"].as_str().unwrap_or_default().to_string();
            STANDARD.decode(data).unwrap().len()
        };
        let asked = read(json!({"path": path.to_string_lossy(), "length_bytes": 1_048_576}));
        let default = read(json!({"path": path.to_string_lossy()}));
        let _ = fs::remove_file(&path);
        assert_eq!(asked, 1_000_000);
        assert_eq!(default, 64_000);
    }

    fn reading(at: Instant, cpu: Option<f32>, network: &[(&str, u64, u64)]) -> UsageReading {
        UsageReading {
            at,
            cpu_percent: cpu,
            network: network
                .iter()
                .map(|(name, rx, tx)| (name.to_string(), (*rx, *tx)))
                .collect(),
        }
    }

    const GAP: Duration = Duration::from_millis(200);

    #[test]
    fn first_reading_reports_nothing() {
        // A single refresh on Windows reads 100 %: not a measurement
        let now = reading(Instant::now(), Some(100.0), &[("eth0", 5_000, 7_000)]);
        assert_eq!(usage_between(None, &now, GAP), Usage::default());
    }

    #[test]
    fn readings_closer_than_the_minimum_gap_report_nothing() {
        let start = Instant::now();
        let before = reading(start, Some(10.0), &[("eth0", 0, 0)]);
        let same = reading(start, Some(55.0), &[("eth0", 100, 100)]);
        assert_eq!(usage_between(Some(&before), &same, GAP), Usage::default());
        let soon = reading(
            start + Duration::from_millis(50),
            Some(55.0),
            &[("eth0", 100, 100)],
        );
        assert_eq!(usage_between(Some(&before), &soon, GAP), Usage::default());
    }

    #[test]
    fn cpu_and_network_rates_cover_the_window() {
        let start = Instant::now();
        let before = reading(start, Some(3.0), &[("eth0", 1_000, 2_000), ("wlan0", 0, 0)]);
        let after = reading(
            start + Duration::from_secs(60),
            Some(37.5),
            &[("eth0", 61_000, 3_200), ("wlan0", 6_000, 600)],
        );
        let usage = usage_between(Some(&before), &after, GAP);
        assert_eq!(usage.cpu_percent, Some(37.5));
        assert_eq!(usage.window_seconds, Some(60.0));
        assert_eq!(usage.received_bytes, Some(66_000));
        assert_eq!(usage.transmitted_bytes, Some(1_800));
        assert_eq!(usage.received_per_second, Some(1_100.0));
        assert_eq!(usage.transmitted_per_second, Some(30.0));
    }

    #[test]
    fn a_counter_that_went_back_or_a_new_interface_is_left_out() {
        let start = Instant::now();
        let before = reading(
            start,
            Some(1.0),
            &[("eth0", 9_000, 9_000), ("eth1", 100, 100)],
        );
        let after = reading(
            start + Duration::from_secs(10),
            Some(1.0),
            &[
                ("eth0", 500, 500),
                ("eth1", 1_100, 200),
                ("docker0", 50_000, 50_000),
            ],
        );
        let usage = usage_between(Some(&before), &after, GAP);
        assert_eq!(usage.received_per_second, Some(100.0));
        assert_eq!(usage.transmitted_per_second, Some(10.0));

        // Nothing comparable at all: no rates rather than zero
        let reset = reading(
            start + Duration::from_secs(20),
            Some(1.0),
            &[("eth0", 1, 1)],
        );
        let usage = usage_between(Some(&before), &reset, GAP);
        assert_eq!(usage.received_per_second, None);
        assert_eq!(usage.cpu_percent, Some(1.0));
    }

    #[test]
    fn cpu_outside_zero_to_hundred_is_clamped_or_dropped() {
        let start = Instant::now();
        let before = reading(start, None, &[]);
        let high = reading(start + Duration::from_secs(1), Some(100.4), &[]);
        assert_eq!(
            usage_between(Some(&before), &high, GAP).cpu_percent,
            Some(100.0)
        );
        let nan = reading(start + Duration::from_secs(1), Some(f32::NAN), &[]);
        assert_eq!(usage_between(Some(&before), &nan, GAP).cpu_percent, None);
    }

    #[test]
    fn loopback_interfaces_are_not_traffic() {
        assert!(is_loopback("lo"));
        assert!(is_loopback("lo0"));
        assert!(is_loopback("Loopback Pseudo-Interface 1"));
        assert!(!is_loopback("eth0"));
        assert!(!is_loopback("Ethernet"));
    }

    #[test]
    fn heartbeat_says_which_window_its_cpu_value_covers() {
        let _turn = sampler_turn();
        heartbeat();
        std::thread::sleep(Duration::from_millis(300));
        let value = heartbeat();
        let window = value["metrics"]["cpu_window_seconds"]
            .as_f64()
            .expect("a window");
        assert!(window > 0.0);
    }

    /// The fullest of the computer's own disks counts: a full USB stick, a
    /// full share and a disk without a size don't.
    #[test]
    fn the_fullest_disk_is_one_of_the_computers_own() {
        let disk = |total, available, removable, file_system: &str| DiskSpace {
            total,
            available,
            removable,
            file_system: file_system.to_owned(),
        };
        let own = || vec![disk(4000, 3600, false, "ext4"), disk(500, 25, false, "NTFS")];
        assert_eq!(fullest_disk_percent(own()), Some(95.0));
        let mut all = own();
        all.push(disk(64, 0, true, "vfat"));
        all.push(disk(0, 0, false, "ext4"));
        for share in ["cifs", "smb3", "fuse.sshfs", "CIFS"] {
            all.push(disk(1000, 1, false, share));
        }
        // Read-only images are always full
        for image in ["fuse.Editor.AppImage", "fuse.snapfuse", "erofs", "overlay"] {
            all.push(disk(100, 0, false, image));
        }
        assert_eq!(fullest_disk_percent(all), Some(95.0));
        // A container's root and a pool of disks are the computer's own
        assert_eq!(fullest_disk_percent(vec![disk(100, 20, false, "overlay")]), Some(80.0));
        assert_eq!(fullest_disk_percent(vec![disk(100, 0, false, "fuse.mergerfs")]), Some(100.0));
        assert_eq!(fullest_disk_percent(vec![disk(100, 0, false, "fuseblk")]), Some(100.0));
        assert_eq!(fullest_disk_percent(vec![disk(64, 0, true, "vfat")]), None);
    }

    #[test]
    fn heartbeat_has_bounded_contract_fields() {
        let _turn = sampler_turn();
        let value = heartbeat();
        assert_eq!(value["telemetry_schema"], 1);
        assert!(value["sample_id"].as_str().is_some());
        assert!(value["metrics"].is_object());
        assert!(value["status"].is_object());
        assert!(
            value["metrics"]["disk_percent"].is_number()
                || value["metrics"]["disk_percent"].is_null()
        );
        // The key is there also when the value is unknown
        let metrics = value["metrics"].as_object().expect("metrics");
        assert!(metrics.contains_key("fullest_disk_percent"));
        assert!(value["metrics"]["network"].is_object() || value["metrics"]["network"].is_null());
        assert_eq!(value["status"]["services"], "on_demand");
        assert_eq!(value["status"]["processes"], "on_demand");
        assert_eq!(value["status"]["events"], "on_demand");
    }

    /// A busy second between two heartbeats shows as CPU load. The old
    /// heartbeat read one refresh of a new System: 100 on Windows and 0 on
    /// Linux whatever the computer did (L480).
    #[test]
    fn heartbeat_measures_cpu_load_between_samples() {
        let _turn = sampler_turn();
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        heartbeat();
        let stop = Arc::new(AtomicBool::new(false));
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let workers = (0..cores)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut x = 0_u64;
                    while !stop.load(Ordering::Relaxed) {
                        x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
                    }
                })
            })
            .collect::<Vec<_>>();
        std::thread::sleep(Duration::from_millis(1500));
        let value = heartbeat();
        stop.store(true, Ordering::Relaxed);
        for worker in workers {
            worker.join().ok();
        }
        let cpu = value["metrics"]["cpu_percent"]
            .as_f64()
            .expect("a CPU value");
        assert!(cpu > 50.0, "a busy second reported as {cpu} % CPU");
    }

    #[test]
    fn activity_snapshot_reports_elapsed_seconds() {
        let first = activity_snapshot("first-app".to_owned());
        assert_eq!(first["status"], "ok");
        assert_eq!(first["data"]["apps"][0]["seconds"], 0);

        let second = activity_snapshot("second-app".to_owned());
        let apps = second["data"]["apps"].as_array().unwrap();
        assert!(apps.iter().any(|app| app["name"] == "first-app"));
        assert!(apps.iter().all(|app| app["seconds"].is_u64()));
    }

    #[test]
    fn metrics_command_returns_snapshot() {
        let _turn = sampler_turn();
        let results = process_commands(&[json!({
            "id": 900_001,
            "command": "collect.metrics",
        })]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["status"], "ok");
        assert_eq!(results[0]["result"]["snapshot"]["kind"], "metrics");
    }

    /// A fleet command the server sends again is answered again: the
    /// server keeps it open until a final result arrives, and the one sent
    /// before may have been lost. The dedupe set of the other commands
    /// would swallow it.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_fleet_command_sent_again_is_answered_again() {
        let _allowed = crate::server_rights::test_granted(true);
        let command = json!({
            "id": 900_101,
            "command": "fleet.run",
            "args": {"run_id": 7, "type": "teleport"},
        });
        for _ in 0..2 {
            let results = process_commands(&[command.clone()]);
            assert_eq!(results.len(), 1);
            assert_eq!(results[0]["id"], 900_101);
            assert_eq!(results[0]["status"], "unsupported");
            assert_eq!(results[0]["result"]["run_id"], 7);
        }
    }

    /// A server that no administrator allowed hears how the computer is doing,
    /// and nothing else. While that isn't known yet, it gets no answer.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn nothing_runs_for_a_server_that_is_not_allowed() {
        let _turn = sampler_turn();
        let _config = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _open = crate::server_rights::test_granted(false);
        let file = std::env::temp_dir().join(format!("nd-copy-commands-{}", uuid::Uuid::new_v4()));
        let script = format!("echo run > \"{}\"", file.display());
        let work = [
            ("files.browse", json!({"path": "."})),
            ("files.read", json!({"path": "."})),
            ("process.terminate", json!({"pid": 0})),
            ("service.control", json!({"name": "", "action": "stop"})),
            ("fleet.run", json!({"run_id": 8, "type": "script", "script": script, "timeout_seconds": 30})),
            ("fleet.compliance", json!({})),
            ("fleet.resources", json!({"revision": "r1", "resources": []})),
        ];
        let answers = |first: i64| {
            let ids = first..;
            let commands: Vec<_> = ids.zip(&work).map(|(id, (name, args))| json!({"id": id, "command": name, "args": args})).collect();
            process_commands(&commands)
        };
        let note = |value: &str| Config::set_option(crate::server_rights::OPTION.to_owned(), value.to_owned());
        for (installed, first) in [(true, 900_201), (false, 900_301)] {
            let _installed = crate::server_rights::test_installed(installed);
            if installed {
                note("");
                assert!(answers(first).is_empty(), "no answer before it is known");
                let results = process_commands(&[json!({"id": first + 90, "command": "collect.metrics"})]);
                assert_eq!(results[0]["status"], "ok");
            }
            note(crate::server_rights::OPEN);
            let results = answers(first);
            assert_eq!(results.len(), work.len());
            for (result, (name, _)) in results.iter().zip(&work) {
                assert_eq!(result["status"], "permission_denied", "{name}: {result}");
                assert_eq!(result["result"]["code"], "not_elevated", "{name}");
            }
            let results = process_commands(&[json!({"id": first + 91, "command": "collect.metrics"})]);
            assert_eq!(results[0]["status"], "ok");
        }
        std::thread::sleep(Duration::from_millis(500));
        assert!(!file.exists(), "no script runs");
    }

    /// L500: a process that does not run the server (the window) never
    /// seals, so it neither reads nor writes the sequence counter. The
    /// window used to count from its own stale copy and write it back.
    #[test]
    fn only_the_server_process_seals_and_counts() {
        assert!(!crate::common::seals_neodesk_requests());
        let before = (
            LocalConfig::get_option(TELEMETRY_SEQUENCE),
            crate::hbbs_http::seal_sequence::read(&sequence_file()),
        );
        for hybrid in [None, Some(vec![7u8; hbb_common::hybrid::PUBLIC_KEY_SIZE])] {
            let key = SealingKey {
                id: "key-id".to_owned(),
                public_key: STANDARD.encode([7u8; 32]),
                hybrid,
                seals_rule_reads_hint: false,
            };
            let refused = seal_payload(&json!({}), &key, "523280558", &Call::heartbeat()).err().unwrap();
            assert!(refused.contains("server process"), "{refused}");
        }
        assert_eq!(
            (
                LocalConfig::get_option(TELEMETRY_SEQUENCE),
                crate::hbbs_http::seal_sequence::read(&sequence_file()),
            ),
            before
        );
    }

    /// "2026-12-02T14:03:05.123Z": UTC, milliseconds, Z.
    fn is_ms_z(at: &str) -> bool {
        chrono::DateTime::parse_from_rfc3339(at).is_ok()
            && at.len() == 24
            && at.ends_with('Z')
            && at.as_bytes()[19] == b'.'
    }

    #[test]
    fn times_go_out_in_utc_with_milliseconds() {
        let _turn = sampler_turn();
        assert!(is_ms_z(&now_rfc3339()), "{}", now_rfc3339());
        let value = heartbeat();
        let at = value["collected_at"].as_str().or(value["metrics"]["collected_at"].as_str());
        if let Some(at) = at {
            assert!(is_ms_z(at), "{at}");
        }
    }

    #[test]
    fn rates_go_out_in_bits_per_second() {
        let _turn = sampler_turn();
        assert_eq!(bits_per_second(1_100.0), 8_800);
        assert_eq!(bits_per_second(0.4), 3);
        assert_eq!(bits_per_second(-1.0), 0);
        heartbeat();
        std::thread::sleep(Duration::from_millis(300));
        let network = &heartbeat()["metrics"]["network"];
        if network.is_object() {
            assert!(network["received_bps"].is_u64(), "{network}");
            assert!(network["transmitted_bps"].is_u64(), "{network}");
            assert!(network.get("received_per_second").is_none(), "{network}");
        }
    }

    #[test]
    fn command_times_are_rfc3339_and_unix_numbers_are_refused() {
        assert_eq!(
            unix_seconds(Some(&json!("2026-12-02T14:03:05.123Z"))),
            Some(1_796_220_185)
        );
        assert_eq!(unix_seconds(Some(&json!(1_796_220_185))), None);
        assert_eq!(unix_seconds(None), None);
    }

    #[test]
    fn processes_name_their_units() {
        let value = collect_processes();
        let rows = value["data"]["processes"].as_array().unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            assert!(row.get("cpu").is_none() && row.get("memory_mb").is_none(), "{row}");
            assert!(row["memory_bytes"].is_u64(), "{row}");
        }
    }

    #[test]
    fn file_reads_and_listings_name_their_bytes() {
        let Some(home) = home_directory() else { return };
        let dir = home.join(format!(".nd-telemetry-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        fs::write(&file, b"hello world").unwrap();
        let read = read_file(&json!({"path": file.to_string_lossy(), "offset_bytes": 6, "length_bytes": 3}));
        let listed = browse_files(&json!({"path": dir.to_string_lossy()}));
        fs::remove_dir_all(&dir).ok();
        assert_eq!(read["status"], "ok", "{read}");
        assert_eq!(read["data"]["offset_bytes"], 6);
        assert_eq!(read["data"]["total_bytes"], 11);
        assert_eq!(read["data"]["data"], STANDARD.encode(b"wor"));
        assert!(read["data"].get("offset").is_none() && read["data"].get("total").is_none());
        let entry = &listed["data"]["entries"][0];
        assert_eq!(entry["size_bytes"], 11, "{listed}");
        assert!(entry.get("size").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_part_of_a_huge_file_is_read_alone() {
        use std::io::{Seek, SeekFrom, Write};
        let Some(home) = home_directory() else { return };
        let path = home.join(format!(".neodesk-huge-test-{}", std::process::id()));
        // Takes no space on the disk and fits in no memory
        let huge = 8_u64 << 40;
        let mut file = fs::File::create(&path).unwrap();
        let sparse = file
            .set_len(huge)
            .and_then(|_| file.seek(SeekFrom::Start(huge - 4)))
            .and_then(|_| file.write_all(b"last"));
        let end = read_file(&json!({"path": path.to_string_lossy(), "offset_bytes": huge - 4, "length_bytes": 10}));
        let past = read_file(&json!({"path": path.to_string_lossy(), "offset_bytes": huge + 4}));
        fs::remove_file(&path).ok();
        sparse.unwrap();
        assert_eq!(end["data"]["data"], STANDARD.encode(b"last"), "{end}");
        assert_eq!(end["data"]["total_bytes"], huge);
        assert_eq!((&past["data"]["offset_bytes"], &past["data"]["data"]), (&json!(huge), &json!("")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn app_usage_names_the_program_and_not_the_window() {
        let own = std::process::id().to_string();
        let xdotool = |class: Result<&'static str, &'static str>, pid: &str| {
            let pid = pid.to_owned();
            move |args: &[&str]| match args {
                ["getactivewindow", "getwindowclassname"] => class.map(str::to_owned),
                ["getactivewindow", "getwindowpid"] => Ok(pid.clone()),
                ["getactivewindow", "getwindowname"] => Ok("Salaries.odt - Writer".to_owned()),
                _ => Err("unsupported"),
            }
        };
        assert_eq!(active_program(xdotool(Ok("libreoffice-writer"), &own)).unwrap(), "libreoffice-writer");
        // An older xdotool doesn't know the class
        let comm = fs::read_to_string("/proc/self/comm").unwrap();
        assert_eq!(active_program(xdotool(Err("permission_denied"), &own)).unwrap(), comm);
        assert!(active_program(xdotool(Ok(""), "none")).is_err());
    }

    #[test]
    fn file_path_cannot_escape_home() {
        if home_directory().is_some() {
            assert!(safe_file_path(Some("..")).is_err());
        }
    }

    /// A command nobody thought of for the sign-in screen doesn't run there.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn at_the_sign_in_screen_only_the_named_commands_run() {
        for command in ["collect.metrics", "collect.hardware", "response.end_sessions"] {
            assert_eq!(at_sign_in_screen(command), AtSignInScreen::Runs, "{command}");
        }
        for command in ["fleet.run", "fleet.resources", "fleet.compliance"] {
            assert_eq!(at_sign_in_screen(command), AtSignInScreen::Waits, "{command}");
        }
        for command in [
            "files.browse",
            "files.read",
            "service.control",
            "process.terminate",
            "collect.events",
            "response.isolate",
            "a.command.of.tomorrow",
            "",
        ] {
            assert_eq!(at_sign_in_screen(command), AtSignInScreen::Refused, "{command}");
        }
    }

    /// The server settles a change by its own ID and revision, so a refused
    /// one is reported by those, not by the change taken before it.
    #[test]
    fn a_refused_connection_mode_is_reported_as_the_change_it_was() {
        // Only the server that asked hears of it, and other tests change the server
        let _server = crate::ipc::device_key_tests::lock();
        // This build takes no such change, which is a refusal like any other
        let command = json!({"command_id": "c-8", "mode": "incoming-only", "revision": 8});
        assert_eq!(process_connection_mode_command(&command)["status"], "rejected");
        let report = crate::hbbs_http::neodesk::connection_policy_fields();
        assert_eq!(report["last_command_id"], "c-8", "{report}");
        assert_eq!(report["policy_revision"], 8);
        assert_eq!(report["policy_status"], "rejected");
        assert_eq!(report["policy_error"], "remote_control_not_enabled");
        assert_eq!(report["effective_conn_mode"], "normal");
    }
}
