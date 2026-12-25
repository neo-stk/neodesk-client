//! Resource control (neodeskapp/neodesk#481): the rules the server keeps
//! for what this computer may use (USB storage, optical drives, monitors,
//! disks and usage limits), as `GET /api/nd/resource-policy` answers them,
//! applied as far as this system can, and the report on each kind that
//! goes back (`POST /api/nd/resource-policy/report`).
//!
//! Each kind of rule gets one of four states in the report: compliant (the
//! computer follows it), partial, noncompliant (it tried and failed), or
//! unsupported (this system can't follow such a rule). A rule that allows
//! everything is followed by doing nothing. A kind this system has no
//! backend for is unsupported as soon as its rule limits something, and so
//! is every such rule in a process without full rights (an app that isn't
//! installed): only the installed service may change the system.
//!
//! The backend remembers what it changed, so a rule that goes (or a server
//! that no longer sends rules) puts the system back as it found it.

use std::{collections::BTreeMap, sync::Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub mod linux;
pub mod drives;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod monitors;
// The rules of neodeskapp/neodesk#708 and #709: each one's decisions, the
// systems' backends are in linux/, windows/ and macos/
pub mod bandwidth;
pub mod disk_quota;
pub mod health;
pub mod hidden;
pub mod jobs;
pub mod programs;
pub mod readonly;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod windows;

lazy_static::lazy_static! {
    /// One change of the system at a time
    static ref APPLYING: Mutex<()> = Mutex::new(());
}

#[cfg(target_os = "linux")]
lazy_static::lazy_static! {
    static ref LINUX: Mutex<linux::UdevBackend<linux::Local>> =
        Mutex::new(linux::UdevBackend::new(linux::Local::default()));
}

/// The kinds of rule, in the server's order.
pub const KINDS: [&str; 5] = ["usb", "optical", "monitors", "disks", "quotas"];

pub const COMPLIANT: &str = "compliant";
pub const PARTIAL: &str = "partial";
pub const NONCOMPLIANT: &str = "noncompliant";
pub const UNSUPPORTED: &str = "unsupported";

/// The USB storage rule. Fields left out allow everything.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub struct UsbRule {
    /// allowed, blocked or whitelist
    pub storage_policy: String,
    /// vendor:product IDs that whitelist lets in, lower case
    pub whitelist: Vec<String>,
}

/// A USB vendor and product ID, as accepted by the server.
pub(super) fn usb_id(entry: &str) -> Option<(u16, u16)> {
    let (vendor, product) = entry.trim().split_once(':')?;
    if vendor.len() != 4
        || product.len() != 4
        || !vendor
            .bytes()
            .chain(product.bytes())
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some((
        u16::from_str_radix(vendor, 16).ok()?,
        u16::from_str_radix(product, 16).ok()?,
    ))
}

impl Default for UsbRule {
    fn default() -> Self {
        Self {
            storage_policy: "allowed".to_owned(),
            whitelist: vec![],
        }
    }
}

impl UsbRule {
    pub fn limits(&self) -> bool {
        self.storage_policy != "allowed"
    }
}

/// The optical drive rule.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub struct OpticalRule {
    /// allowed or blocked
    pub policy: String,
}

impl Default for OpticalRule {
    fn default() -> Self {
        Self {
            policy: "allowed".to_owned(),
        }
    }
}

impl OpticalRule {
    pub fn limits(&self) -> bool {
        self.policy != "allowed"
    }
}

/// The disk rule. Fields left out allow everything.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct DisksRule {
    pub readonly: bool,
    pub encryption_required: bool,
    pub smart_monitoring: bool,
    pub hidden_partitions: Vec<String>,
}

/// The usage limits rule. Fields left out allow everything; a percent of
/// 0 or 100 is no limit.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub struct QuotasRule {
    pub cpu_limit_percent: i64,
    pub ram_limit_percent: i64,
    pub bandwidth_limit_bps: i64,
    pub disk_quota_bytes: i64,
    pub process_whitelist: Vec<String>,
}

impl Default for QuotasRule {
    fn default() -> Self {
        Self {
            cpu_limit_percent: 100,
            ram_limit_percent: 100,
            bandwidth_limit_bps: 0,
            disk_quota_bytes: 0,
            process_whitelist: vec![],
        }
    }
}

/// The CPU and memory each user may use, in percent of the computer's;
/// None is no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UserLimits {
    pub cpu_percent: Option<u8>,
    pub memory_percent: Option<u8>,
}

impl UserLimits {
    pub fn limits(&self) -> bool {
        self.cpu_percent.is_some() || self.memory_percent.is_some()
    }
}

/// The lowest limits NeoDesk applies. Below them a desktop session can't
/// start or answer, which locks people out, so such a limit is refused.
pub const MIN_CPU_PERCENT: u8 = 10;
pub const MIN_MEMORY_PERCENT: u8 = 25;

/// What a backend says about one kind of rule.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Outcome {
    pub state: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

impl Outcome {
    pub fn new(state: &'static str, detail: impl Into<String>) -> Self {
        Self {
            state,
            detail: detail
                .into()
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .take(200)
                .collect(),
        }
    }
}

