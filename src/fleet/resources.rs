//! fleet.resources: the printers, network drives, DNS servers, VPN
//! connections and proxy the server wants on this computer.
//!
//! The list is the whole desired state. What the client set up under an
//! earlier revision and the list no longer has is taken away again, so the
//! client remembers what it set up and the revision it came with.

use std::{
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use hbb_common::log;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{dns, host, Server};
use crate::hbbs_http::enrollment;

const STATE_OPTION: &str = "nd-fleet-resources";
/// How long a removal that failed waits for the next try
const REMOVAL_RETRY: Duration = Duration::from_secs(600);
/// How long the server has to be gone, or another one, before what it set up
/// goes: the settings can name none for a moment while they change
const GONE_FOR: Duration = Duration::from_secs(60);
/// How long no list is taken after an uninstall took everything away: the
/// service still runs until the uninstaller stops it
const UNINSTALLING_FOR: Duration = Duration::from_secs(300);

lazy_static::lazy_static! {
    static ref APPLY_LOCK: Mutex<()> = Mutex::new(());
    static ref REMOVALS_TRIED: Mutex<Option<Instant>> = Mutex::new(None);
    static ref FORMER_SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    static ref UNINSTALL_BEGAN: Mutex<Option<Instant>> = Mutex::new(None);
    /// The arrival number of the last resources list applied, so a list that
    /// reaches the client late is not applied over a newer one.
    static ref LAST_APPLIED: Mutex<u64> = Mutex::new(0);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Printer,
    NetworkDrive,
    Dns,
    Vpn,
    Proxy,
}

impl Kind {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "printer" => Self::Printer,
            "network_drive" => Self::NetworkDrive,
            "dns" => Self::Dns,
            "vpn" => Self::Vpn,
            "proxy" => Self::Proxy,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Printer => "printer",
            Self::NetworkDrive => "network_drive",
            Self::Dns => "dns",
            Self::Vpn => "vpn",
            Self::Proxy => "proxy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    pub id: i64,
    pub kind: Kind,
    pub name: String,
    pub address: String,
}

/// Something the client set up, with what it needs to take it away
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub address: String,
    /// Platform detail, such as the drive letter a network drive got
    #[serde(default)]
    pub handle: String,
    /// The list no longer has it, but taking it away failed
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removal_failed: bool,
}

impl Applied {
    fn same(&self, resource: &Resource) -> bool {
        self.id == resource.id
            && self.kind == resource.kind.name()
            && self.name == resource.name
            && self.address == resource.address
    }

    /// Whether taking one away takes the other away too, such as two network
    /// drives with one letter. A computer has one proxy and one DNS setting.
    fn same_place(&self, other: &Applied) -> bool {
        self.kind == other.kind
            && (self.kind == Kind::Proxy.name()
                || self.kind == Kind::Dns.name()
                || self.handle.to_lowercase() == other.handle.to_lowercase())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub applied: Vec<Applied>,
    /// The computer's own DNS servers while ours are set. Without a dns item
    /// beside them they still have to be put back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns: Option<dns::Before>,
    /// The server the list is of ([`Server`]), empty in a record from before
    /// it was noted
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
}

impl Saved {
    fn has_any(&self) -> bool {
        !self.applied.is_empty() || self.dns.is_some()
    }

    /// Notes the server where none is noted. Whether that changed anything.
    fn mark(&mut self, server: &Server) -> bool {
        let marks = self.has_any() && self.server.is_empty() && !server.0.is_empty();
        if marks {
            self.server = server.0.clone();
        }
        marks
    }

    /// Whether something is set up here that a former server wanted. `now` is
    /// the computer's server, None without one. What was to go already and
    /// failed is left to retry_removals.
    fn is_of_former(&self, now: Option<&Server>) -> bool {
        self.applied.iter().any(|a| !a.removal_failed)
            && now.map_or(true, |now| !now.may_be(&Server(self.server.clone())))
    }

    fn has_dns_items(&self) -> bool {
        self.applied.iter().any(|a| a.kind == Kind::Dns.name())
    }

    /// Whether the computer's own DNS servers still have to be put back
    fn dns_pending(&self) -> bool {
        self.dns.is_some() && !self.has_dns_items()
    }

    /// The failed removals to try again. One whose place a listed resource has
    /// by now waits for the next list, which sets that resource up again.
    fn pending_removals(&self) -> Vec<Applied> {
        self.applied
            .iter()
            .filter(|a| a.removal_failed)
            .filter(|a| {
                !self
                    .applied
                    .iter()
                    .any(|other| !other.removal_failed && other.same_place(a))
            })
            .cloned()
            .collect()
    }

    /// Whether retry_removals has something to do
    fn has_pending(&self) -> bool {
        self.dns_pending() || !self.pending_removals().is_empty()
    }
}

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(windows, allow(dead_code))]
pub enum ItemError {
    Unsupported(String),
    Failed(String),
}

/// What sets things up on this platform
pub trait Backend {
    /// Sets up `resource`, `previous` being what an earlier revision set up
    /// for the same item. Gives the handle to remove it by.
    fn add(&mut self, resource: &Resource, previous: Option<&Applied>)
        -> Result<String, ItemError>;
    fn remove(&mut self, applied: &Applied) -> Result<(), String>;
    /// Puts these DNS servers on the active network adapters
    fn set_dns(&mut self, servers: &[IpAddr]) -> Result<String, ItemError>;
    /// Gives the adapters their own DNS servers back
    fn reset_dns(&mut self, handle: &str) -> Result<(), String>;
    /// Where the computer's own DNS servers have to be saved. set_dns and
    /// reset_dns are then only for what a version before that set up.
    fn adapters(&mut self) -> Option<&mut dyn dns::Adapters> {
        None
    }
}

fn clean_text(value: &str, max: usize) -> Option<String> {
    let value = value.trim();
    if value.len() > max || value.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(value.to_owned())
}

/// The DNS servers of a dns resource: addresses split by commas, semicolons
/// or spaces
pub fn dns_servers(address: &str) -> Result<Vec<IpAddr>, String> {
    let servers = address
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| {
            part.parse::<IpAddr>()
                .map_err(|_| format!("\"{part}\" is no IP address."))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if servers.is_empty() {
        return Err("The DNS resource has no server address.".to_owned());
    }
    Ok(servers)
}

/// host and port of a proxy address: "host:port", "http://host:port/",
/// "[::1]:3128". The port is 8080 when missing.
pub fn proxy_endpoint(address: &str) -> Result<(String, u16), String> {
    let rest = address.trim();
    let rest = rest
        .strip_prefix("http://")
        .or_else(|| rest.strip_prefix("https://"))
        .unwrap_or(rest)
        .trim_end_matches('/');
    let (host, port) = if rest.starts_with('[') {
        let (host, port) = crate::common::split_bracketed_address(rest).ok_or_else(|| {
            format!(
                "\"{address}\" is no proxy address. Use address:port, or [address]:port \
                 for an IPv6 address."
            )
        })?;
        (host.to_owned(), port)
    } else {
        match rest.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host.to_owned(), port),
            Some(_) => return Err(format!("\"{address}\": put an IPv6 address in brackets.")),
            None => (rest.to_owned(), ""),
        }
    };
    let valid_host = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c));
    if !valid_host {
        return Err(format!("\"{address}\" is no proxy address."));
    }
    let port = if port.is_empty() {
        8080
    } else {
        match port.parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => return Err(format!("\"{port}\" is no port.")),
        }
    };
    Ok((host, port))
}

/// A Windows share: \\server\share with an optional path after it. None with a
/// character no Windows path has.
pub fn unc_path(address: &str) -> Option<String> {
    let address = address.trim().replace('/', "\\");
    let rest = address.strip_prefix("\\\\")?;
    let mut parts = rest.split('\\');
    let server = parts.next()?;
    let share = parts.next()?;
    let no_path = |c: char| c.is_control() || "\"<>|*?".contains(c);
    if server.is_empty() || share.is_empty() || rest.contains(no_path) || address.len() > 260 {
        return None;
    }
    Some(address.trim_end_matches('\\').to_owned())
}

/// A host name or an IP address
pub fn host_name(address: &str) -> Option<String> {
    let address = address.trim();
    if address.parse::<IpAddr>().is_ok() {
        return Some(address.to_owned());
    }
    let valid = !address.is_empty()
        && address.len() <= 253
        && !address.starts_with('-')
        && address
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c));
    valid.then(|| address.to_owned())
}

/// The drive letter a network drive's name asks for: "Z:" or "Z"
#[cfg_attr(not(windows), allow(dead_code))]
pub fn drive_letter(name: &str) -> Option<char> {
    let name = name.trim();
    let name = name.strip_suffix(':').unwrap_or(name);
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), None) if letter.is_ascii_alphabetic() => Some(letter.to_ascii_uppercase()),
        _ => None,
    }
}

/// Reads one entry of the list; an error names what is wrong with it
pub fn parse_resource(value: &Value) -> Result<Resource, (i64, String)> {
    let id = value.get("id").and_then(Value::as_i64).unwrap_or(0);
    let kind_name = value.get("type").and_then(Value::as_str).unwrap_or("");
    let kind = Kind::parse(kind_name)
        .ok_or_else(|| (id, format!("Unknown resource type \"{kind_name}\".")))?;
    let name = clean_text(value.get("name").and_then(Value::as_str).unwrap_or(""), 128)
        .ok_or_else(|| {
            (
                id,
                "The name is too long or has control characters.".to_owned(),
            )
        })?;
    let address = clean_text(
        value.get("address").and_then(Value::as_str).unwrap_or(""),
        512,
    )
    .ok_or_else(|| {
        (
            id,
            "The address is too long or has control characters.".to_owned(),
        )
    })?;
    let resource = Resource {
        id,
        kind,
        name,
        address,
    };
    validate(&resource).map_err(|message| (id, message))?;
    Ok(resource)
}

fn validate(resource: &Resource) -> Result<(), String> {
    match resource.kind {
        Kind::Dns => dns_servers(&resource.address).map(|_| ()),
        Kind::Proxy => proxy_endpoint(&resource.address).map(|_| ()),
        Kind::NetworkDrive => unc_path(&resource.address).map(|_| ()).ok_or_else(|| {
            "A network drive's address is a share like \\\\server\\share, without \" < > | * or ?.".to_owned()
        }),
        Kind::Printer => {
            if unc_path(&resource.address).is_some() || host_name(&resource.address).is_some() {
                Ok(())
            } else {
                Err("A printer's address is \\\\server\\printer, without \" < > | * or ?, or the printer's host name or IP address.".to_owned())
            }
        }
        Kind::Vpn => {
            if resource.name.is_empty() {
                Err("A VPN connection needs a name.".to_owned())
            } else if host_name(&resource.address).is_none() {
                Err("A VPN's address is the server's host name or IP address.".to_owned())
            } else {
                Ok(())
            }
        }
    }
}

fn item(id: i64, status: &str, message: impl Into<String>) -> Value {
    json!({"id": id, "status": status, "message": message.into()})
}