/// What this system can do. Each call gets the rule to follow now, the
/// one that allows everything when there is none, and makes the system
/// match it.
pub trait Backend {
    fn usb(&mut self, rule: &UsbRule) -> Outcome;
    fn optical(&mut self, rule: &OpticalRule) -> Outcome;
    /// Whether the disk this system runs from is a USB drive, which a USB
    /// storage rule would take away
    fn system_disk_on_usb(&mut self) -> Result<bool, String> {
        Ok(false)
    }
    /// Whether the disks the system runs from are encrypted (BitLocker,
    /// LUKS, FileVault); None where this system can't tell
    fn system_disk_encrypted(&mut self) -> Option<Result<bool, String>> {
        None
    }
    /// Makes each user's CPU and memory limits match `limits`; the ones
    /// without limits undo what earlier ones set
    fn user_limits(&mut self, limits: &UserLimits) -> Outcome {
        nothing_to_do_or(limits.limits(), NOT_ON_THIS_SYSTEM)
    }
    /// Makes removable and external disks read-only (`on`), or writable
    /// again where NeoDesk made them read-only
    fn readonly_disks(&mut self, on: bool) -> Outcome {
        nothing_to_do_or(on, NO_READONLY)
    }
    /// The health of the disks; None where this system can't read it
    fn disk_health(&mut self) -> Option<Result<Vec<health::Disk>, String>> {
        None
    }
    /// Hides the drives of `entries` (none: shows what NeoDesk hid)
    fn hidden_partitions(&mut self, entries: &[String]) -> Outcome {
        nothing_to_do_or(!entries.is_empty(), NO_HIDING)
    }
    /// Limits each user's bandwidth to `bps` bits per second each way;
    /// None lifts the limit
    fn bandwidth(&mut self, bps: Option<u64>) -> Outcome {
        nothing_to_do_or(bps.is_some(), NO_BANDWIDTH)
    }
    /// Limits each user's disk space to `bytes`; None puts the users'
    /// earlier limits back
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        nothing_to_do_or(bytes.is_some(), NO_DISK_QUOTA)
    }
    /// Ends programs that aren't in `allowed` after they start; an empty
    /// list stops the watcher
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        nothing_to_do_or(!allowed.is_empty(), NO_PROGRAMS)
    }
}

/// A system without a backend: it can follow only rules that allow
/// everything.
pub struct NoBackend;

impl Backend for NoBackend {
    fn usb(&mut self, rule: &UsbRule) -> Outcome {
        nothing_to_do_or(rule.limits(), NOT_ON_THIS_SYSTEM)
    }
    fn optical(&mut self, rule: &OpticalRule) -> Outcome {
        nothing_to_do_or(rule.limits(), NOT_ON_THIS_SYSTEM)
    }
}

pub const NOT_ON_THIS_SYSTEM: &str = "NeoDesk can't enforce this rule on this system";
pub const NO_READONLY: &str = "NeoDesk can't make disks read-only on this system";
pub const NO_HIDING: &str = "NeoDesk can't hide partitions on this system";
pub const NO_BANDWIDTH: &str = "NeoDesk can't limit bandwidth on this system";
pub const NO_DISK_QUOTA: &str = "NeoDesk can't limit disk space on this system";
pub const NO_PROGRAMS: &str = "NeoDesk can't limit programs on this system";
pub const SYSTEM_DISK_ON_USB: &str =
    "The system runs from a USB drive, which this rule would take away, so USB storage stays allowed";

/// The USB rule this computer follows: `rule`, unless it limits USB
/// storage on a computer that runs from a USB drive. Blocking USB storage
/// there would take the system disk away (at once, or at the next start),
/// so the rule is refused and the one that allows everything undoes what
/// earlier rules changed. The second value is the refusal to report.
pub fn guard_usb(
    rule: UsbRule,
    system_disk_on_usb: impl FnOnce() -> Result<bool, String>,
) -> (UsbRule, Option<Outcome>) {
    if !rule.limits() {
        return (rule, None);
    }
    match system_disk_on_usb() {
        Ok(false) => (rule, None),
        Ok(true) => (
            UsbRule::default(),
            Some(Outcome::new(UNSUPPORTED, SYSTEM_DISK_ON_USB)),
        ),
        Err(err) => (
            UsbRule::default(),
            Some(Outcome::new(
                NONCOMPLIANT,
                format!("Could not tell whether the system runs from a USB drive: {err}"),
            )),
        ),
    }
}
pub const NOT_INSTALLED: &str = "Only the installed NeoDesk service can enforce this rule";

/// compliant for a rule that limits nothing, else unsupported with `why`.
pub fn nothing_to_do_or(limits: bool, why: &str) -> Outcome {
    if limits {
        Outcome::new(UNSUPPORTED, why)
    } else {
        Outcome::new(COMPLIANT, "")
    }
}

/// One state for a kind from the outcomes of its parts: not followed when
/// a part isn't, partly followed when a part is only partly followed or
/// some parts are and others can't be on this system.
fn combine(parts: Vec<Outcome>) -> Outcome {
    let any = |state| parts.iter().any(|part| part.state == state);
    let state = if any(NONCOMPLIANT) {
        NONCOMPLIANT
    } else if any(PARTIAL) {
        PARTIAL
    } else if any(UNSUPPORTED) {
        if any(COMPLIANT) {
            PARTIAL
        } else {
            UNSUPPORTED
        }
    } else {
        COMPLIANT
    };
    let detail: Vec<_> = parts
        .iter()
        .map(|part| part.detail.as_str())
        .filter(|detail| !detail.is_empty())
        .collect();
    let mut detail = detail.join(". ");
    // The server takes 200 characters: the reasons of the parts that
    // aren't followed come first then
    if detail.chars().count() > 200 {
        detail = parts
            .iter()
            .filter(|part| part.state != COMPLIANT && !part.detail.is_empty())
            .map(|part| part.detail.as_str())
            .collect::<Vec<_>>()
            .join(". ");
    }
    Outcome::new(state, detail)
}

pub const ENCRYPTED: &str = "The system disk is encrypted";
pub const NOT_ENCRYPTED: &str = "The system disk is not encrypted";
pub const CANT_CHECK_ENCRYPTION: &str = "NeoDesk can't check disk encryption on this system";

/// The disk rule: encryption and disk health are checked (NeoDesk doesn't
/// turn encryption on or repair disks, the report says how they are);
/// read-only disks and hidden partitions go to the backend, always, so it
/// can undo what earlier rules changed.
fn disks(rule: &DisksRule, elevated: bool, backend: &mut dyn Backend) -> Outcome {
    let mut parts = Vec::new();
    if rule.encryption_required {
        parts.push(if !elevated {
            Outcome::new(UNSUPPORTED, NOT_INSTALLED)
        } else {
            match backend.system_disk_encrypted() {
                None => Outcome::new(UNSUPPORTED, CANT_CHECK_ENCRYPTION),
                Some(Ok(true)) => Outcome::new(COMPLIANT, ENCRYPTED),
                Some(Ok(false)) => Outcome::new(NONCOMPLIANT, NOT_ENCRYPTED),
                Some(Err(err)) => Outcome::new(
                    NONCOMPLIANT,
                    format!("Could not check disk encryption: {err}"),
                ),
            }
        });
    }
    let hidden = entries(&rule.hidden_partitions);
    if !elevated {
        if (rule.readonly || rule.smart_monitoring || !hidden.is_empty())
            && !parts.iter().any(|part| part.detail == NOT_INSTALLED)
        {
            parts.push(Outcome::new(UNSUPPORTED, NOT_INSTALLED));
        }
        return combine(parts);
    }
    // Always asked, so they can undo what earlier rules changed
    let readonly = backend.readonly_disks(rule.readonly);
    if rule.readonly || readonly.state != COMPLIANT {
        parts.push(readonly);
    }
    if rule.smart_monitoring {
        parts.push(disk_health(backend));
    }
    let hiding = backend.hidden_partitions(&hidden);
    if !hidden.is_empty() || hiding.state != COMPLIANT {
        parts.push(hiding);
    }
    combine(parts)
}

pub const CANT_CHECK_HEALTH: &str = "NeoDesk can't read disk health on this system";

/// Disk health is only watched: a failing disk breaks the rule, so the
/// console counts the device as needing attention.
fn disk_health(backend: &mut dyn Backend) -> Outcome {
    match backend.disk_health() {
        None => Outcome::new(UNSUPPORTED, CANT_CHECK_HEALTH),
        Some(Err(err)) => Outcome::new(NONCOMPLIANT, format!("Could not read disk health: {err}")),
        Some(Ok(disks)) => match health::summary(&disks) {
            (Some(true), detail) => Outcome::new(NONCOMPLIANT, detail),
            (Some(false), detail) => Outcome::new(COMPLIANT, detail),
            (None, detail) => Outcome::new(UNSUPPORTED, detail),
        },
    }
}

/// The entries of a list, trimmed, without empty ones.
fn entries(list: &[String]) -> Vec<String> {
    list.iter()
        .map(|entry| entry.trim().to_owned())
        .filter(|entry| !entry.is_empty())
        .collect()
}

pub const BANDWIDTH_TOO_LOW: &str =
    "A bandwidth limit under 1 Mbit/s would cut remote sessions off, so NeoDesk doesn't apply it";