/// Applies `args` over `saved` with `backend`: the new saved state, the
/// overall status and the result for the server.
pub fn reconcile(args: &Value, saved: &Saved, backend: &mut dyn Backend) -> (Saved, String, Value) {
    let revision = args
        .get("revision")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(128)
        .collect::<String>();
    let listed = args
        .get("resources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut items = Vec::new();
    let mut desired = Vec::new();
    for value in &listed {
        match parse_resource(value) {
            Ok(resource) => desired.push(resource),
            Err((id, message)) => items.push(item(id, "error", message)),
        }
    }

    // Take away what is gone or changed. DNS is one setting for all dns
    // items together, handled below.
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    let mut old_dns = None;
    for applied in &saved.applied {
        if applied.kind == Kind::Dns.name() {
            old_dns.get_or_insert_with(|| applied.handle.clone());
            continue;
        }
        if desired.iter().any(|resource| applied.same(resource)) {
            kept.push(applied.clone());
            continue;
        }
        match backend.remove(applied) {
            Ok(()) => removed.push(item(applied.id, "ok", "Removed.")),
            Err(message) => {
                removed.push(item(applied.id, "error", message));
                // retry_removals and the next revision try again
                kept.push(Applied {
                    removal_failed: true,
                    ..applied.clone()
                });
            }
        }
    }

    let mut applied_now: Vec<Applied> = kept
        .iter()
        .filter(|applied| !desired.iter().any(|resource| applied.same(resource)))
        .cloned()
        .collect();

    let mut dns_before = saved.dns.clone();
    let own_dns = dns_before.is_some() || old_dns.is_none();

    // DNS: the servers of all dns items in their order
    let dns_items: Vec<&Resource> = desired.iter().filter(|r| r.kind == Kind::Dns).collect();
    if dns_items.is_empty() {
        if let Some(before) = &saved.dns {
            match put_dns_back(backend, before) {
                Ok(()) => {
                    dns_before = None;
                    removed.push(item(0, "ok", "DNS servers reset."));
                }
                // retry_removals tries again
                Err(message) => removed.push(item(0, "error", message)),
            }
        } else if let Some(handle) = old_dns {
            match backend.reset_dns(&handle) {
                Ok(()) => removed.push(item(0, "ok", "DNS servers reset.")),
                Err(message) => {
                    removed.push(item(0, "error", message));
                    applied_now.extend(
                        saved
                            .applied
                            .iter()
                            .filter(|a| a.kind == Kind::Dns.name())
                            .map(|a| Applied {
                                removal_failed: true,
                                ..a.clone()
                            }),
                    );
                }
            }
        }
    } else {
        let mut servers = Vec::new();
        for resource in &dns_items {
            for server in dns_servers(&resource.address).unwrap_or_default() {
                if !servers.contains(&server) {
                    servers.push(server);
                }
            }
        }
        let outcome = match backend.adapters().filter(|_| own_dns) {
            Some(adapters) => dns::set(adapters, &mut dns_before, &servers)
                .map(|_| "adapters".to_owned())
                .map_err(ItemError::Failed),
            None => backend.set_dns(&servers),
        };
        for resource in &dns_items {
            match &outcome {
                Ok(handle) => {
                    // The first handle is the one that knows the adapters'
                    // own settings
                    let handle = old_dns.clone().unwrap_or_else(|| handle.clone());
                    applied_now.push(applied_of(resource, handle));
                    items.push(item(resource.id, "ok", "DNS servers set."));
                }
                Err(ItemError::Unsupported(message)) => {
                    items.push(item(resource.id, "unsupported", message.clone()))
                }
                Err(ItemError::Failed(message)) => {
                    items.push(item(resource.id, "error", message.clone()))
                }
            }
        }
        if outcome.is_err() {
            if old_dns.is_none() {
                // Nothing half done stays
                if let Some(before) = &dns_before {
                    if put_dns_back(backend, before).is_ok() {
                        dns_before = None;
                    }
                } else if backend.adapters().is_none() {
                    let _ = backend.reset_dns("");
                }
            }
            if let Some(handle) = &old_dns {
                // Still in place from before
                applied_now.extend(
                    saved
                        .applied
                        .iter()
                        .filter(|a| a.kind == Kind::Dns.name())
                        .map(|a| Applied {
                            handle: handle.clone(),
                            removal_failed: false,
                            ..a.clone()
                        }),
                );
            }
        }
    }

    let mut proxy_done = false;
    for resource in desired.iter().filter(|r| r.kind != Kind::Dns) {
        if resource.kind == Kind::Proxy {
            if proxy_done {
                items.push(item(
                    resource.id,
                    "error",
                    "Only one proxy applies; an earlier one in the list won.",
                ));
                continue;
            }
            proxy_done = true;
        }
        let previous = saved.applied.iter().find(|a| a.same(resource));
        match backend.add(resource, previous) {
            Ok(handle) => {
                applied_now.push(applied_of(resource, handle));
                items.push(item(resource.id, "ok", ""));
            }
            Err(ItemError::Unsupported(message)) => {
                items.push(item(resource.id, "unsupported", message))
            }
            Err(ItemError::Failed(message)) => {
                items.push(item(resource.id, "error", message));
                if let Some(previous) = previous {
                    // It was there before; it may still be
                    applied_now.push(Applied {
                        removal_failed: false,
                        ..previous.clone()
                    });
                }
            }
        }
    }

    let status = if items
        .iter()
        .chain(removed.iter())
        .any(|i| i["status"] == "error")
    {
        "error"
    } else {
        "ok"
    };
    let mut result = json!({"revision": revision, "items": items});
    if !removed.is_empty() {
        result["removed"] = Value::Array(removed);
    }
    (
        Saved {
            revision,
            applied: applied_now,
            dns: dns_before,
            server: saved.server.clone(),
        },
        status.to_owned(),
        result,
    )
}

fn applied_of(resource: &Resource, handle: String) -> Applied {
    Applied {
        id: resource.id,
        kind: resource.kind.name().to_owned(),
        name: resource.name.clone(),
        address: resource.address.clone(),
        handle,
        removal_failed: false,
    }
}

pub fn load_saved() -> Saved {
    serde_json::from_str(&host::load(STATE_OPTION)).unwrap_or_default()
}

/// Called while APPLY_LOCK is held. An empty record is none.
fn store_saved(saved: &Saved) {
    let text = if saved.has_any() || !saved.revision.is_empty() {
        serde_json::to_string(saved).unwrap_or_default()
    } else {
        String::new()
    };
    host::store(STATE_OPTION, text);
}

fn put_dns_back(backend: &mut dyn Backend, before: &dns::Before) -> Result<(), String> {
    match backend.adapters() {
        Some(adapters) => dns::put_back(adapters, before),
        None => Ok(()),
    }
}

/// Called while APPLY_LOCK is held. Whether the disk has them
#[cfg(any(windows, target_os = "macos"))]
pub fn save_dns(before: &dns::Before) -> bool {
    let saved = Saved {
        dns: Some(before.clone()),
        ..load_saved()
    };
    host::store_for_sure(STATE_OPTION, serde_json::to_string(&saved).unwrap_or_default())
}

/// Tries again to take away what could not be taken away before, by a new list
/// or by [`remove_all_with`]: the server sends its list only when that changes,
/// and a former server sends none. The computer's own DNS servers are
/// put back here too, also after the app ended before that; without them it may
/// never reach the server.
pub fn retry_removals() {
    {
        let mut tried = REMOVALS_TRIED.lock().unwrap_or_else(|err| err.into_inner());
        if !retry_due(&mut tried, Instant::now()) {
            return;
        }
    }
    if !load_saved().has_pending() || !host::is_elevated() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("fleet-removals".to_owned())
        .spawn(move || {
            let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
            retry_with(&mut *platform_backend());
        });
    if let Err(err) = spawned {
        log::error!("fleet removals thread did not start: {err}");
    }
}

/// Called while APPLY_LOCK is held. What fails again stays on record.
fn retry_with(backend: &mut dyn Backend) {
    let mut saved = load_saved();
    match restore_pending_dns(&mut saved, backend) {
        Ok(false) => {}
        Ok(true) => store_saved(&saved),
        Err(err) => log::error!("The computer's DNS servers are not back yet: {err}"),
    }
    if remove_pending(&mut saved, backend) {
        store_saved(&saved);
    }
}

/// Whether it is time for the next try, which then counts as made
fn retry_due(tried: &mut Option<Instant>, now: Instant) -> bool {
    if tried.map_or(false, |at| now.duration_since(at) < REMOVAL_RETRY) {
        return false;
    }
    *tried = Some(now);
    true
}

/// Tries the failed removals again and forgets those that worked. Whether
/// there were any.
fn remove_pending(saved: &mut Saved, backend: &mut dyn Backend) -> bool {
    let mut done = Vec::new();
    // One reset for all dns items
    let mut dns = None;
    for applied in saved.pending_removals() {
        let outcome = if applied.kind == Kind::Dns.name() {
            dns.get_or_insert_with(|| backend.reset_dns(&applied.handle))
                .clone()
        } else {
            backend.remove(&applied)
        };
        match outcome {
            Ok(()) => {
                log::info!("fleet {} {} is removed now", applied.kind, applied.id);
                done.push(applied);
            }
            Err(err) => log::error!(
                "fleet {} {} is not removed yet: {err}",
                applied.kind,
                applied.id
            ),
        }
    }
    saved.applied.retain(|applied| !done.contains(applied));
    !done.is_empty()
}

// Check again under APPLY_LOCK. A new DNS resource may have arrived
// between the timer tick and the worker getting the lock.
fn restore_pending_dns(saved: &mut Saved, backend: &mut dyn Backend) -> Result<bool, String> {
    let Some(before) = saved.dns.as_ref().filter(|_| saved.dns_pending()) else {
        return Ok(false);
    };
    put_dns_back(backend, before)?;
    saved.dns = None;
    Ok(true)
}

/// The answer of a process that may not set up the list `args`.
pub(super) fn not_elevated(args: &Value) -> Value {
    let revision = args.get("revision").cloned().unwrap_or(Value::Null);
    json!({"revision": revision, "items": [], "code": "not_elevated"})
}

/// The revision of the list of `server` this computer has on record, empty
/// without one, as after an uninstall that kept the settings. Doesn't wait for
/// a list that is being set up: the server knows that one is on its way.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn revision(server: &Server) -> String {
    revision_of(load_saved(), server)
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn revision_of(saved: Saved, server: &Server) -> String {
    if server.may_be(&Server(saved.server)) { saved.revision } else { String::new() }
}

/// fleet.resources of `server` on this computer. `seq` is the list's arrival
/// number from [`super::accept`].
pub fn apply(seq: u64, server: &Server, args: &Value) -> (String, Value) {
    let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    if !host::is_elevated() {
        return ("permission_denied".to_owned(), not_elevated(args));
    }
    let began = *UNINSTALL_BEGAN
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if is_uninstalling(began, Instant::now()) {
        // Should the app stay after all, the server sends a deferred list again
        let revision = args.get("revision").cloned().unwrap_or(Value::Null);
        return (
            "deferred".to_owned(),
            json!({"revision": revision, "items": [], "code": "uninstalling"}),
        );
    }
    // Several lists can reach the client at once, each on its own thread. The
    // list that arrived last wins; one that takes the lock late is not applied
    // over it. The server ignores the stale answer, so it only has to report
    // the state that is really in place.
    let mut last = LAST_APPLIED.lock().unwrap_or_else(|err| err.into_inner());
    if superseded(&mut last, seq) {
        let saved = load_saved();
        return ("ok".to_owned(), json!({"revision": saved.revision, "items": []}));
    }
    drop(last);
    let saved = load_saved();
    let mut backend = platform_backend();
    let (mut next, status, result) = reconcile(args, &saved, &mut *backend);
    next.server = server.0.clone();
    store_saved(&next);
    (status, result)
}

/// A record from before the server was noted is of the one the computer is on
/// when the client starts.
pub(super) fn mark_server(server: &Server) {
    let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let mut saved = load_saved();
    if saved.mark(server) {
        store_saved(&saved);
    }
}

/// Whether the server the resources are of has been a `former` one for
/// [`GONE_FOR`]. The time then starts again, for a removal that didn't start.
fn gone_for_good(since: &mut Option<Instant>, former: bool, now: Instant) -> bool {
    if !former {
        *since = None;
        return false;
    }
    if now.duration_since(*since.get_or_insert(now)) < GONE_FOR {
        return false;
    }
    *since = Some(now);
    true
}

/// Called every few seconds by the process that applies the resources, with
/// the server the computer is on now. A new server that has none for it sends
/// no list, and without a server nobody sends one, so what the former one set
/// up is taken away here.
pub fn leave_former_server(now: Option<Server>) {
    let former = load_saved().is_of_former(now.as_ref());
    let due = {
        let mut since = FORMER_SINCE.lock().unwrap_or_else(|err| err.into_inner());
        gone_for_good(&mut since, former, Instant::now())
    };
    if !due || !host::is_elevated() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("fleet-leave".to_owned())
        .spawn(move || {
            let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
            // The new server's list may have come meanwhile
            if load_saved().is_of_former(now.as_ref()) {
                log::info!("The computer left the server that set up its resources");
                let api = now.map(|_| crate::hbbs_http::resource_policy::api_base());
                let _ = remove_for_good(&mut *platform_backend(), api.as_deref());
            }
        });
    if let Err(err) = spawned {
        log::error!("fleet leave thread did not start: {err}");
    }
}

/// Takes everything away for an uninstall, as an empty list from the console
/// does. Whether there was anything, or what couldn't be removed.
pub fn remove_all() -> Result<bool, String> {
    let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    if !host::is_elevated() {
        return Err("only the NeoDesk service can remove them".to_owned());
    }
    *UNINSTALL_BEGAN
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = Some(Instant::now());
    remove_for_good(&mut *platform_backend(), None)
}

fn is_uninstalling(began: Option<Instant>, now: Instant) -> bool {
    began.map_or(false, |at| now.duration_since(at) < UNINSTALLING_FOR)
}

/// Called while APPLY_LOCK is held. Takes everything away and forgets the
/// device token with it: the server sends its list again to a device that
/// asks for a new one, and else takes it for set up when the computer comes
/// back with its settings. The token of the server at `api`, which the
/// computer is on now, stays.
fn remove_for_good(backend: &mut dyn Backend, api: Option<&str>) -> Result<bool, String> {
    let removed = remove_all_with(backend);
    let is_of_now = api.map_or(false, |api| enrollment::StoredToken::load().api == api);
    if removed != Ok(false) && !is_of_now {
        enrollment::clear_token();
    }
    removed
}

/// Called while APPLY_LOCK is held. What fails stays on record as a failed
/// removal, which retry_removals tries again.
fn remove_all_with(backend: &mut dyn Backend) -> Result<bool, String> {
    let saved = load_saved();
    if !saved.has_any() {
        return Ok(false);
    }
    let (next, _, result) = reconcile(&json!({"resources": []}), &saved, backend);
    store_saved(&next);
    let failed: Vec<String> = result["removed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["status"] == "error")
        .map(|item| format!("{}: {}", item["id"], item["message"].as_str().unwrap_or("")))
        .collect();
    if failed.is_empty() {
        log::info!("The resources set up from the console are removed");
        return Ok(true);
    }
    let failed = failed.join("; ");
    log::error!("Resources set up from the console stay on this computer: {failed}");
    Err(failed)
}

/// True when a resources list with arrival number `seq` reached apply() after
/// a later one, so it must not be applied over it. When it arrived last, its
/// number becomes the one to beat.
fn superseded(last: &mut u64, seq: u64) -> bool {
    if seq <= *last {
        return true;
    }
    *last = seq;
    false
}

fn platform_backend() -> Box<dyn Backend> {
    #[cfg(windows)]
    {
        Box::new(windows_backend::Windows(dns::System))
    }
    #[cfg(not(windows))]
    {
        Box::new(unix_backend::Unix::default())
    }
}

#[cfg(windows)]
mod windows_backend {
    use super::*;
    use crate::fleet::win;

    pub struct Windows(pub dns::System);

    fn q(value: &str) -> String {
        host::ps_quote(value)
    }

    /// A printer at a host name or IP address gets a TCP/IP port of its own
    fn port_name(address: &str) -> String {
        format!("NeoDesk_{address}")
    }

    /// Removes the printer of exactly this name (-Name takes a pattern)
    fn remove_printer(name: &str) -> String {
        format!(
            "Get-Printer -ErrorAction Stop | Where-Object {{ $_.Name -eq {name} }} | Remove-Printer -ErrorAction Stop",
            name = q(name)
        )
    }

    /// Removes a printer's TCP/IP port, unless another printer uses it: two at
    /// one address share it. Through WMI, as Remove-PrinterPort can fail until
    /// the print spooler starts again. A printer that goes can hold its port
    /// for a moment.
    fn remove_port(port: &str) -> String {
        format!(
            r#"$port = {port}; $why = ''
for ($try = 0; -not (Get-Printer -ErrorAction Stop | Where-Object {{ $_.PortName -eq $port }}); $try++) {{
    $found = Get-CimInstance -ClassName Win32_TCPIPPrinterPort -ErrorAction Stop | Where-Object {{ $_.Name -eq $port }}
    if (-not $found) {{ break }}
    if ($try -ge 10) {{ throw "Windows did not remove the printer port ${{port}}. $why" }}
    if ($try) {{ Start-Sleep -Milliseconds 500 }}
    try {{ $found | Remove-CimInstance -ErrorAction Stop }} catch {{ $why = $_.Exception.Message }}
}}"#,
            port = q(port)
        )
    }

    /// Connects the printer for every user (`/ga`) or takes that back (`/gd`),
    /// each effective at their next sign-in. rundll32 passes no failure of
    /// printui on, so the script looks at the connections in the registry.
    fn printer_for_everyone(option: &str, path: &str) -> String {
        let (wrong, message) = if option == "/ga" {
            ("-not $found", "Windows did not add the printer connection.")
        } else {
            ("$found", "Windows did not remove the printer connection.")
        };
        format!(
            r#"$path = {path}
Start-Process -FilePath rundll32.exe -ArgumentList ('printui.dll,PrintUIEntry {option} /q /n"' + $path + '"') -Wait -ErrorAction Stop
$found = Get-ChildItem 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Print\Connections' -ErrorAction SilentlyContinue | Where-Object {{ $_.GetValue('Printer') -eq $path }}
if ({wrong}) {{ throw '{message}' }}"#,
            path = q(path)
        )
    }

    impl Backend for Windows {
        fn add(
            &mut self,
            resource: &Resource,
            previous: Option<&Applied>,
        ) -> Result<String, ItemError> {
            let failed = ItemError::Failed;
            match resource.kind {
                Kind::Printer => {
                    if let Some(path) = unc_path(&resource.address) {
                        // For every user at logon, and right away for the
                        // one signed in
                        win::ps(&printer_for_everyone("/ga", &path)).map_err(failed)?;
                        let now = win::ps_as_user(&format!(
                            "Add-Printer -ConnectionName {p} -ErrorAction Stop",
                            p = q(&path)
                        ));
                        if let Err(message) = now {
                            hbb_common::log::info!(
                                "printer connection for the signed-in user: {message}"
                            );
                        }
                        Ok(format!("unc:{path}"))
                    } else {
                        let address = host_name(&resource.address).unwrap_or_default();
                        let name = if resource.name.is_empty() {
                            address.clone()
                        } else {
                            resource.name.clone()
                        };
                        win::ps(&format!(
                            r#"$ErrorActionPreference = 'Stop'
$port = {port}; $name = {name}; $address = {address}
if (-not (Get-PrinterPort -Name $port -ErrorAction SilentlyContinue)) {{ Add-PrinterPort -Name $port -PrinterHostAddress $address }}
$drivers = 'Microsoft IPP Class Driver', 'Microsoft PCL6 Class Driver', 'Microsoft PS Class Driver', 'Generic / Text Only'
$driver = $drivers | Where-Object {{ Get-PrinterDriver -Name $_ -ErrorAction SilentlyContinue }} | Select-Object -First 1
if (-not $driver) {{ Add-PrinterDriver -Name 'Microsoft IPP Class Driver'; $driver = 'Microsoft IPP Class Driver' }}
$printer = Get-Printer -ErrorAction SilentlyContinue | Where-Object {{ $_.Name -eq $name }}
if ($printer) {{ $printer | Set-Printer -PortName $port }} else {{ Add-Printer -Name $name -PortName $port -DriverName $driver }}
"#,
                            port = q(&port_name(&address)),
                            name = q(&name),
                            address = q(&address)
                        ))
                        .map_err(failed)?;
                        Ok(format!("tcp:{name}"))
                    }
                }
                Kind::NetworkDrive => {
                    let path = unc_path(&resource.address).unwrap_or_default();
                    let wanted = drive_letter(&resource.name)
                        .or_else(|| previous.and_then(|p| drive_letter(&p.handle)))
                        .map(|letter| format!("{letter}:"))
                        .unwrap_or_default();
                    let label = if drive_letter(&resource.name).is_some() {
                        String::new()
                    } else {
                        resource.name.clone()
                    };
                    let output = win::ps_as_user(&format!(
                        r#"$ErrorActionPreference = 'Stop'
$path = {path}; $letter = {letter}; $label = {label}
$used = @([System.IO.DriveInfo]::GetDrives() | ForEach-Object {{ $_.Name.Substring(0, 2).ToUpper() }})
$mapped = @(Get-CimInstance -ClassName Win32_MappedLogicalDisk -ErrorAction SilentlyContinue | Where-Object {{ $_.ProviderName -eq $path }} | ForEach-Object {{ $_.DeviceID.ToUpper() }})
if (-not $letter) {{
    if ($mapped.Count -gt 0) {{ $letter = $mapped[0] }}
    else {{ $letter = 'ZYXWVUTSRQPONMLKJIHGFED'.ToCharArray() | ForEach-Object {{ "$($_):" }} | Where-Object {{ $used -notcontains $_ }} | Select-Object -First 1 }}
    if (-not $letter) {{ throw 'No free drive letter.' }}
}}
$local = Get-CimInstance -ClassName Win32_LogicalDisk -Filter "DeviceID='$letter'" -ErrorAction SilentlyContinue
if ($local -and $local.DriveType -ne 4) {{ throw "$letter is a local drive." }}
& cmd.exe /c "net use $letter /delete /y >nul 2>&1"
$out = & net.exe use $letter $path /persistent:yes 2>&1
if ($LASTEXITCODE -ne 0) {{ throw ($out | Out-String) }}
if ($label) {{ try {{ (New-Object -ComObject Shell.Application).NameSpace("$letter\").Self.Name = $label }} catch {{}} }}
Write-Output "LETTER=$letter"
"#,
                        path = q(&path),
                        letter = q(&wanted),
                        label = q(&label)
                    ))
                    .map_err(failed)?;
                    output
                        .lines()
                        .rev()
                        .find_map(|line| line.trim().strip_prefix("LETTER="))
                        .map(|letter| letter.trim().to_owned())
                        .ok_or_else(|| {
                            ItemError::Failed(format!(
                                "The drive was mapped, but its letter is unknown: {output}"
                            ))
                        })
                }
                Kind::Vpn => {
                    win::ps(&format!(
                        r#"$ErrorActionPreference = 'Stop'
$name = {name}; $server = {server}
if (Get-VpnConnection -AllUserConnection -Name $name -ErrorAction SilentlyContinue) {{
    Set-VpnConnection -AllUserConnection -Name $name -ServerAddress $server -Force
}} else {{
    Add-VpnConnection -AllUserConnection -Name $name -ServerAddress $server -TunnelType Automatic -Force
}}
"#,
                        name = q(&resource.name),
                        server = q(&host_name(&resource.address).unwrap_or_default())
                    ))
                    .map_err(failed)?;
                    Ok(resource.name.clone())
                }
                Kind::Proxy => {
                    let (host, port) = proxy_endpoint(&resource.address).map_err(failed)?;
                    let server = if host.contains(':') {
                        format!("[{host}]:{port}")
                    } else {
                        format!("{host}:{port}")
                    };
                    win::ps(&format!(
                        r#"$ErrorActionPreference = 'Stop'
$server = {server}
$out = & netsh.exe winhttp set proxy proxy-server="$server" bypass-list="<local>" 2>&1
if ($LASTEXITCODE -ne 0) {{ throw ($out | Out-String) }}
Get-ChildItem Registry::HKEY_USERS | Where-Object {{ $_.PSChildName -match '^S-1-5-21-[\d-]+$' }} | ForEach-Object {{
    $key = "Registry::HKEY_USERS\$($_.PSChildName)\Software\Microsoft\Windows\CurrentVersion\Internet Settings"
    if (-not (Test-Path $key)) {{ New-Item -Path $key -Force | Out-Null }}
    Set-ItemProperty -Path $key -Name ProxyEnable -Value 1 -Type DWord
    Set-ItemProperty -Path $key -Name ProxyServer -Value $server -Type String
    Set-ItemProperty -Path $key -Name ProxyOverride -Value '<local>' -Type String
}}
"#,
                        server = q(&server)
                    ))
                    .map_err(failed)?;
                    Ok(server)
                }
                Kind::Dns => Err(ItemError::Failed("DNS goes through set_dns.".to_owned())),
            }
        }

        fn remove(&mut self, applied: &Applied) -> Result<(), String> {
            match Kind::parse(&applied.kind) {
                Some(Kind::Printer) => {
                    if let Some(path) = applied.handle.strip_prefix("unc:") {
                        // Without a path there is nothing to remove
                        let Some(path) = unc_path(path) else {
                            return Ok(());
                        };
                        win::ps(&printer_for_everyone("/gd", &path))?;
                        if let Err(message) = win::ps_as_user(&remove_printer(&path)) {
                            hbb_common::log::info!(
                                "printer removal for the signed-in user: {message}"
                            );
                        }
                        Ok(())
                    } else {
                        let name = applied.handle.strip_prefix("tcp:").unwrap_or(&applied.name);
                        let address = host_name(&applied.address).unwrap_or_default();
                        win::ps(&format!(
                            "{}\n{}",
                            remove_printer(name),
                            remove_port(&port_name(&address))
                        ))
                        .map(|_| ())
                    }
                }
                Some(Kind::NetworkDrive) => {
                    let Some(letter) = drive_letter(&applied.handle) else {
                        return Ok(());
                    };
                    win::ps_as_user(&format!(
                        "$out = & net.exe use {l} /delete /y 2>&1\nif ($LASTEXITCODE -ne 0 -and ($out | Out-String) -notmatch '2250') {{ throw ($out | Out-String) }}",
                        l = q(&format!("{letter}:"))
                    ))
                    .map(|_| ())
                }
                Some(Kind::Vpn) => win::ps(&format!(
                    "if (Get-VpnConnection -AllUserConnection -Name {n} -ErrorAction SilentlyContinue) {{ Remove-VpnConnection -AllUserConnection -Name {n} -Force -ErrorAction Stop }}",
                    n = q(&applied.handle)
                ))
                .map(|_| ()),
                Some(Kind::Proxy) => win::ps(
                    r#"$ErrorActionPreference = 'Stop'
& netsh.exe winhttp reset proxy | Out-Null
Get-ChildItem Registry::HKEY_USERS | Where-Object { $_.PSChildName -match '^S-1-5-21-[\d-]+$' } | ForEach-Object {
    $key = "Registry::HKEY_USERS\$($_.PSChildName)\Software\Microsoft\Windows\CurrentVersion\Internet Settings"
    if (Test-Path $key) {
        Set-ItemProperty -Path $key -Name ProxyEnable -Value 0 -Type DWord
        Remove-ItemProperty -Path $key -Name ProxyServer -ErrorAction SilentlyContinue
    }
}
"#,
                )
                .map(|_| ()),
                Some(Kind::Dns) | None => Ok(()),
            }
        }

        fn set_dns(&mut self, servers: &[IpAddr]) -> Result<String, ItemError> {
            let list = servers
                .iter()
                .map(|server| q(&server.to_string()))
                .collect::<Vec<_>>()
                .join(",");
            win::ps(&format!(
                r#"$ErrorActionPreference = 'Stop'
$adapters = @(Get-NetAdapter | Where-Object {{ $_.Status -eq 'Up' }})
if ($adapters.Count -eq 0) {{ throw 'No network adapter is up.' }}
foreach ($a in $adapters) {{ Set-DnsClientServerAddress -InterfaceIndex $a.ifIndex -ServerAddresses @({list}) }}
Clear-DnsClientCache
"#
            ))
            .map_err(ItemError::Failed)?;
            Ok("adapters".to_owned())
        }

        fn reset_dns(&mut self, _handle: &str) -> Result<(), String> {
            win::ps(
                "$ErrorActionPreference = 'Stop'\nGet-NetAdapter | Where-Object { $_.Status -eq 'Up' } | ForEach-Object { Set-DnsClientServerAddress -InterfaceIndex $_.ifIndex -ResetServerAddresses }\nClear-DnsClientCache",
            )
            .map(|_| ())
        }

        fn adapters(&mut self) -> Option<&mut dyn dns::Adapters> {
            Some(&mut self.0)
        }
    }
}

#[cfg(not(windows))]
mod unix_backend {
    use super::*;
    use crate::fleet::process;
    use std::time::Duration;

    #[derive(Default)]
    pub struct Unix {
        #[cfg(target_os = "macos")]
        adapters: dns::System,
    }

    fn sh(script: &str) -> Result<String, String> {
        process::quick("/bin/sh", &["-c", script], Duration::from_secs(120))
    }

    #[cfg(target_os = "linux")]
    const RESOLVED_DROP_IN: &str = "/etc/systemd/resolved.conf.d/neodesk-fleet.conf";
    #[cfg(target_os = "linux")]
    const RESOLV_BACKUP: &str = "/etc/resolv.conf.neodesk-backup";
    #[cfg(target_os = "linux")]
    const PROFILE_PROXY: &str = "/etc/profile.d/neodesk-proxy.sh";
    #[cfg(target_os = "linux")]
    const APT_PROXY: &str = "/etc/apt/apt.conf.d/95neodesk-proxy";

    #[cfg(target_os = "macos")]
    const SERVICES: &str = r#"networksetup -listallnetworkservices | tail -n +2 | grep -v '^\*'"#;

    impl Backend for Unix {
        fn add(
            &mut self,
            resource: &Resource,
            _previous: Option<&Applied>,
        ) -> Result<String, ItemError> {
            match resource.kind {
                Kind::Proxy => {
                    let (host, port) =
                        proxy_endpoint(&resource.address).map_err(ItemError::Failed)?;
                    set_proxy(&host, port).map_err(ItemError::Failed)
                }
                Kind::Printer | Kind::NetworkDrive | Kind::Vpn => {
                    Err(ItemError::Unsupported(format!(
                        "{} resources are set up on Windows only.",
                        resource.kind.name()
                    )))
                }
                Kind::Dns => Err(ItemError::Failed("DNS goes through set_dns.".to_owned())),
            }
        }

        fn remove(&mut self, applied: &Applied) -> Result<(), String> {
            match Kind::parse(&applied.kind) {
                Some(Kind::Proxy) => reset_proxy(),
                _ => Ok(()),
            }
        }

        fn set_dns(&mut self, servers: &[IpAddr]) -> Result<String, ItemError> {
            let list = servers
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            set_dns(&list)
        }

        fn reset_dns(&mut self, handle: &str) -> Result<(), String> {
            reset_dns(handle)
        }

        #[cfg(target_os = "macos")]
        fn adapters(&mut self) -> Option<&mut dyn dns::Adapters> {
            Some(&mut self.adapters)
        }
    }

    #[cfg(target_os = "linux")]
    fn set_dns(list: &str) -> Result<String, ItemError> {
        if std::path::Path::new("/run/systemd/resolve").is_dir() {
            let contents = format!(
                "# Set by NeoDesk fleet resources; removed when the server drops them\n[Resolve]\nDNS={list}\nDomains=~.\n"
            );
            std::fs::create_dir_all("/etc/systemd/resolved.conf.d")
                .and_then(|_| std::fs::write(RESOLVED_DROP_IN, contents))
                .map_err(|err| ItemError::Failed(format!("{RESOLVED_DROP_IN}: {err}")))?;
            sh("systemctl restart systemd-resolved").map_err(ItemError::Failed)?;
            return Ok("resolved".to_owned());
        }
        let resolv = std::path::Path::new("/etc/resolv.conf");
        let is_link = std::fs::symlink_metadata(resolv)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false);
        if is_link {
            return Err(ItemError::Unsupported(
                "/etc/resolv.conf is managed by another service the client does not know."
                    .to_owned(),
            ));
        }
        if !std::path::Path::new(RESOLV_BACKUP).exists() {
            std::fs::copy(resolv, RESOLV_BACKUP).map_err(|err| {
                // Half a copy must never be put back
                let _ = std::fs::remove_file(RESOLV_BACKUP);
                ItemError::Failed(format!("{RESOLV_BACKUP}: {err}"))
            })?;
        }
        let contents = list
            .split(' ')
            .map(|server| format!("nameserver {server}\n"))
            .collect::<String>();
        std::fs::write(
            resolv,
            format!("# Set by NeoDesk fleet resources\n{contents}"),
        )
        .map_err(|err| ItemError::Failed(format!("/etc/resolv.conf: {err}")))?;
        Ok("resolv.conf".to_owned())
    }

    #[cfg(target_os = "linux")]
    fn reset_dns(_handle: &str) -> Result<(), String> {
        if std::path::Path::new(RESOLVED_DROP_IN).exists() {
            std::fs::remove_file(RESOLVED_DROP_IN)
                .map_err(|err| format!("{RESOLVED_DROP_IN}: {err}"))?;
            sh("systemctl restart systemd-resolved")?;
        }
        if std::path::Path::new(RESOLV_BACKUP).exists() {
            std::fs::copy(RESOLV_BACKUP, "/etc/resolv.conf")
                .map_err(|err| format!("/etc/resolv.conf: {err}"))?;
            let _ = std::fs::remove_file(RESOLV_BACKUP);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn set_proxy(host: &str, port: u16) -> Result<String, String> {
        let url = if host.contains(':') {
            format!("http://[{host}]:{port}")
        } else {
            format!("http://{host}:{port}")
        };
        let profile = format!(
            "# Set by NeoDesk fleet resources\nexport http_proxy={url} https_proxy={url} HTTP_PROXY={url} HTTPS_PROXY={url}\nexport no_proxy=localhost,127.0.0.1,::1 NO_PROXY=localhost,127.0.0.1,::1\n"
        );
        std::fs::write(PROFILE_PROXY, profile).map_err(|err| format!("{PROFILE_PROXY}: {err}"))?;
        if std::path::Path::new("/etc/apt/apt.conf.d").is_dir() {
            let apt =
                format!("Acquire::http::Proxy \"{url}\";\nAcquire::https::Proxy \"{url}\";\n");
            std::fs::write(APT_PROXY, apt).map_err(|err| format!("{APT_PROXY}: {err}"))?;
        }
        Ok(url)
    }

    #[cfg(target_os = "linux")]
    fn reset_proxy() -> Result<(), String> {
        for file in [PROFILE_PROXY, APT_PROXY] {
            if std::path::Path::new(file).exists() {
                std::fs::remove_file(file).map_err(|err| format!("{file}: {err}"))?;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn set_dns(list: &str) -> Result<String, ItemError> {
        let servers = list
            .split(' ')
            .map(host::sh_quote)
            .collect::<Vec<_>>()
            .join(" ");
        sh(&format!(
            "{SERVICES} | while IFS= read -r svc; do networksetup -setdnsservers \"$svc\" {servers} || exit 1; done"
        ))
        .map_err(ItemError::Failed)?;
        Ok("networksetup".to_owned())
    }

    #[cfg(target_os = "macos")]
    fn reset_dns(_handle: &str) -> Result<(), String> {
        sh(&format!(
            "{SERVICES} | while IFS= read -r svc; do networksetup -setdnsservers \"$svc\" Empty; done"
        ))
        .map(|_| ())
    }

    #[cfg(target_os = "macos")]
    fn set_proxy(host: &str, port: u16) -> Result<String, String> {
        let host_q = host::sh_quote(host);
        sh(&format!(
            "{SERVICES} | while IFS= read -r svc; do networksetup -setwebproxy \"$svc\" {host_q} {port} && networksetup -setsecurewebproxy \"$svc\" {host_q} {port} || exit 1; done"
        ))?;
        Ok(format!("{host}:{port}"))
    }

    #[cfg(target_os = "macos")]
    fn reset_proxy() -> Result<(), String> {
        sh(&format!(
            "{SERVICES} | while IFS= read -r svc; do networksetup -setwebproxystate \"$svc\" off; networksetup -setsecurewebproxystate \"$svc\" off; done"
        ))
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_resources_list_is_not_applied_over_a_newer_one() {
        let mut last = 0;
        // The list that arrived first is applied.
        assert!(!superseded(&mut last, 1));
        // One that arrived later is applied and becomes the one to beat.
        assert!(!superseded(&mut last, 2));
        // The first, taking the lock late, is skipped; a repeat is too.
        assert!(superseded(&mut last, 1));
        assert!(superseded(&mut last, 2));
        // A later arrival is applied again.
        assert!(!superseded(&mut last, 3));
    }

    #[test]
    fn a_lower_command_id_that_arrives_later_is_applied() {
        // accept() hands out arrival numbers in call order, whatever the
        // server's command ids, which go back after a backup restore. So a
        // list with a lower command id that arrives later still wins.
        let first = super::super::next_resource_seq(); // e.g. command id 226
        let later = super::super::next_resource_seq(); // e.g. command id 225
        assert!(later > first);
        let mut last = 0;
        assert!(!superseded(&mut last, first));
        assert!(!superseded(&mut last, later));
    }

    /// The server sends the list again when this isn't the one it sent, so a
    /// record that is gone, or another server's, counts as none.
    #[test]
    fn the_revision_on_record_is_of_this_server() {
        let (here, other) = (Server::of("here"), Server::of("other"));
        let mut saved = Saved { revision: "r1".to_owned(), server: here.0.clone(), ..Default::default() };
        assert_eq!(revision_of(saved.clone(), &here), "r1");
        assert_eq!(revision_of(saved.clone(), &other), "");
        // Noted before the record named the server
        saved.server.clear();
        assert_eq!(revision_of(saved, &here), "r1");
        assert_eq!(revision_of(Saved::default(), &here), "");
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        fail_add: Vec<i64>,
        fail_remove: Vec<i64>,
        unsupported: Vec<Kind>,
        dns_fails: bool,
        reset_fails: bool,
        adapters: Option<Machine>,
    }

    /// Adapters with fixed servers, as dns.rs sees them
    #[derive(Default)]
    struct Machine {
        slots: Vec<(dns::Slot, bool)>,
        /// Their servers can't be changed
        broken: Vec<&'static str>,
        /// Changes are stored and don't take effect
        stuck: bool,
        in_use: Vec<(dns::Slot, bool)>,
        fixed_address: Vec<&'static str>,
        disk: Option<dns::Before>,
        disk_full: bool,
    }

    impl dns::Adapters for Machine {
        fn read(&mut self) -> Result<Vec<(dns::Slot, bool)>, String> {
            Ok(self.slots.clone())
        }

        fn write(&mut self, slots: &[dns::Slot]) -> Result<(), String> {
            assert!(self.disk.is_some(), "changed before anything was saved");
            for slot in slots.iter().filter(|slot| !self.broken.contains(&slot.id.as_str())) {
                self.slots.iter_mut().find(|(s, _)| s.id == slot.id).unwrap().0 = slot.clone();
            }
            let broken = slots.iter().any(|slot| self.broken.contains(&slot.id.as_str()));
            if broken || self.stuck {
                return Err("busy".into());
            }
            self.in_use = self.slots.clone();
            Ok(())
        }

        fn has_dhcp(&mut self, id: &str) -> bool {
            !self.fixed_address.contains(&id)
        }

        fn save(&mut self, before: &dns::Before) -> bool {
            if !self.disk_full {
                self.disk = Some(before.clone());
            }
            !self.disk_full
        }
    }

    const LAN4: &str = r"Tcpip\{lan}";
    const LAN6: &str = r"Tcpip6\{lan}";
    const WIFI: &str = r"Tcpip\{wifi}";

    fn slot(id: &str, servers: &[&str]) -> (dns::Slot, bool) {
        let servers = servers.iter().map(|s| s.to_string()).collect();
        (dns::Slot { id: id.to_owned(), servers }, true)
    }

    /// Fixed servers on one adapter, DHCP on the other
    fn machine() -> Fake {
        let slots = vec![
            slot(LAN4, &["10.0.0.1", "10.0.0.2"]),
            slot(LAN6, &["fe80::1%7"]),
            slot(WIFI, &[]),
        ];
        Fake { adapters: Some(Machine { slots, ..Default::default() }), ..Default::default() }
    }

    impl Fake {
        fn machine(&mut self) -> &mut Machine {
            self.adapters.as_mut().unwrap()
        }

        fn servers(&self, id: &str) -> String {
            let slots = &self.adapters.as_ref().unwrap().slots;
            slots.iter().find(|(slot, _)| slot.id == id).unwrap().0.servers.join(" ")
        }

        /// Applies a dns resource with these servers, or none, as after a
        /// restart of the app
        fn dns(&mut self, saved: &mut Saved, servers: &str) -> String {
            let list = match servers {
                "" => vec![],
                servers => vec![json!({"id": 3, "type": "dns", "name": "", "address": servers})],
            };
            let stored = serde_json::to_string(saved).unwrap();
            let (next, status, _) =
                reconcile(&args("r", list), &serde_json::from_str(&stored).unwrap(), self);
            *saved = next;
            status
        }
    }

    impl Backend for Fake {
        fn add(
            &mut self,
            resource: &Resource,
            previous: Option<&Applied>,
        ) -> Result<String, ItemError> {
            self.calls.push(format!("add {}", resource.id));
            if self.unsupported.contains(&resource.kind) {
                return Err(ItemError::Unsupported("not here".into()));
            }
            if self.fail_add.contains(&resource.id) {
                return Err(ItemError::Failed("broken".into()));
            }
            Ok(previous
                .map(|p| p.handle.clone())
                .unwrap_or_else(|| format!("h{}", resource.id)))
        }

        fn remove(&mut self, applied: &Applied) -> Result<(), String> {
            self.calls.push(format!("remove {}", applied.id));
            if self.fail_remove.contains(&applied.id) {
                return Err("busy".into());
            }
            Ok(())
        }

        fn set_dns(&mut self, servers: &[IpAddr]) -> Result<String, ItemError> {
            let list = servers
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
                .join(",");
            self.calls.push(format!("dns {list}"));
            if self.dns_fails {
                return Err(ItemError::Failed("no adapter".into()));
            }
            Ok("dns-handle".into())
        }

        fn reset_dns(&mut self, handle: &str) -> Result<(), String> {
            self.calls.push(format!("reset dns {handle}"));
            if self.reset_fails {
                return Err("busy".into());
            }
            Ok(())
        }

        fn adapters(&mut self) -> Option<&mut dyn dns::Adapters> {
            self.adapters.as_mut().map(|adapters| adapters as _)
        }
    }

    fn drive(id: i64, address: &str) -> Value {
        json!({"id": id, "type": "network_drive", "name": "Z:", "address": address})
    }

    fn args(revision: &str, resources: Vec<Value>) -> Value {
        json!({"revision": revision, "resources": resources})
    }

    fn ids(saved: &Saved) -> Vec<i64> {
        saved.applied.iter().map(|a| a.id).collect()
    }

    #[test]
    fn the_list_is_the_desired_state() {
        let mut fake = Fake::default();
        let first = args(
            "r1",
            vec![
                drive(1, "\\\\srv\\a"),
                drive(2, "\\\\srv\\b"),
                json!({"id": 3, "type": "dns", "name": "", "address": "10.0.0.53, 10.0.0.54"}),
                json!({"id": 4, "type": "dns", "name": "", "address": "10.0.0.54;1.1.1.1"}),
            ],
        );
        let (saved, status, result) = reconcile(&first, &Saved::default(), &mut fake);
        assert_eq!(status, "ok", "{result}");
        assert_eq!(saved.revision, "r1");
        assert_eq!(result["revision"], "r1");
        assert_eq!(ids(&saved), vec![3, 4, 1, 2]);
        assert_eq!(
            fake.calls,
            vec!["dns 10.0.0.53,10.0.0.54,1.1.1.1", "add 1", "add 2"]
        );
        assert_eq!(result["items"].as_array().unwrap().len(), 4);

        // Item 2 and the DNS servers are gone, item 1 changed its share
        let mut fake = Fake::default();
        let second = args("r2", vec![drive(1, "\\\\srv\\new")]);
        let (saved, status, result) = reconcile(&second, &saved, &mut fake);
        assert_eq!(status, "ok", "{result}");
        assert_eq!(saved.revision, "r2");
        assert_eq!(
            fake.calls,
            vec!["remove 1", "remove 2", "reset dns dns-handle", "add 1"]
        );
        assert_eq!(ids(&saved), vec![1]);
        assert_eq!(saved.applied[0].address, "\\\\srv\\new");

        // The same list again: set up again, nothing taken away
        let mut fake = Fake::default();
        let (again, _, _) = reconcile(&second, &saved, &mut fake);
        assert_eq!(fake.calls, vec!["add 1"]);
        assert_eq!(again, saved);

        // An empty list takes everything away
        let mut fake = Fake::default();
        let (empty, status, _) = reconcile(&args("r3", vec![]), &saved, &mut fake);
        assert_eq!(status, "ok");
        assert_eq!(fake.calls, vec!["remove 1"]);
        assert!(empty.applied.is_empty());
        assert_eq!(empty.revision, "r3");
    }

    #[test]
    fn the_whole_resource_list_is_applied_before_acknowledging_it() {
        let list = args(
            "full",
            (1..=201).map(|id| drive(id, r"\\srv\share")).collect(),
        );
        let mut fake = Fake::default();
        let (saved, status, result) = reconcile(&list, &Saved::default(), &mut fake);
        assert_eq!(status, "ok");
        assert_eq!(saved.applied.len(), 201);
        assert_eq!(result["items"][200]["id"], 201);
    }

    #[test]
    fn what_failed_or_is_unsupported_is_not_remembered_as_set_up() {
        let mut fake = Fake {
            fail_add: vec![2],
            unsupported: vec![Kind::Vpn],
            ..Default::default()
        };
        let list = args(
            "r1",
            vec![
                drive(1, "\\\\srv\\a"),
                drive(2, "\\\\srv\\b"),
                json!({"id": 5, "type": "vpn", "name": "Office", "address": "vpn.example.com"}),
                json!({"id": 6, "type": "teleporter", "name": "", "address": ""}),
                json!({"id": 7, "type": "dns", "name": "", "address": "not-an-ip"}),
            ],
        );
        let (saved, status, result) = reconcile(&list, &Saved::default(), &mut fake);
        assert_eq!(status, "error");
        assert_eq!(ids(&saved), vec![1]);
        let status_of = |id: i64| {
            result["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["id"] == id)
                .map(|item| item["status"].as_str().unwrap().to_owned())
        };
        assert_eq!(status_of(1).as_deref(), Some("ok"));
        assert_eq!(status_of(2).as_deref(), Some("error"));
        assert_eq!(status_of(5).as_deref(), Some("unsupported"));
        assert_eq!(status_of(6).as_deref(), Some("error"));
        assert_eq!(status_of(7).as_deref(), Some("error"));
        assert!(!fake.calls.iter().any(|call| call.starts_with("dns")));
    }

    /// An address with a character that has no place in it is refused by
    /// itself, and the rest of the list is set up.
    #[test]
    fn an_entry_that_is_no_path_leaves_the_others_alone() {
        let mut fake = Fake::default();
        let list = args(
            "r1",
            vec![
                drive(1, r"\\srv\home$"),
                drive(2, r#"\\srv\a\b" c"#),
                drive(3, r"\\srv\Büro 2"),
            ],
        );
        let (saved, _, result) = reconcile(&list, &Saved::default(), &mut fake);
        assert_eq!(ids(&saved), vec![1, 3]);
        assert_eq!(fake.calls, vec!["add 1", "add 3"]);
        let refused: Vec<_> = result["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["status"] == "error")
            .collect();
        assert_eq!(refused.len(), 1, "{result}");
        assert_eq!(refused[0]["id"], 2);
        assert!(
            refused[0]["message"]
                .as_str()
                .unwrap()
                .contains("without \""),
            "{result}"
        );
    }

    #[test]
    fn a_removal_that_fails_is_tried_again_next_time() {
        let saved = Saved {
            revision: "r1".into(),
            applied: vec![Applied {
                id: 9,
                kind: "printer".into(),
                name: "P".into(),
                address: "\\\\srv\\p".into(),
                handle: "unc:\\\\srv\\p".into(),
                removal_failed: false,
            }],
            ..Default::default()
        };
        let mut fake = Fake {
            fail_remove: vec![9],
            ..Default::default()
        };
        let (next, status, result) = reconcile(&args("r2", vec![]), &saved, &mut fake);
        assert_eq!(status, "error");
        assert_eq!(result["removed"][0]["status"], "error");
        assert_eq!(ids(&next), vec![9]);
        assert_eq!(next.revision, "r2");
        let mut fake = Fake::default();
        let (next, status, _) = reconcile(&args("r3", vec![]), &next, &mut fake);
        assert_eq!(status, "ok");
        assert_eq!(fake.calls, vec!["remove 9"]);
        assert!(next.applied.is_empty());
    }

    fn stored(saved: &Saved) -> Saved {
        serde_json::from_str(&serde_json::to_string(saved).unwrap()).unwrap()
    }

    #[test]
    fn a_failed_removal_is_retried_on_the_timer_without_a_new_list() {
        let mut fake = Fake::default();
        let list = args(
            "r1",
            vec![
                drive(1, r"\\srv\a"),
                json!({"id": 2, "type": "printer", "name": "P", "address": r"\\srv\p"}),
            ],
        );
        let (saved, _, _) = reconcile(&list, &Saved::default(), &mut fake);
        assert!(saved.pending_removals().is_empty());
        fake.fail_remove = vec![2];
        let list = args("r2", vec![drive(1, r"\\srv\a")]);
        let (saved, status, _) = reconcile(&list, &saved, &mut fake);
        assert_eq!(status, "error");
        let mut saved = stored(&saved);

        let (mut tried, start) = (None, Instant::now());
        let mut tick = |saved: &mut Saved, fake: &mut Fake, after: Duration| {
            fake.calls.clear();
            retry_due(&mut tried, start + after) && remove_pending(saved, fake)
        };
        // Still fails: it stays on record
        assert!(!tick(&mut saved, &mut fake, Duration::ZERO));
        assert_eq!(fake.calls, vec!["remove 2"]);
        assert_eq!(saved.pending_removals().len(), 1);
        fake.fail_remove.clear();
        // Too early
        assert!(!tick(&mut saved, &mut fake, REMOVAL_RETRY / 2));
        assert!(fake.calls.is_empty());
        // It works, and what the list has stays
        assert!(tick(&mut saved, &mut fake, REMOVAL_RETRY));
        assert_eq!(fake.calls, vec!["remove 2"]);
        assert_eq!(ids(&saved), vec![1]);
        assert_eq!(saved.revision, "r2");
        // Nothing is left to do
        assert!(!tick(&mut saved, &mut fake, REMOVAL_RETRY * 2));
        assert!(fake.calls.is_empty());
    }

    #[test]
    fn a_retry_leaves_alone_what_a_listed_resource_uses_now() {
        let proxy = |address: &str| {
            args(
                "r",
                vec![json!({"id": 1, "type": "proxy", "name": "", "address": address})],
            )
        };
        let mut fake = Fake::default();
        let (saved, _, _) = reconcile(&proxy("old:3128"), &Saved::default(), &mut fake);
        fake.fail_remove = vec![1];
        let (mut saved, _, _) = reconcile(&proxy("new:3128"), &saved, &mut fake);
        assert_eq!(ids(&saved), vec![1, 1]);
        // Removing the old proxy now would switch the new one off
        let mut fake = Fake::default();
        assert!(!remove_pending(&mut saved, &mut fake));
        assert!(fake.calls.is_empty());

        let mut drives = Saved::default();
        for (id, handle, removal_failed) in [(1, "Z:", true), (2, "z:", false), (3, "Y:", true)] {
            drives.applied.push(Applied {
                id,
                kind: "network_drive".into(),
                handle: handle.into(),
                removal_failed,
                ..Default::default()
            });
        }
        assert!(remove_pending(&mut drives, &mut fake));
        assert_eq!(fake.calls, vec!["remove 3"]);
        assert_eq!(ids(&drives), vec![1, 2]);
    }

    #[test]
    fn a_resource_that_is_listed_again_is_no_failed_removal_any_more() {
        let list = args("r1", vec![drive(1, r"\\srv\a")]);
        let mut fake = Fake::default();
        let (saved, _, _) = reconcile(&list, &Saved::default(), &mut fake);
        fake.fail_remove = vec![1];
        let (saved, _, _) = reconcile(&args("r2", vec![]), &saved, &mut fake);
        assert_eq!(saved.pending_removals().len(), 1);
        // Also when setting it up again fails: it may still be there
        fake.fail_add = vec![1];
        let (saved, _, _) = reconcile(&list, &saved, &mut fake);
        assert_eq!(ids(&saved), vec![1]);
        assert!(saved.pending_removals().is_empty());
    }

    #[test]
    fn a_failed_dns_reset_is_retried_once_for_all_dns_items() {
        let dns = |id: i64| json!({"id": id, "type": "dns", "name": "", "address": "1.1.1.1"});
        let mut fake = Fake::default();
        let list = args("r1", vec![dns(3), dns(4)]);
        let (saved, _, _) = reconcile(&list, &Saved::default(), &mut fake);
        fake.reset_fails = true;
        let (saved, status, _) = reconcile(&args("r2", vec![]), &saved, &mut fake);
        assert_eq!(status, "error");
        let mut saved = stored(&saved);
        assert_eq!(saved.pending_removals().len(), 2);
        let mut fake = Fake::default();
        assert!(remove_pending(&mut saved, &mut fake));
        assert_eq!(fake.calls, vec!["reset dns dns-handle"]);
        assert!(saved.applied.is_empty());
    }

    #[test]
    fn a_drive_keeps_the_letter_it_got() {
        let mut fake = Fake::default();
        let list = args(
            "r1",
            vec![
                json!({"id": 1, "type": "network_drive", "name": "Team", "address": "\\\\srv\\t"}),
            ],
        );
        let (saved, _, _) = reconcile(&list, &Saved::default(), &mut fake);
        let mut saved = saved;
        saved.applied[0].handle = "Y:".into();
        let (again, _, _) = reconcile(&list, &saved, &mut fake);
        assert_eq!(again.applied[0].handle, "Y:");
    }

    #[test]
    fn only_one_proxy_applies() {
        let mut fake = Fake::default();
        let list = args(
            "r1",
            vec![
                json!({"id": 1, "type": "proxy", "name": "", "address": "proxy:3128"}),
                json!({"id": 2, "type": "proxy", "name": "", "address": "other:3128"}),
            ],
        );
        let (saved, status, result) = reconcile(&list, &Saved::default(), &mut fake);
        assert_eq!(status, "error");
        assert_eq!(ids(&saved), vec![1]);
        assert_eq!(result["items"][1]["status"], "error");
        assert_eq!(fake.calls, vec!["add 1"]);
    }

    #[test]
    fn dns_that_fails_keeps_the_earlier_servers_on_record() {
        let mut fake = Fake::default();
        let one = args(
            "r1",
            vec![json!({"id": 3, "type": "dns", "name": "", "address": "10.0.0.53"})],
        );
        let (saved, _, _) = reconcile(&one, &Saved::default(), &mut fake);
        let mut failing = Fake {
            dns_fails: true,
            ..Default::default()
        };
        let two = args(
            "r2",
            vec![json!({"id": 3, "type": "dns", "name": "", "address": "10.0.0.99"})],
        );
        let (next, status, _) = reconcile(&two, &saved, &mut failing);
        assert_eq!(status, "error");
        assert_eq!(ids(&next), vec![3]);
        let mut fake = Fake::default();
        reconcile(&args("r3", vec![]), &next, &mut fake);
        assert_eq!(fake.calls, vec!["reset dns dns-handle"]);
    }

    #[test]
    fn a_computer_gets_its_first_dns_servers_back() {
        let (mut fake, mut saved) = (machine(), Saved::default());
        assert_eq!(fake.dns(&mut saved, "1.1.1.1, 2606:4700:4700::1111"), "ok");
        assert_eq!(fake.servers(LAN4), "1.1.1.1");
        assert_eq!(fake.servers(LAN6), "2606:4700:4700::1111");
        assert_eq!(fake.servers(WIFI), "1.1.1.1");
        // Another list, twice. It has no IPv6 server any more
        fake.dns(&mut saved, "8.8.8.8");
        fake.dns(&mut saved, "8.8.8.8");
        assert_eq!((fake.servers(LAN4), fake.servers(LAN6)), ("8.8.8.8".into(), "fe80::1%7".into()));
        assert_eq!(fake.dns(&mut saved, ""), "ok");
        assert_eq!(fake.machine().slots, machine().machine().slots);
        assert_eq!(saved.dns, None);
        assert!(fake.calls.is_empty(), "{:?}", fake.calls);
    }

    #[test]
    fn only_our_dns_servers_are_taken_away() {
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.dns(&mut saved, "1.1.1.1");
        // One is off while the list changes and one is new
        fake.machine().slots[0].1 = false;
        fake.machine().slots.push(slot(r"Tcpip\{usb}", &[]));
        fake.dns(&mut saved, "8.8.8.8");
        assert_eq!(fake.servers(LAN4), "1.1.1.1");
        assert_eq!(fake.servers(r"Tcpip\{usb}"), "8.8.8.8");
        // One is set by hand, and one was never ours though it has the same
        fake.machine().slots[2] = slot(WIFI, &["8.8.8.8", "9.9.9.9"]);
        fake.machine().slots.push(slot(r"Tcpip\{late}", &["8.8.8.8"]));
        assert_eq!(fake.dns(&mut saved, ""), "ok");
        assert_eq!(fake.servers(LAN4), "10.0.0.1 10.0.0.2");
        assert_eq!(fake.servers(r"Tcpip\{usb}"), "");
        assert_eq!(fake.servers(WIFI), "8.8.8.8 9.9.9.9");
        assert_eq!(fake.servers(r"Tcpip\{late}"), "8.8.8.8");
    }

    #[test]
    fn dns_restores_only_the_ordered_list_written_to_that_adapter() {
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.dns(&mut saved, "1.1.1.1");
        fake.machine().slots[2].1 = false;
        fake.dns(&mut saved, "8.8.8.8, 9.9.9.9");
        fake.machine().slots[2].0 = slot(WIFI, &["8.8.8.8", "9.9.9.9"]).0;
        fake.machine().slots[0] = slot(LAN4, &["9.9.9.9", "8.8.8.8"]);
        assert_eq!(fake.dns(&mut saved, ""), "ok");
        assert_eq!(fake.servers(WIFI), "8.8.8.8 9.9.9.9");
        assert_eq!(fake.servers(LAN4), "9.9.9.9 8.8.8.8");
    }

    #[test]
    fn dns_snapshot_from_1_8_0_still_restores_adapters() {
        let legacy: crate::fleet::dns::Before = serde_json::from_value(json!({
            "ours": ["1.1.1.1"],
            "slots": [
                {"id": LAN4, "servers": ["10.0.0.1", "10.0.0.2"]},
                {"id": WIFI, "servers": []}
            ]
        }))
        .unwrap();
        let mut fake = machine();
        fake.machine().slots[0] = slot(LAN4, &["1.1.1.1"]);
        fake.machine().slots[2] = slot(WIFI, &["1.1.1.1"]);
        let mut saved = Saved {
            dns: Some(legacy),
            ..Default::default()
        };
        // Update while WIFI is offline: LAN4 switches to exact tracking while WIFI keeps legacy fallback.
        fake.machine().slots[2].1 = false;
        assert_eq!(fake.dns(&mut saved, "8.8.8.8, 9.9.9.9"), "ok");
        assert_eq!(fake.servers(LAN4), "8.8.8.8 9.9.9.9");
        assert_eq!(fake.servers(WIFI), "1.1.1.1");
        // An administrator swaps the order on LAN4; WIFI still has the 1.8.0 server.
        fake.machine().slots[0] = slot(LAN4, &["9.9.9.9", "8.8.8.8"]);
        assert_eq!(fake.dns(&mut saved, ""), "ok");
        assert_eq!(fake.servers(LAN4), "9.9.9.9 8.8.8.8");
        assert_eq!(fake.servers(WIFI), "");
    }

    #[test]
    fn own_dns_servers_are_kept_until_all_are_back() {
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.dns(&mut saved, "1.1.1.1");
        fake.machine().broken = vec![LAN4];
        assert_eq!(fake.dns(&mut saved, ""), "error");
        assert_eq!(fake.servers(WIFI), "");
        // What retry_removals looks for
        assert!(saved.dns_pending());
        // The resource is there again before that
        fake.machine().broken.clear();
        fake.dns(&mut saved, "8.8.8.8");
        assert_eq!(fake.dns(&mut saved, ""), "ok");
        assert_eq!(fake.machine().slots, machine().machine().slots);
        assert_eq!(saved.dns, None);
    }

    #[test]
    fn pending_dns_can_be_restored_after_restart_without_fleet_results() {
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.dns(&mut saved, "1.1.1.1");
        assert_eq!(restore_pending_dns(&mut saved, &mut fake), Ok(false));
        fake.machine().broken = vec![LAN4];
        assert_eq!(fake.dns(&mut saved, ""), "error");
        let stored = serde_json::to_string(&saved).unwrap();
        let mut saved = serde_json::from_str(&stored).unwrap();
        assert!(restore_pending_dns(&mut saved, &mut fake).is_err());
        fake.machine().broken.clear();
        assert_eq!(restore_pending_dns(&mut saved, &mut fake), Ok(true));
        assert_eq!(fake.machine().slots, machine().machine().slots);
        assert_eq!(saved.dns, None);
        assert_eq!(restore_pending_dns(&mut saved, &mut fake), Ok(false));
    }

    #[test]
    fn dns_servers_that_are_back_but_not_in_use_are_tried_again() {
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.dns(&mut saved, "1.1.1.1");
        fake.machine().stuck = true;
        assert_eq!(fake.dns(&mut saved, ""), "error");
        assert_eq!(fake.machine().slots, machine().machine().slots);
        fake.machine().stuck = false;
        put_dns_back(&mut fake, saved.dns.as_ref().unwrap()).unwrap();
        assert_eq!(fake.machine().in_use, machine().machine().slots);
    }

    #[test]
    fn a_copied_adapter_does_not_keep_our_dns_servers() {
        const COPY: &str = r"Tcpip\{copy}";
        const FIXED: &str = r"Tcpip\{fixed}";
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.dns(&mut saved, "1.1.1.1");
        fake.machine().slots.extend([slot(COPY, &["1.1.1.1"]), slot(FIXED, &["1.1.1.1"])]);
        fake.machine().fixed_address = vec![FIXED];
        fake.dns(&mut saved, "8.8.8.8");
        assert_eq!(fake.dns(&mut saved, ""), "ok");
        assert_eq!(fake.servers(COPY), "");
        // Nothing else would give it any
        assert_eq!(fake.servers(FIXED), "1.1.1.1");
    }

    #[test]
    fn dns_servers_that_can_not_be_saved_stay() {
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.machine().disk_full = true;
        assert_eq!(fake.dns(&mut saved, "1.1.1.1"), "error");
        assert_eq!(fake.machine().slots, machine().machine().slots);
        let mut fake = machine();
        fake.machine().slots[2] = slot(WIFI, &["1.1.1.1'; calc; '"]);
        assert_eq!(fake.dns(&mut saved, "1.1.1.1"), "error");
        assert_eq!(fake.servers(LAN4), "10.0.0.1 10.0.0.2");
        assert_eq!(saved, Saved { revision: "r".into(), ..Default::default() });
        assert!(fake.calls.is_empty(), "{:?}", fake.calls);
    }

    #[test]
    fn a_dns_change_that_stopped_half_way_is_undone() {
        // One adapter failed
        let (mut fake, mut saved) = (machine(), Saved::default());
        fake.machine().broken = vec![WIFI];
        assert_eq!(fake.dns(&mut saved, "1.1.1.1"), "error");
        assert_eq!(fake.machine().slots, machine().machine().slots);
        // The app ended with one adapter changed, the note about it is all
        // there is
        let mut fake = machine();
        fake.dns(&mut saved, "1.1.1.1");
        let mut saved = Saved { dns: fake.machine().disk.clone(), ..Default::default() };
        fake.machine().slots[0] = slot(LAN4, &["10.0.0.1", "10.0.0.2"]);
        fake.dns(&mut saved, "8.8.8.8");
        assert_eq!(fake.servers(LAN4), "8.8.8.8");
        fake.dns(&mut saved, "");
        assert_eq!(fake.machine().slots, machine().machine().slots);
        // The same where the servers are in files of their own
        let mut fake = Fake { dns_fails: true, ..Default::default() };
        fake.dns(&mut Saved::default(), "1.1.1.1");
        assert_eq!(fake.calls, vec!["dns 1.1.1.1", "reset dns "]);
    }

    #[test]
    fn dns_set_before_anything_was_saved_goes_the_old_way() {
        let mut fake = machine();
        let old = r#"{"revision":"r","applied":[{"id":3,"type":"dns","name":"","address":"1.1.1.1","handle":"networksetup"}]}"#;
        let mut saved: Saved = serde_json::from_str(old).unwrap();
        fake.dns(&mut saved, "8.8.8.8");
        assert_eq!(saved.dns, None);
        fake.dns(&mut saved, "");
        assert_eq!(fake.calls, vec!["dns 8.8.8.8", "reset dns networksetup"]);
        assert!(saved.applied.is_empty());
    }

    /// A drive and DNS servers of the server with `key`
    fn set_up_by(key: &str, fake: &mut Fake) -> Saved {
        let list = args(
            "r1",
            vec![
                drive(1, r"\\srv\a"),
                json!({"id": 3, "type": "dns", "name": "", "address": "1.1.1.1"}),
            ],
        );
        let (saved, status, _) = reconcile(&list, &Saved::default(), fake);
        assert_eq!(status, "ok");
        Saved {
            server: Server::of(key).0,
            ..saved
        }
    }

    #[test]
    fn a_failed_removal_of_everything_is_retried_on_the_timer() {
        // The tests share the stored record
        let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let mut fake = machine();
        store_saved(&set_up_by("a", &mut fake));
        assert!(!load_saved().has_pending());
        fake.calls.clear();
        fake.fail_remove = vec![1];
        let err = remove_all_with(&mut fake).unwrap_err();
        assert!(err.contains("1: busy"), "{err}");
        assert_eq!(fake.calls, vec!["remove 1"]);
        assert_eq!(fake.machine().slots, machine().machine().slots);
        // The drive is still on record, for retry_removals alone
        let left = load_saved();
        assert_eq!((ids(&left), left.dns.is_some()), (vec![1], false));
        assert!(left.applied[0].removal_failed);
        assert!(!left.is_of_former(Some(&Server::of("b"))));
        assert!(!left.is_of_former(None));

        let (mut tried, start) = (None, Instant::now());
        let mut tick = |fake: &mut Fake, after: Duration| {
            fake.calls.clear();
            if retry_due(&mut tried, start + after) && load_saved().has_pending() {
                retry_with(fake);
            }
        };
        // Still fails: it stays on record
        tick(&mut fake, Duration::ZERO);
        assert_eq!(fake.calls, vec!["remove 1"]);
        assert_eq!(load_saved(), left);
        fake.fail_remove.clear();
        // Too early
        tick(&mut fake, REMOVAL_RETRY / 2);
        assert!(fake.calls.is_empty());
        // It works, and the record is gone
        tick(&mut fake, REMOVAL_RETRY);
        assert_eq!(fake.calls, vec!["remove 1"]);
        assert_eq!(host::load(STATE_OPTION), "");
        tick(&mut fake, REMOVAL_RETRY * 2);
        assert!(fake.calls.is_empty());
        assert_eq!(remove_all_with(&mut fake), Ok(false));
        assert!(fake.calls.is_empty());
    }

    #[test]
    fn removing_everything_forgets_the_token_of_the_server_it_was_for() {
        let _token = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let (old, new) = ("https://a.example", "https://b.example");
        let token = || enrollment::StoredToken::load().token;
        let mut fake = machine();

        // An uninstall, and a computer that is on no server any more
        store_saved(&set_up_by("a", &mut fake));
        enrollment::store_token("of a", "123456789", old);
        assert_eq!(remove_for_good(&mut fake, None), Ok(true));
        assert_eq!(token(), "");

        // Also when something stays: the server has to send its list again
        store_saved(&set_up_by("a", &mut fake));
        enrollment::store_token("of a", "123456789", old);
        fake.fail_remove = vec![1];
        assert!(remove_for_good(&mut fake, None).is_err());
        assert_eq!(token(), "");
        fake.fail_remove.clear();
        assert_eq!(remove_for_good(&mut fake, None), Ok(true));

        // A move: the former server's token goes, the new one's stays
        for (api, left) in [(old, ""), (new, "a token")] {
            store_saved(&set_up_by("a", &mut fake));
            enrollment::store_token("a token", "123456789", api);
            assert_eq!(remove_for_good(&mut fake, Some(new)), Ok(true));
            assert_eq!(token(), left, "{api}");
        }

        // Nothing was set up: nothing to send again
        assert_eq!(remove_for_good(&mut fake, None), Ok(false));
        assert_eq!(token(), "a token");
        enrollment::clear_token();
    }

    #[test]
    fn a_service_about_to_be_uninstalled_takes_no_list() {
        let start = Instant::now();
        assert!(!is_uninstalling(None, start));
        assert!(is_uninstalling(Some(start), start + Duration::from_secs(5)));
        assert!(!is_uninstalling(Some(start), start + UNINSTALLING_FOR));
    }

    #[test]
    fn removing_everything_leaves_failed_dns_servers_to_the_timer() {
        let _lock = APPLY_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        // The computer's own servers are known
        let mut fake = machine();
        store_saved(&set_up_by("a", &mut fake));
        fake.machine().broken = vec![WIFI];
        assert!(remove_all_with(&mut fake).is_err());
        assert!(load_saved().has_pending());
        assert!(!load_saved().is_of_former(None));
        fake.machine().broken.clear();
        retry_with(&mut fake);
        assert_eq!(fake.machine().slots, machine().machine().slots);
        assert_eq!(host::load(STATE_OPTION), "");
        // They aren't
        let mut fake = Fake::default();
        store_saved(&set_up_by("a", &mut fake));
        fake.reset_fails = true;
        assert!(remove_all_with(&mut fake).is_err());
        assert!(load_saved().has_pending());
        assert!(!load_saved().is_of_former(None));
        fake.reset_fails = false;
        retry_with(&mut fake);
        assert_eq!(host::load(STATE_OPTION), "");
    }

    #[test]
    fn resources_are_a_former_servers_after_a_move_or_without_a_server() {
        let saved = set_up_by("a", &mut Fake::default());
        assert!(!saved.is_of_former(Some(&Server::of("a"))));
        assert!(saved.is_of_former(Some(&Server::of("b"))));
        assert!(saved.is_of_former(None));
        // An address without its key says nothing about another server
        assert!(!saved.is_of_former(Some(&Server::of(""))));
        assert!(!Saved::default().is_of_former(None));
        // The record of an earlier version gets the server of the first start
        let mut old = Saved {
            server: String::new(),
            ..saved
        };
        assert!(!old.is_of_former(Some(&Server::of("b"))));
        assert!(old.is_of_former(None));
        assert!(old.mark(&Server::of("a")));
        assert!(old.is_of_former(Some(&Server::of("b"))));
        assert!(!old.mark(&Server::of("b")));
    }

    #[test]
    fn only_a_server_that_stays_gone_loses_its_resources() {
        let saved = set_up_by("a", &mut Fake::default());
        let (own, other) = (Server::of("a"), Server::of("b"));
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        for new in [None, Some(&other)] {
            // A service that stops and starts again, or a reinstall, begins
            // anew with the server it had
            let mut since = None;
            let mut gone = |now, secs| gone_for_good(&mut since, saved.is_of_former(now), at(secs));
            assert!(!gone(Some(&own), 0));
            assert!(!gone(Some(&own), 3600));
            // The settings change and come back
            assert!(!gone(new, 3610));
            assert!(!gone(Some(&own), 3640));
            assert!(!gone(new, 3680));
            // Gone for good
            assert!(gone(new, 3740));
            // Not at every look while the removal runs
            assert!(!gone(new, 3750));
        }
    }

    #[test]
    fn addresses_are_checked() {
        assert_eq!(dns_servers("1.1.1.1 2606:4700::1111").unwrap().len(), 2);
        assert!(dns_servers("").is_err());
        assert!(dns_servers("1.1.1.1; rm -rf /").is_err());
        assert_eq!(
            proxy_endpoint("proxy.example.com:3128").unwrap(),
            ("proxy.example.com".into(), 3128)
        );
        assert_eq!(
            proxy_endpoint("http://10.0.0.1:8000/").unwrap(),
            ("10.0.0.1".into(), 8000)
        );
        assert_eq!(proxy_endpoint("proxy").unwrap(), ("proxy".into(), 8080));
        assert_eq!(
            proxy_endpoint("[fd00::1]:3128").unwrap(),
            ("fd00::1".into(), 3128)
        );
        assert_eq!(proxy_endpoint("[fd00::1]").unwrap(), ("fd00::1".into(), 8080));
        assert!(proxy_endpoint("[fd00::1]3128").is_err());
        assert!(proxy_endpoint("fd00::1").is_err());
        assert!(proxy_endpoint("proxy:0").is_err());
        assert!(proxy_endpoint("evil';calc;'").is_err());
        assert_eq!(
            unc_path("\\\\srv\\share\\dir\\").as_deref(),
            Some("\\\\srv\\share\\dir")
        );
        assert_eq!(unc_path("//srv/share").as_deref(), Some("\\\\srv\\share"));
        assert!(unc_path("\\\\srv").is_none());
        assert!(unc_path("C:\\x").is_none());
        assert!(unc_path("\\\\srv\\a\"b").is_none());
        for part in ["a\"b", "a<b", "a|b", "a*", "a?", "a\tb"] {
            assert!(
                unc_path(&format!("\\\\srv\\share\\{part}")).is_none(),
                "{part:?}"
            );
        }
        for path in [
            r"\\srv\home$",
            r"\\srv\share\O'Neill & Söhne\Büro 2 [neu]",
            "\\\\srv\\Chef\u{2019}s \u{201a}Ablage\u{2018}",
        ] {
            assert_eq!(unc_path(path).as_deref(), Some(path));
        }
        assert_eq!(drive_letter("z:"), Some('Z'));
        assert_eq!(drive_letter("Q"), Some('Q'));
        assert_eq!(drive_letter("Team"), None);
        assert_eq!(drive_letter("1:"), None);
        assert!(host_name("printer-3.example.com").is_some());
        assert!(host_name("10.1.2.3").is_some());
        assert!(host_name("-x").is_none());
        assert!(host_name("a b").is_none());
        assert!(parse_resource(
            &json!({"id": 1, "type": "vpn", "name": "", "address": "vpn.example.com"})
        )
        .is_err());
        assert!(parse_resource(
            &json!({"id": 1, "type": "printer", "name": "x\ny", "address": "10.0.0.9"})
        )
        .is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn printers_drives_and_vpns_are_unsupported_here() {
        let mut backend = unix_backend::Unix::default();
        for kind in [Kind::Printer, Kind::NetworkDrive, Kind::Vpn] {
            let resource = Resource {
                id: 1,
                kind,
                name: "n".into(),
                address: "10.0.0.1".into(),
            };
            assert!(
                matches!(backend.add(&resource, None), Err(ItemError::Unsupported(_))),
                "{kind:?}"
            );
        }
    }
}