/// The usage limits: each goes to the backend (always, so it can undo
/// earlier limits) unless it would lock people out.
fn quotas(rule: &QuotasRule, elevated: bool, backend: &mut dyn Backend) -> Outcome {
    let mut parts = Vec::new();
    let mut limits = UserLimits::default();
    let mut too_low = Vec::new();
    for (percent, floor, slot, name) in [
        (
            rule.cpu_limit_percent,
            MIN_CPU_PERCENT,
            &mut limits.cpu_percent,
            "CPU",
        ),
        (
            rule.ram_limit_percent,
            MIN_MEMORY_PERCENT,
            &mut limits.memory_percent,
            "memory",
        ),
    ] {
        match percent {
            1..=99 if percent < i64::from(floor) => {
                too_low.push(format!("{name} under {floor} percent"))
            }
            1..=99 => *slot = Some(percent as u8),
            _ => {}
        }
    }
    if !too_low.is_empty() {
        parts.push(Outcome::new(
            UNSUPPORTED,
            format!(
                "A limit of {} would leave too little to sign in, so NeoDesk doesn't apply it",
                too_low.join(" or ")
            ),
        ));
    }
    if !elevated {
        if limits.limits() {
            parts.push(Outcome::new(UNSUPPORTED, NOT_INSTALLED));
        }
    } else {
        let outcome = backend.user_limits(&limits);
        if limits.limits() || outcome.state != COMPLIANT {
            parts.push(outcome);
        }
    }
    let bandwidth = u64::try_from(rule.bandwidth_limit_bps)
        .ok()
        .filter(|bps| *bps > 0);
    if bandwidth.map_or(false, |bps| bps < bandwidth::MIN_BPS) {
        parts.push(Outcome::new(UNSUPPORTED, BANDWIDTH_TOO_LOW));
    }
    let bandwidth = bandwidth.filter(|bps| *bps >= bandwidth::MIN_BPS);
    let disk_quota = u64::try_from(rule.disk_quota_bytes)
        .ok()
        .filter(|bytes| *bytes > 0);
    let programs = entries(&rule.process_whitelist);
    if !elevated {
        if (bandwidth.is_some() || disk_quota.is_some() || !programs.is_empty())
            && !parts.iter().any(|part| part.detail == NOT_INSTALLED)
        {
            parts.push(Outcome::new(UNSUPPORTED, NOT_INSTALLED));
        }
    } else {
        // Always asked, so they can undo what earlier rules changed
        for (limits, outcome) in [
            (bandwidth.is_some(), backend.bandwidth(bandwidth)),
            (disk_quota.is_some(), backend.disk_quota(disk_quota)),
            (!programs.is_empty(), backend.allowed_programs(&programs)),
        ] {
            if limits || outcome.state != COMPLIANT {
                parts.push(outcome);
            }
        }
    }
    combine(parts)
}

/// The rules of an answer of GET /api/nd/resource-policy.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Policy {
    /// policy, by kind; empty for `"policy": null`
    pub rules: Map<String, Value>,
    /// updated_at of the answer, which the report names
    pub updated_at: String,
}

impl Policy {
    /// Reads an answer; None for one that is no such answer.
    pub fn from_answer(answer: &Value) -> Option<Self> {
        let answer = answer.as_object()?;
        let rules = match answer.get("policy")? {
            Value::Null => Map::new(),
            Value::Object(rules) => rules.clone(),
            _ => return None,
        };
        Some(Self {
            rules,
            updated_at: answer
                .get("updated_at")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }

    fn rule<T: Default + serde::de::DeserializeOwned>(&self, kind: &str) -> Option<T> {
        match self.rules.get(kind) {
            None | Some(Value::Null) => Some(T::default()),
            Some(rule) => serde_json::from_value(rule.clone()).ok(),
        }
    }
}

/// Whether a rule of the kinds without a backend (monitors) limits
/// anything: any field that differs from the value that allows everything.
fn other_limits(kind: &str, rule: &Value) -> bool {
    let n = |field: &str| rule.get(field).and_then(Value::as_i64).unwrap_or(0);
    let percent = |field: &str| !matches!(n(field), 0 | 100);
    match kind {
        "monitors" => {
            n("max_count") > 0
                || rule
                    .get("resolution")
                    .and_then(Value::as_str)
                    .map_or(false, |r| r != "any")
                || percent("brightness_percent")
                || rule
                    .get("power_schedule")
                    .and_then(Value::as_str)
                    .map_or(false, |s| !s.trim().is_empty())
        }
        _ => false,
    }
}

/// Applies `policy` through `backend` and says per kind what came of it.
/// `elevated` is whether this process may change the system; without it
/// nothing changes and every rule that limits something is unsupported.
/// A kind the answer has no rule of is reported only when the computer
/// can't leave it as it is (a backend that failed to undo its change).
pub fn apply(
    policy: &Policy,
    elevated: bool,
    backend: &mut dyn Backend,
) -> BTreeMap<String, Outcome> {
    let mut out = BTreeMap::new();
    let mut put = |kind: &str, outcome: Outcome| {
        if policy.rules.contains_key(kind) || outcome.state != COMPLIANT {
            out.insert(kind.to_owned(), outcome);
        }
    };
    let unreadable = || Outcome::new(NONCOMPLIANT, "The rule could not be read");
    match policy.rule::<UsbRule>("usb") {
        Some(rule)
            if !matches!(
                rule.storage_policy.as_str(),
                "allowed" | "blocked" | "whitelist"
            ) =>
        {
            put("usb", unreadable())
        }
        Some(rule) if !elevated => put("usb", nothing_to_do_or(rule.limits(), NOT_INSTALLED)),
        Some(rule) => {
            let (rule, refused) = guard_usb(rule, || backend.system_disk_on_usb());
            let outcome = backend.usb(&rule);
            put("usb", refused.unwrap_or(outcome))
        }
        None => put("usb", unreadable()),
    }
    match policy.rule::<OpticalRule>("optical") {
        Some(rule) if !matches!(rule.policy.as_str(), "allowed" | "blocked") => {
            put("optical", unreadable())
        }
        Some(rule) if !elevated => put("optical", nothing_to_do_or(rule.limits(), NOT_INSTALLED)),
        Some(rule) => put("optical", backend.optical(&rule)),
        None => put("optical", unreadable()),
    }
    match policy.rule::<DisksRule>("disks") {
        Some(rule) => put("disks", disks(&rule, elevated, backend)),
        None => put("disks", unreadable()),
    }
    match policy.rule::<QuotasRule>("quotas") {
        Some(rule) => put("quotas", quotas(&rule, elevated, backend)),
        None => put("quotas", unreadable()),
    }
    for kind in ["monitors"] {
        if let Some(rule) = policy.rules.get(kind) {
            put(
                kind,
                nothing_to_do_or(other_limits(kind, rule), NOT_ON_THIS_SYSTEM),
            );
        }
    }
    out
}

/// The body of POST /api/nd/resource-policy/report.
pub fn report_body(policy: &Policy, outcomes: &BTreeMap<String, Outcome>) -> Value {
    json!({ "updated_at": policy.updated_at, "kinds": outcomes })
}

/// Whether this process may change the system: SYSTEM on Windows, root
/// elsewhere, as the installed service runs.
pub fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        crate::platform::windows::is_root()
    }
    #[cfg(unix)]
    {
        unsafe { hbb_common::libc::geteuid() == 0 }
    }
}

/// Applies `policy` on this computer with its backend and answers the
/// report's body. Waits for the system, so it runs off the async loop.
pub fn run(policy: &Policy) -> Value {
    run_with(policy, is_elevated())
}

fn run_with(policy: &Policy, elevated: bool) -> Value {
    let _one = APPLYING.lock().unwrap_or_else(|err| err.into_inner());
    #[cfg(windows)]
    let outcomes = if !elevated {
        apply(policy, false, &mut NoBackend)
    } else {
        match windows::load_changed() {
            Ok(changed) => apply(
                policy,
                true,
                &mut windows::RegistryBackend {
                    registry: windows::LocalMachine,
                    changed,
                },
            ),
            Err(err) => {
                hbb_common::log::warn!("resource control state could not be read: {err}");
                let mut outcomes = apply(policy, true, &mut NoBackend);
                for kind in ["usb", "optical"] {
                    outcomes.insert(
                        kind.to_owned(),
                        Outcome::new(
                            NONCOMPLIANT,
                            "Could not read the previous Windows policy changes",
                        ),
                    );
                }
                outcomes
            }
        }
    };
    #[cfg(target_os = "linux")]
    let outcomes = if !elevated {
        apply(policy, false, &mut NoBackend)
    } else {
        let mut backend = LINUX.lock().unwrap_or_else(|err| err.into_inner());
        backend.usb = None;
        backend.optical = None;
        let mut outcomes = apply(policy, true, &mut *backend);
        let prepared = if backend.usb.is_some() && backend.optical.is_some() {
            backend.prepare()
        } else {
            Err("The combined udev rules could not be updated".to_owned())
        };
        let usb = prepared.clone().and_then(|_| backend.check_usb());
        let optical = prepared.and_then(|_| backend.check_optical());
        for (kind, result, detail) in [
            ("usb", usb, "USB interface authorization enforced by udev"),
            (
                "optical",
                optical,
                "Optical device and UDisks access blocked",
            ),
        ] {
            let limits = if kind == "usb" {
                backend.usb.as_ref().map_or(false, |rule| rule.limits())
            } else {
                backend.optical.as_ref().map_or(false, |rule| rule.limits())
            };
            if let Err(err) = result {
                hbb_common::log::warn!("resource control: {err}");
                if outcomes
                    .get(kind)
                    .map_or(true, |outcome| outcome.state == COMPLIANT)
                {
                    outcomes.insert(kind.to_owned(), linux::failed(limits, &err));
                }
            } else if limits {
                outcomes.insert(kind.to_owned(), Outcome::new(COMPLIANT, detail));
            }
        }
        outcomes
    };
    #[cfg(target_os = "macos")]
    let outcomes = macos::apply(policy, elevated);
    // The monitor rule is followed in the signed-in session (monitors.rs)
    #[allow(unused_mut)]
    let mut outcomes = outcomes;
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    match monitors::run(policy.rules.get("monitors"), elevated) {
        Some(outcome) => {
            outcomes.insert("monitors".to_owned(), outcome);
        }
        None => {
            outcomes.remove("monitors");
        }
    }
    // The rules' log switches and what they let through (drives.rs)
    if elevated {
        drives::set_rules(policy, &outcomes);
    }
    report_body(policy, &outcomes)
}

/// Goes with `--lift-resource-rules` when the app stays on the computer.
pub const KEEP_DRIVE_LOG: &str = "keep-drive-log";

/// Puts back what rules changed, as when the server sends none: for the
/// uninstaller (--lift-resource-rules), which runs as SYSTEM from the MSI
/// and as an elevated administrator from the exe.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn lift() {
    lift_with(false);
}

/// `--lift-resource-rules` with what comes after it: an install over the app
/// and a service that is only switched off keep the drive log's state.
pub fn lift_command(args: &[String]) {
    lift_with(args.iter().any(|arg| arg == KEEP_DRIVE_LOG));
}

fn lift_with(keep_drive_log: bool) {
    #[cfg(windows)]
    let elevated = is_elevated() || crate::platform::windows::is_elevated(None).unwrap_or(false);
    #[cfg(not(windows))]
    let elevated = is_elevated();
    if elevated {
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        drives::lift(keep_drive_log);
        run_with(&Policy::default(), true);
    }
}

#[cfg(test)]
mod rules_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what it was asked and answers as told.
    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        /// what system_disk_on_usb answers; None: it fails
        on_usb: Option<bool>,
        encrypted: Option<Result<bool, String>>,
    }

    impl Backend for Fake {
        fn usb(&mut self, rule: &UsbRule) -> Outcome {
            self.calls
                .push(format!("usb {} {:?}", rule.storage_policy, rule.whitelist));
            Outcome::new(COMPLIANT, "")
        }
        fn optical(&mut self, rule: &OpticalRule) -> Outcome {
            self.calls.push(format!("optical {}", rule.policy));
            if rule.limits() {
                Outcome::new(NONCOMPLIANT, "access denied")
            } else {
                Outcome::new(COMPLIANT, "")
            }
        }
        fn system_disk_on_usb(&mut self) -> Result<bool, String> {
            self.calls.push("system disk".to_owned());
            self.on_usb.ok_or_else(|| "no sysfs".to_owned())
        }
        fn system_disk_encrypted(&mut self) -> Option<Result<bool, String>> {
            self.calls.push("encryption".to_owned());
            self.encrypted.clone()
        }
        fn user_limits(&mut self, limits: &UserLimits) -> Outcome {
            self.calls.push(format!(
                "limits {:?} {:?}",
                limits.cpu_percent, limits.memory_percent
            ));
            Outcome::new(COMPLIANT, if limits.limits() { "limited" } else { "" })
        }
    }

    fn fake() -> Fake {
        Fake {
            on_usb: Some(false),
            ..Fake::default()
        }
    }

    fn policy(answer: Value) -> Policy {
        Policy::from_answer(&answer).expect("an answer")
    }

    fn states(out: &BTreeMap<String, Outcome>) -> String {
        out.iter()
            .map(|(k, o)| format!("{k}={}", o.state))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_answer_is_read_with_or_without_rules() {
        let p = policy(json!({"device_id": "1", "policy": null, "sources": {}, "updated_at": ""}));
        assert!(p.rules.is_empty());
        let p = policy(
            json!({"policy": {"usb": {"storage_policy": "blocked"}}, "updated_at": "2026-12-02T10:00:00Z"}),
        );
        assert_eq!(p.updated_at, "2026-12-02T10:00:00Z");
        assert_eq!(p.rule::<UsbRule>("usb").unwrap().storage_policy, "blocked");
        // The fields left out allow everything
        assert_eq!(
            p.rule::<OpticalRule>("optical"),
            Some(OpticalRule::default())
        );
        assert_eq!(Policy::from_answer(&json!({"policy": "blocked"})), None);
        assert_eq!(Policy::from_answer(&json!([])), None);
    }

    #[test]
    fn every_kind_goes_to_its_backend_and_the_rest_are_unsupported() {
        let p = policy(json!({"policy": {
            "usb": {"storage_policy": "whitelist", "whitelist": ["0781:5583"], "audit_log": true},
            "optical": {"policy": "blocked", "audit_log": true},
            "monitors": {"max_count": 2, "resolution": "any", "brightness_percent": 100, "power_schedule": ""},
            "disks": {"readonly": false, "encryption_required": false, "smart_monitoring": false, "hidden_partitions": []},
            "quotas": {"cpu_limit_percent": 50, "ram_limit_percent": 100, "bandwidth_limit_bps": 0, "disk_quota_bytes": 0, "process_whitelist": []}
        }, "updated_at": "t1"}));
        let mut fake = fake();
        let out = apply(&p, true, &mut fake);
        assert_eq!(
            fake.calls,
            vec![
                "system disk",
                "usb whitelist [\"0781:5583\"]",
                "optical blocked",
                "limits Some(50) None"
            ]
        );
        assert_eq!(
            states(&out),
            "disks=compliant monitors=unsupported optical=noncompliant quotas=compliant usb=compliant"
        );
        assert_eq!(out["optical"].detail, "access denied");
        assert_eq!(out["monitors"].detail, NOT_ON_THIS_SYSTEM);
        assert_eq!(
            report_body(&p, &out)["kinds"]["usb"],
            json!({"state": "compliant"}),
            "an empty detail stays out"
        );
        assert_eq!(report_body(&p, &out)["updated_at"], "t1");
    }

    #[test]
    fn without_rules_the_backend_puts_the_system_back_and_nothing_is_reported() {
        let mut fake = fake();
        let out = apply(
            &policy(json!({"policy": null, "updated_at": ""})),
            true,
            &mut fake,
        );
        // The backend still hears the rules that allow everything, so it
        // undoes what it changed for earlier rules
        assert_eq!(
            fake.calls,
            vec!["usb allowed []", "optical allowed", "limits None None"]
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_process_without_full_rights_changes_nothing() {
        let p = policy(json!({"policy": {
            "usb": {"storage_policy": "blocked"},
            "optical": {"policy": "allowed"}
        }, "updated_at": "t1"}));
        let mut fake = fake();
        let out = apply(&p, false, &mut fake);
        assert!(fake.calls.is_empty());
        assert_eq!(states(&out), "optical=compliant usb=unsupported");
        assert_eq!(out["usb"].detail, NOT_INSTALLED);
    }

    #[test]
    fn a_usb_rule_never_takes_the_system_disk_away() {
        for policy_name in ["blocked", "whitelist"] {
            let p = policy(json!({"policy": {
                "usb": {"storage_policy": policy_name, "whitelist": ["0781:5583"]},
                "optical": {"policy": "blocked"}
            }, "updated_at": "t1"}));
            let mut fake = Fake {
                on_usb: Some(true),
                ..Fake::default()
            };
            let out = apply(&p, true, &mut fake);
            // The backend hears the rule that allows everything, which
            // undoes an earlier block, and the refusal says why
            assert_eq!(
                fake.calls,
                vec![
                    "system disk",
                    "usb allowed []",
                    "optical blocked",
                    "limits None None"
                ],
                "{policy_name}"
            );
            assert_eq!(out["usb"].state, UNSUPPORTED);
            assert_eq!(out["usb"].detail, SYSTEM_DISK_ON_USB);
            // A check that fails blocks nothing either
            let mut fake = Fake::default();
            let out = apply(&p, true, &mut fake);
            assert_eq!(fake.calls[1], "usb allowed []");
            assert_eq!(out["usb"].state, NONCOMPLIANT);
            assert!(out["usb"].detail.ends_with("no sysfs"), "{:?}", out["usb"]);
        }
        // A rule that allows everything needs no check
        let mut fake = Fake::default();
        let p =
            policy(json!({"policy": {"usb": {"storage_policy": "allowed"}}, "updated_at": "t"}));
        assert_eq!(states(&apply(&p, true, &mut fake)), "usb=compliant");
        assert_eq!(
            fake.calls,
            vec!["usb allowed []", "optical allowed", "limits None None"]
        );
    }

    #[test]
    fn the_disk_rule_reports_whether_the_system_disk_is_encrypted() {
        let disks = |rule: Value, encrypted: Option<Result<bool, String>>, elevated: bool| {
            let p = policy(json!({"policy": {"disks": rule}, "updated_at": "t"}));
            let mut fake = Fake {
                encrypted,
                ..fake()
            };
            let out = apply(&p, elevated, &mut fake);
            let asked = fake.calls.iter().any(|call| call == "encryption");
            (out["disks"].clone(), asked)
        };
        let required = json!({"encryption_required": true});
        let (out, asked) = disks(required.clone(), Some(Ok(true)), true);
        assert_eq!(
            (out.state, out.detail.as_str(), asked),
            (COMPLIANT, ENCRYPTED, true)
        );
        let (out, _) = disks(required.clone(), Some(Ok(false)), true);
        assert_eq!(
            (out.state, out.detail.as_str()),
            (NONCOMPLIANT, NOT_ENCRYPTED)
        );
        let (out, _) = disks(required.clone(), Some(Err("no BitLocker".into())), true);
        assert_eq!(out.state, NONCOMPLIANT);
        assert!(out.detail.ends_with("no BitLocker"), "{out:?}");
        let (out, _) = disks(required.clone(), None, true);
        assert_eq!(
            (out.state, out.detail.as_str()),
            (UNSUPPORTED, CANT_CHECK_ENCRYPTION)
        );
        // Without full rights the check doesn't run
        let (out, asked) = disks(required, Some(Ok(true)), false);
        assert_eq!(
            (out.state, out.detail.as_str(), asked),
            (UNSUPPORTED, NOT_INSTALLED, false)
        );

        // Checked encryption beside a part without a backend: partly
        let both =
            json!({"encryption_required": true, "readonly": true, "hidden_partitions": ["D:"]});
        let (out, _) = disks(both.clone(), Some(Ok(true)), true);
        assert_eq!(out.state, PARTIAL);
        assert_eq!(
            out.detail,
            "The system disk is encrypted. NeoDesk can't make disks read-only on this system. NeoDesk can't hide partitions on this system"
        );
        let (out, _) = disks(both, Some(Ok(false)), true);
        assert_eq!(out.state, NONCOMPLIANT);
        let (out, asked) = disks(json!({"smart_monitoring": true}), Some(Ok(true)), true);
        assert_eq!((out.state, asked), (UNSUPPORTED, false));
        let (out, asked) = disks(
            json!({"readonly": false, "encryption_required": false, "smart_monitoring": false, "hidden_partitions": []}),
            Some(Ok(false)),
            true,
        );
        assert_eq!(
            (out.state, out.detail.as_str(), asked),
            (COMPLIANT, "", false)
        );
        let (out, _) = disks(json!({"readonly": "yes"}), Some(Ok(true)), true);
        assert_eq!(out.state, NONCOMPLIANT, "a rule that can't be read");
    }

    #[test]
    fn usage_limits_go_to_the_backend_and_too_low_ones_are_refused() {
        let quotas = |rule: Value, elevated: bool| {
            let p = policy(json!({"policy": {"quotas": rule}, "updated_at": "t"}));
            let mut fake = fake();
            let out = apply(&p, elevated, &mut fake);
            let calls: Vec<_> = fake
                .calls
                .into_iter()
                .filter(|call| call.starts_with("limits"))
                .collect();
            (out["quotas"].clone(), calls)
        };
        let (out, calls) = quotas(
            json!({"cpu_limit_percent": 50, "ram_limit_percent": 60}),
            true,
        );
        assert_eq!((out.state, out.detail.as_str()), (COMPLIANT, "limited"));
        assert_eq!(calls, vec!["limits Some(50) Some(60)"]);
        // A limit that would lock people out goes nowhere; the backend
        // still hears the rest, and nothing, so it undoes earlier limits
        let (out, calls) = quotas(
            json!({"cpu_limit_percent": 5, "ram_limit_percent": 60}),
            true,
        );
        assert_eq!(out.state, PARTIAL, "{out:?}");
        assert!(
            out.detail.starts_with("A limit of CPU under 10 percent"),
            "{out:?}"
        );
        assert_eq!(calls, vec!["limits None Some(60)"]);
        let (out, calls) = quotas(
            json!({"cpu_limit_percent": 9, "ram_limit_percent": 24}),
            true,
        );
        assert_eq!(out.state, UNSUPPORTED, "{out:?}");
        assert!(out
            .detail
            .contains("CPU under 10 percent or memory under 25 percent"));
        assert_eq!(calls, vec!["limits None None"]);
        let (out, calls) = quotas(
            json!({"cpu_limit_percent": 10, "ram_limit_percent": 25}),
            true,
        );
        assert_eq!(out.state, COMPLIANT);
        assert_eq!(calls, vec!["limits Some(10) Some(25)"]);
        // A bandwidth limit too low is refused, a part without a backend
        // is unsupported
        let (out, _) = quotas(
            json!({"ram_limit_percent": 60, "bandwidth_limit_bps": 10, "process_whitelist": ["a"]}),
            true,
        );
        assert_eq!(out.state, PARTIAL);
        assert!(out.detail.contains(BANDWIDTH_TOO_LOW), "{out:?}");
        assert!(out.detail.ends_with(NO_PROGRAMS), "{out:?}");
        // Without rules, or without full rights
        let (_, calls) = quotas(json!({}), true);
        assert_eq!(calls, vec!["limits None None"]);
        let (out, calls) = quotas(json!({"cpu_limit_percent": 50}), false);
        assert_eq!(
            (out.state, out.detail.as_str()),
            (UNSUPPORTED, NOT_INSTALLED)
        );
        assert!(calls.is_empty());
        let mut fake = fake();
        apply(
            &policy(json!({"policy": null, "updated_at": ""})),
            true,
            &mut fake,
        );
        assert!(
            fake.calls.contains(&"limits None None".to_owned()),
            "{:?}",
            fake.calls
        );
    }

    #[test]
    fn a_rule_that_cannot_be_read_is_not_followed() {
        let p = policy(json!({"policy": {"usb": {"storage_policy": 3}}, "updated_at": "t1"}));
        let out = apply(&p, true, &mut fake());
        assert_eq!(states(&out), "usb=noncompliant");
    }

    #[test]
    fn rules_that_allow_everything_limit_nothing() {
        for (kind, rule, limits) in [
            (
                "monitors",
                json!({"max_count": 0, "resolution": "any", "brightness_percent": 100, "power_schedule": ""}),
                false,
            ),
            ("monitors", json!({"brightness_percent": 0}), false),
            ("monitors", json!({"resolution": "1920x1080"}), true),
            (
                "monitors",
                json!({"power_schedule": "off:22:00-06:00"}),
                true,
            ),
        ] {
            assert_eq!(other_limits(kind, &rule), limits, "{kind} {rule}");
        }
        for (rule, state) in [
            (
                json!({"cpu_limit_percent": 100, "ram_limit_percent": 100}),
                COMPLIANT,
            ),
            (json!({"cpu_limit_percent": 0}), COMPLIANT),
            (json!({"ram_limit_percent": 60}), UNSUPPORTED),
            (json!({"bandwidth_limit_bps": 10}), UNSUPPORTED),
            (json!({"disk_quota_bytes": 10_000_000_000_u64}), UNSUPPORTED),
            (json!({"process_whitelist": ["chrome.exe"]}), UNSUPPORTED),
            // The names before the units were in them limit nothing.
            (
                json!({"ram_limit": 60, "bandwidth_limit": 10, "disk_quota": 5}),
                COMPLIANT,
            ),
        ] {
            let p = policy(json!({"policy": {"quotas": rule}, "updated_at": "t"}));
            assert_eq!(
                apply(&p, true, &mut NoBackend)["quotas"].state,
                state,
                "{rule}"
            );
        }
        assert!(!UsbRule::default().limits());
        assert!(!OpticalRule::default().limits());
        let p =
            policy(json!({"policy": {"usb": {"storage_policy": "allowed"}}, "updated_at": "t"}));
        assert_eq!(states(&apply(&p, true, &mut NoBackend)), "usb=compliant");
        let p =
            policy(json!({"policy": {"usb": {"storage_policy": "blocked"}}, "updated_at": "t"}));
        assert_eq!(states(&apply(&p, true, &mut NoBackend)), "usb=unsupported");
    }
}
