//! The Wazuh agent on this computer: where its files are, what it says
//! about itself, and the steps of `ensure` that touch the system. Paths
//! and file layouts were measured on 4.10.5 and 4.14.11 packages
//! (docs/wazuh-agent-job.md).
//!
//! On Linux every file of the agent is read and written through folder
//! handles (files.rs); on Windows only once nobody but administrators can
//! change the agent's folder (win.rs).

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime},
};

use sha2::{Digest, Sha256, Sha512};

use super::{
    job::{Manager, Package, MAX_PACKAGE},
    text::{self, Version},
};
use crate::fleet::process;

/// The largest `ossec.conf` the client reads.
pub const MAX_CONF: u64 = 1024 * 1024;
/// What the key's fingerprint hashes before the key
/// (docs/wazuh-agent-job.md, "The key's fingerprint").
pub const KEY_FP_PREFIX: &[u8] = b"neodesk-wazuh-agent-key-v1:";

/// When a job's steps must be done.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Instant);

impl Deadline {
    pub fn after(budget: Duration) -> Self {
        Deadline(Instant::now() + budget)
    }

    /// The time left.
    pub fn left(&self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }

    /// `limit`, or less when less is left.
    pub fn cap(&self, limit: Duration) -> Duration {
        limit.min(self.left())
    }

    /// The same deadline `reserve` earlier.
    pub fn minus(&self, reserve: Duration) -> Self {
        Deadline(self.0.checked_sub(reserve).unwrap_or(self.0))
    }
}

/// The agent's files.
pub struct Paths {
    pub dir: PathBuf,
    /// Who the folders down to `dir` belong to
    #[cfg(unix)]
    pub trust: super::files::Trust,
    /// The owner and group the agent's files get; None: root and the
    /// group wazuh
    #[cfg(unix)]
    pub owner: Option<(u32, u32)>,
}

#[cfg(windows)]
pub fn paths() -> Paths {
    // The MSI is a 32-bit package: it installs into the 32-bit Program
    // Files folder
    let base = std::env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Program Files (x86)"));
    let dir = base.join("ossec-agent");
    Paths { dir }
}

#[cfg(not(windows))]
pub fn paths() -> Paths {
    let dir = PathBuf::from(if cfg!(target_os = "macos") {
        "/Library/Ossec"
    } else {
        "/var/ossec"
    });
    Paths {
        dir,
        trust: super::files::Trust::system(),
        owner: None,
    }
}

/// The digest NeoDesk keeps of the block it wrote: SHA-256 of the
/// block's text, from its begin line to its end line with that line's
/// break, in lower-case hex.
pub fn block_digest(block: &str) -> String {
    hex(&Sha256::digest(block.as_bytes()))
}

/// The fingerprint of an enrolment key: SHA-256 of [`KEY_FP_PREFIX`] and
/// the key, in lower-case hex.
pub fn key_fingerprint(key: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(KEY_FP_PREFIX);
    hash.update(key);
    hex(&hash.finalize())
}

/// What `client.keys` says of the agent: its id and its key's
/// fingerprint. The key itself is hashed and wiped where it was read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keys {
    pub agent_id: Option<String>,
    pub key_fp: Option<String>,
}

impl Keys {
    /// Reads them from the first line of `client.keys` in `bytes`, then
    /// wipes `bytes`.
    pub fn of(mut bytes: Vec<u8>) -> Keys {
        let (agent_id, key) = text::keys_fields(&bytes);
        let key_fp = key.map(|at| key_fingerprint(&bytes[at]));
        bytes.iter_mut().for_each(|b| *b = 0);
        std::hint::black_box(&bytes);
        Keys { agent_id, key_fp }
    }
}

/// The system as the package list names it.
pub fn os() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

pub fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" | "x86" => "x86_64",
        "aarch64" => "aarch64",
        other => other,
    }
}

/// The package format of this computer: msi, pkg, deb where dpkg keeps the
/// packages, else rpm.
pub fn package_format() -> Option<&'static str> {
    if cfg!(windows) {
        return Some("msi");
    }
    if cfg!(target_os = "macos") {
        return Some("pkg");
    }
    if Path::new("/var/lib/dpkg/status").is_file() && which("dpkg") {
        Some("deb")
    } else if which("rpm") {
        Some("rpm")
    } else {
        None
    }
}

fn which(program: &str) -> bool {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .iter()
        .any(|dir| Path::new(dir).join(program).is_file())
}

/// Whether the agent's program is there. A Wazuh manager has the same
/// folder: it counts as no agent.
pub fn installed(p: &Paths) -> bool {
    if cfg!(windows) {
        p.dir.join("wazuh-agent.exe").is_file()
    } else {
        p.dir.join("bin/wazuh-agentd").exists() && !p.dir.join("bin/wazuh-analysisd").exists()
    }
}

/// Whether a Wazuh manager is installed here.
pub fn is_manager(p: &Paths) -> bool {
    !cfg!(windows) && p.dir.join("bin/wazuh-analysisd").exists()
}

#[cfg(unix)]
pub use super::files::{FileId, Staging};

#[cfg(windows)]
pub use super::win::FileId;

/// Where new files are written first: on Windows next to the file they
/// replace, in a folder only administrators can write (win.rs).
#[cfg(windows)]
pub struct Staging;

/// The agent's folders, opened once for a look or a job. On Linux they are
/// held as handles: `/var/ossec` reached through root's folders, and its
/// `etc`, which belongs to Wazuh's account. On Windows the folder is used
/// by its path once only administrators can change it (win.rs).
pub struct Agent {
    #[cfg(unix)]
    ossec: super::files::Dir,
    #[cfg(unix)]
    etc: super::files::Dir,
    #[cfg(unix)]
    owner: Option<(u32, u32)>,
    #[cfg(unix)]
    trust_owner: u32,
    #[cfg(windows)]
    dir: PathBuf,
}

/// `client.keys`' and `ossec.conf`'s fixed rights (what Wazuh's own
/// packages set: `root:wazuh`), and the policy file's.
pub const CONF_MODE: u32 = 0o660;
pub const KEYS_MODE: u32 = 0o640;
pub const POLICY_MODE: u32 = 0o640;

/// The mode a file of the agent's configuration folder gets, by its name.
fn mode_of(name: &str) -> u32 {
    match name {
        "client.keys" => KEYS_MODE,
        "ossec.conf" => CONF_MODE,
        _ => POLICY_MODE,
    }
}

/// Where a policy file NeoDesk places goes: next to `ossec.conf`, in the
/// agent's configuration folder, whose files NeoDesk opens through its
/// handle. Not in Wazuh's own `ruleset/sca`, which the agent loads whole
/// and its packages replace.
pub fn policy_path(p: &Paths, name: &str) -> PathBuf {
    if cfg!(windows) {
        p.dir.join(name)
    } else {
        p.dir.join("etc").join(name)
    }
}

impl Agent {
    /// Opens the agent's folders; None when the agent's folder is not
    /// there.
    #[cfg(unix)]
    pub fn open(p: &Paths) -> std::io::Result<Option<Agent>> {
        match std::fs::symlink_metadata(&p.dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => {}
        }
        let ossec = super::files::Dir::open_trusted(&p.dir, &p.trust)?;
        let etc = ossec.open_dir("etc")?;
        Ok(Some(Agent {
            ossec,
            etc,
            owner: p.owner,
            trust_owner: p.trust.owner,
        }))
    }

    #[cfg(windows)]
    pub fn open(p: &Paths) -> std::io::Result<Option<Agent>> {
        match std::fs::symlink_metadata(&p.dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            _ => {}
        }
        super::win::check_folder(&p.dir)?;
        Ok(Some(Agent { dir: p.dir.clone() }))
    }

    /// The agent's version: `VERSION.json` (4.12 and later), else the
    /// `VERSION=` line of `bin/wazuh-control`. None when neither can be
    /// read.
    #[cfg(unix)]
    pub fn version(&self) -> Option<Version> {
        let utf8 = |b: Vec<u8>| String::from_utf8(b).ok();
        if let Some(v) = self
            .ossec
            .read("VERSION.json", 4096)
            .ok()
            .flatten()
            .and_then(utf8)
            .and_then(|t| text::version_of_json(&t))
        {
            return Some(v);
        }
        self.ossec
            .open_dir("bin")
            .ok()?
            .read_prefix("wazuh-control", 2048)
            .ok()
            .flatten()
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .and_then(|t| text::version_of_control(&t))
    }

    #[cfg(windows)]
    pub fn version(&self) -> Option<Version> {
        let read = |name: &str, max: u64| -> Option<String> {
            let (bytes, _) = super::win::read_id(&self.dir, name, max).ok()??;
            String::from_utf8(bytes).ok()
        };
        if let Some(v) = read("VERSION.json", 4096).and_then(|t| text::version_of_json(&t)) {
            return Some(v);
        }
        read("VERSION", 256).and_then(|t| text::version_of_file(&t))
    }

    /// `ossec.conf`, at most [`MAX_CONF`] bytes.
    #[cfg(unix)]
    pub fn conf(&self) -> std::io::Result<Option<Vec<u8>>> {
        self.etc.read("ossec.conf", MAX_CONF)
    }

    /// `ossec.conf` as [`Agent::conf`], and which file it was.
    #[cfg(unix)]
    pub fn conf_read(&self) -> std::io::Result<Option<(Vec<u8>, FileId)>> {
        self.etc.read_id("ossec.conf", MAX_CONF)
    }

    #[cfg(windows)]
    pub fn conf_read(&self) -> std::io::Result<Option<(Vec<u8>, FileId)>> {
        super::win::read_id(&self.dir, "ossec.conf", MAX_CONF)
    }

    /// A fresh staging folder for this job's writes (`files::Staging`).
    #[cfg(unix)]
    pub fn staging(&self) -> std::io::Result<Staging> {
        self.ossec.staging(self.trust_owner)
    }

    #[cfg(windows)]
    pub fn staging(&self) -> std::io::Result<Staging> {
        Ok(Staging)
    }

    #[cfg(windows)]
    pub fn conf(&self) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.conf_read()?.map(|(bytes, _)| bytes))
    }

    /// The agent id and key fingerprint of `client.keys`' first line.
    pub fn keys(&self) -> std::io::Result<Keys> {
        #[cfg(unix)]
        let bytes = self
            .etc
            .read_prefix("client.keys", text::KEYS_LINE_MAX as u64)?;
        #[cfg(windows)]
        let bytes = super::win::read_prefix(&self.dir, "client.keys", text::KEYS_LINE_MAX as u64)?;
        Ok(bytes.map(Keys::of).unwrap_or_default())
    }

    /// The agent's state file and when it was written.
    pub fn state(&self) -> Option<(text::State, SystemTime)> {
        #[cfg(unix)]
        let (bytes, at) = {
            let run = self.ossec.open_dir("var").ok()?.open_dir("run").ok()?;
            let at = run.modified("wazuh-agentd.state").ok()??;
            (run.read("wazuh-agentd.state", 16 * 1024).ok()??, at)
        };
        #[cfg(windows)]
        let (bytes, at) = {
            let name = "wazuh-agent.state";
            let at = super::win::modified(&self.dir, name).ok()??;
            (
                super::win::read_prefix(&self.dir, name, 16 * 1024).ok()??,
                at,
            )
        };
        Some((text::parse_state(&String::from_utf8_lossy(&bytes)), at))
    }

    #[cfg(unix)]
    fn file_owner(&self, mode: u32) -> std::io::Result<super::files::Owner> {
        let (uid, gid) = match self.owner {
            Some(ids) => ids,
            None => (
                0,
                super::files::wazuh_gid()
                    .ok_or_else(|| std::io::Error::other(super::files::Unsafe("no_wazuh_group")))?,
            ),
        };
        Ok(super::files::Owner { uid, gid, mode })
    }

    /// Writes a file of the agent's `etc` unless it holds `bytes` with its
    /// fixed rights already, and only while the name still holds `expect`
    /// (the file that was read); the new file when it wrote.
    #[cfg(unix)]
    fn put(
        &self,
        staging: &Staging,
        name: &str,
        bytes: &[u8],
        mode: u32,
        expect: Option<FileId>,
    ) -> std::io::Result<Option<FileId>> {
        let owner = self.file_owner(mode)?;
        if self.etc.holds(name, bytes, owner)? {
            return Ok(None);
        }
        self.etc
            .replace(staging, name, bytes, owner, expect)
            .map(Some)
    }

    /// On Windows every file NeoDesk writes gets the same rights: SYSTEM
    /// and Administrators, nothing inherited (win.rs).
    #[cfg(windows)]
    fn put(
        &self,
        _staging: &Staging,
        name: &str,
        bytes: &[u8],
        _mode: u32,
        expect: Option<FileId>,
    ) -> std::io::Result<Option<FileId>> {
        if super::win::holds(&self.dir, name, bytes)? {
            return Ok(None);
        }
        super::win::replace(&self.dir, name, bytes, expect).map(Some)
    }

    pub fn write_conf(
        &self,
        staging: &Staging,
        bytes: &[u8],
        expect: Option<FileId>,
    ) -> std::io::Result<Option<FileId>> {
        self.put(staging, "ossec.conf", bytes, CONF_MODE, expect)
    }

    pub fn write_keys(
        &self,
        staging: &Staging,
        bytes: &[u8],
        expect: Option<FileId>,
    ) -> std::io::Result<Option<FileId>> {
        self.put(staging, "client.keys", bytes, KEYS_MODE, expect)
    }

    /// Puts an earlier file back (its old bytes, or no file) while the
    /// name still holds `written`, the file this job wrote.
    pub fn put_back(
        &self,
        staging: &Staging,
        name: &str,
        old: Option<&[u8]>,
        written: FileId,
    ) -> std::io::Result<()> {
        let mode = mode_of(name);
        match old {
            Some(bytes) => self
                .put(staging, name, bytes, mode, Some(written))
                .map(|_| ()),
            #[cfg(unix)]
            None => self.etc.remove_expected(name, Some(written)),
            #[cfg(windows)]
            None => super::win::remove_expected(&self.dir, name, Some(written)),
        }
    }

    /// A policy file NeoDesk placed (`name` is one of NeoDesk's own), at
    /// most as large as a policy may be, and which file it was; none when
    /// it isn't there.
    pub fn policy_read(&self, name: &str) -> std::io::Result<(Option<Vec<u8>>, Option<FileId>)> {
        #[cfg(unix)]
        let read = self.etc.read_id(name, super::job::MAX_POLICY as u64 + 1);
        #[cfg(windows)]
        let read = super::win::read_id(&self.dir, name, super::job::MAX_POLICY as u64 + 1);
        Ok(match read? {
            Some((bytes, id)) => (Some(bytes), Some(id)),
            None => (None, None),
        })
    }

    pub fn write_policy(
        &self,
        staging: &Staging,
        name: &str,
        bytes: &[u8],
        expect: Option<FileId>,
    ) -> std::io::Result<Option<FileId>> {
        self.put(staging, name, bytes, POLICY_MODE, expect)
    }

    /// Removes a policy file NeoDesk placed earlier; a link at the name is
    /// removed, not followed.
    pub fn remove_policy(&self, name: &str) -> std::io::Result<()> {
        if !super::text::is_policy_name(name) {
            return Ok(());
        }
        #[cfg(unix)]
        return self.etc.remove(name);
        #[cfg(windows)]
        match super::win::current(&self.dir, name) {
            Ok(None) => Ok(()),
            Ok(Some(id)) => super::win::remove_expected(&self.dir, name, Some(id)),
            // A link or anything else at the name goes as a name
            Err(_) => std::fs::remove_file(self.dir.join(name)),
        }
    }

    /// The raw first line of `client.keys` and which file it was, to put
    /// it back after a failed job. The caller wipes it.
    pub fn keys_read(&self) -> std::io::Result<Option<(Vec<u8>, FileId)>> {
        #[cfg(unix)]
        let read = self.etc.read_id("client.keys", text::KEYS_LINE_MAX as u64);
        #[cfg(windows)]
        let read = super::win::read_id(&self.dir, "client.keys", text::KEYS_LINE_MAX as u64);
        read
    }
}

/// The reason code of an error from the agent's folder.
pub fn folder_code(err: &std::io::Error) -> &'static str {
    #[cfg(unix)]
    let reason = super::files::unsafe_reason(err);
    #[cfg(windows)]
    let reason = super::win::unsafe_reason(err);
    match reason {
        Some("file_changed") => "file_changed",
        Some(_) => "agent_folder_unsafe",
        None => "config_failed",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Running,
    Stopped,
    Missing,
    Unknown,
}

impl Service {
    pub fn name(self) -> &'static str {
        match self {
            Service::Running => "running",
            Service::Stopped => "stopped",
            Service::Missing => "missing",
            Service::Unknown => "unknown",
        }
    }
}

#[cfg(windows)]
const SERVICE: &str = "WazuhSvc";
#[cfg(not(windows))]
const SERVICE: &str = "wazuh-agent";

fn systemd() -> bool {
    Path::new("/run/systemd/system").is_dir() && which("systemctl")
}

/// The service's state; each command within `deadline`, at most 20
/// seconds.
pub fn service(p: &Paths, deadline: Deadline) -> Service {
    let limit = deadline.cap(Duration::from_secs(20));
    if cfg!(windows) {
        let mut command = Command::new("sc.exe");
        command.args(["query", SERVICE]);
        return match process::run(command, limit) {
            Ok(out) if out.output.contains("RUNNING") => Service::Running,
            Ok(out) if out.exit_code == Some(1060) || out.output.contains("1060") => {
                Service::Missing
            }
            Ok(out) if out.exit_code == Some(0) => Service::Stopped,
            _ => Service::Unknown,
        };
    }
    if !installed(p) {
        return Service::Missing;
    }
    #[cfg(target_os = "macos")]
    return super::mac::service(p);
    #[allow(unreachable_code)]
    if systemd() {
        let mut command = Command::new("systemctl");
        command.args(["is-active", SERVICE]);
        if let Ok(out) = process::run(command, limit) {
            if out.timed_out {
                return Service::Unknown;
            }
            return if out.output.trim() == "active" {
                Service::Running
            } else {
                Service::Stopped
            };
        }
    }
    // Without systemd: the agent daemon's pid file
    match std::fs::read_dir(p.dir.join("var/run")) {
        Ok(entries) => {
            let running = entries.flatten().any(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.starts_with("wazuh-agentd-") && name.ends_with(".pid")
            });
            if running {
                Service::Running
            } else {
                Service::Stopped
            }
        }
        Err(_) => Service::Unknown,
    }
}

/// The agent's own times are local times: RFC 3339 in UTC for the
/// server.
fn utc(local: &str) -> String {
    use chrono::{Local, NaiveDateTime, TimeZone};
    NaiveDateTime::parse_from_str(local, "%Y-%m-%d %H:%M:%S")
        .ok()
        .and_then(|t| Local.from_local_datetime(&t).single())
        .map(|t| {
            t.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        .unwrap_or_default()
}

/// The report of docs/wazuh-agent-job.md.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub supported: bool,
    pub readable: bool,
    pub installed: bool,
    pub managed: bool,
    pub version: Option<Version>,
    pub agent_id: String,
    pub key_fp: String,
    pub manager: String,
    pub service: String,
    pub state: String,
    pub last_keepalive: String,
    pub last_ack: String,
    pub error: String,
    /// The managers NeoDesk's record keeps reachable in an isolation;
    /// empty unless `managed`
    pub servers: Vec<text::Server>,
    /// The policy file NeoDesk's record names; empty without a record or
    /// a policy. The server's rollout compares it with the one it sends.
    pub policy: String,
}

impl Report {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "v": 1,
            "supported": self.supported,
            "readable": self.readable,
            "installed": self.installed,
            "managed": self.managed,
            "version": self.version.map(|v| v.to_string()).unwrap_or_default(),
            "agent_id": self.agent_id,
            "key_fp": self.key_fp,
            "manager": self.manager,
            "service": self.service,
            "state": self.state,
            "last_keepalive": self.last_keepalive,
            "last_ack": self.last_ack,
            "error": self.error,
            "policy": self.policy,
            "servers": self.servers.iter().map(|s| serde_json::json!({
                "address": s.address, "port": s.port, "protocol": s.protocol()})).collect::<Vec<_>>(),
        })
    }
}

/// The report of the agent here. `managed` comes from NeoDesk's own
/// state (`managed`, None when there is none or it can't be read): it
/// holds when the state names this agent's id and key fingerprint.
pub fn read_report(p: &Paths, managed: Option<&super::Managed>, deadline: Deadline) -> Report {
    let mut report = Report {
        supported: super::runs_on(os()),
        ..Default::default()
    };
    if !report.supported {
        report.state = "unsupported".to_owned();
        return report;
    }
    report.policy = managed.map(|m| m.policy.clone()).unwrap_or_default();
    report.installed = installed(p);
    let agent = match Agent::open(p) {
        Ok(agent) => agent,
        Err(err) => {
            // The agent's folder is there but closed to this process (a
            // Desktop without full rights on Linux), or not safe to read:
            // it can't tell more
            report.installed = true;
            report.state = "unknown".to_owned();
            report.service = Service::Unknown.name().to_owned();
            report.error = if folder_code(&err) == "agent_folder_unsafe" {
                "folder_unsafe"
            } else {
                "not_readable"
            }
            .to_owned();
            return report;
        }
    };
    let service = if report.installed {
        service(p, deadline)
    } else {
        Service::Missing
    };
    report.service = service.name().to_owned();
    let Some(agent) = agent.filter(|_| report.installed) else {
        report.readable = true;
        report.state = "not_installed".to_owned();
        return report;
    };
    match agent.conf() {
        Ok(Some(conf)) => {
            report.readable = true;
            let conf = String::from_utf8_lossy(&conf);
            report.manager = text::manager_of(&conf).unwrap_or_default();
        }
        Ok(None) => report.readable = true,
        Err(err) => {
            report.error = if folder_code(&err) == "agent_folder_unsafe" {
                "folder_unsafe"
            } else {
                "not_readable"
            }
            .to_owned()
        }
    }
    report.version = agent.version();
    match agent.keys() {
        Ok(keys) => {
            report.managed = managed.map_or(false, |m| m.matches(&keys));
            if report.managed {
                report.servers = managed.map(|m| m.servers.clone()).unwrap_or_default();
            }
            report.agent_id = keys.agent_id.unwrap_or_default();
            report.key_fp = keys.key_fp.unwrap_or_default();
        }
        Err(_) if report.error.is_empty() => report.error = "keys_unreadable".to_owned(),
        Err(_) => {}
    }
    let state = agent.state().map(|(s, _)| s);
    report.state = match (service, &state) {
        (Service::Stopped, _) => "stopped".to_owned(),
        (_, Some(s)) if !s.status.is_empty() => s.status.clone(),
        _ => "unknown".to_owned(),
    };
    if let Some(s) = state {
        report.last_keepalive = utc(&s.last_keepalive);
        report.last_ack = utc(&s.last_ack);
    } else if report.error.is_empty() && service == Service::Running {
        report.error = "state_unreadable".to_owned();
    }
    report
}

/// What went wrong in a step: the result's code and a sentence.
#[derive(Debug)]
pub struct Failed {
    pub code: &'static str,
    pub message: String,
}

pub fn failed(code: &'static str, message: impl Into<String>) -> Failed {
    Failed {
        code,
        message: message.into(),
    }
}

/// The folder downloads go to: made by us with its final rights in a
/// parent only administrators can write, like the device audit folder.
pub fn download_dir() -> PathBuf {
    #[cfg(windows)]
    {
        return hbb_common::audit::file::dir()
            .parent()
            .map(|p| p.join("NeoDesk Wazuh"))
            .unwrap_or_else(|| PathBuf::from("C:\\Program Files\\NeoDesk Wazuh"));
    }
    #[cfg(target_os = "macos")]
    return PathBuf::from("/Library/Application Support/NeoDesk Wazuh");
    #[allow(unreachable_code)]
    PathBuf::from("/var/lib/neodesk-wazuh")
}

/// A downloaded package, removed when dropped.
pub struct Download {
    pub path: PathBuf,
    _folder: hbb_common::audit::Folder,
}

impl Drop for Download {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Downloads `package` within `budget`, hashing as it writes, and keeps
/// the file only when its SHA-512 is the package's.
pub fn download(package: &Package, budget: Duration) -> Result<Download, Failed> {
    let folder = hbb_common::audit::Folder::open_or_create(&download_dir()).map_err(|err| {
        let reason =
            hbb_common::audit::file::unavailable_reason(&err).unwrap_or_else(|| err.to_string());
        failed(
            "download_failed",
            format!("The download folder can't be used ({reason})."),
        )
    })?;
    let name = format!(
        "wazuh-agent-{}.{}",
        uuid::Uuid::new_v4().simple(),
        package.format
    );
    let path = folder.path().join(name);
    let download = Download {
        path: path.clone(),
        _folder: folder,
    };
    let limit = package.size.unwrap_or(MAX_PACKAGE).min(MAX_PACKAGE);
    // No preliminary request, https on every hop to the package's origin
    let client = crate::hbbs_http::create_pinned_https_client(&package.url).map_err(|err| {
        failed(
            "download_failed",
            format!("The download can't start: {err}"),
        )
    })?;
    let mut response = client
        .get(&package.url)
        .timeout(budget)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|err| failed("download_failed", format!("The download failed: {err}")))?;
    let first = url::Url::parse(&package.url)
        .map_err(|_| failed("download_failed", "The package's address is not valid."))?;
    if !crate::hbbs_http::same_https_origin(&first, response.url()) {
        return Err(failed(
            "download_failed",
            "The download was redirected away from the package's https address.",
        ));
    }
    if response.content_length().map_or(false, |len| len > limit) {
        return Err(failed(
            "download_too_large",
            format!("The package is larger than {limit} bytes."),
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(hbb_common::libc::O_NOFOLLOW);
    }
    let mut file = options.open(&path).map_err(|err| {
        failed(
            "download_failed",
            format!("The package can't be written: {err}"),
        )
    })?;
    store_checked(&mut response, &mut file, limit, budget, &package.sha512)?;
    Ok(download)
}

/// Copies `from` into `file` within `budget`, at most `limit` bytes,
/// hashing as it writes, and is Ok only when the SHA-512 of what it wrote
/// is `want`. The caller removes the file on Err.
pub fn store_checked(
    from: &mut dyn Read,
    file: &mut std::fs::File,
    limit: u64,
    budget: Duration,
    want: &str,
) -> Result<u64, Failed> {
    let started = Instant::now();
    let mut hash = Sha512::new();
    let mut written: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if started.elapsed() > budget {
            return Err(failed("download_failed", "The download took too long."));
        }
        let n = from
            .read(&mut buf)
            .map_err(|err| failed("download_failed", format!("The download failed: {err}")))?;
        if n == 0 {
            break;
        }
        written += n as u64;
        if written > limit {
            return Err(failed(
                "download_too_large",
                format!("The package is larger than {limit} bytes."),
            ));
        }
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|err| {
            failed(
                "download_failed",
                format!("The package can't be written: {err}"),
            )
        })?;
    }
    file.sync_all().map_err(|err| {
        failed(
            "download_failed",
            format!("The package can't be written: {err}"),
        )
    })?;
    let got = hex(&hash.finalize());
    if !hash_matches(&got, want) {
        return Err(failed(
            "hash_mismatch",
            format!("The package's SHA-512 is not the one the server named ({written} bytes). Nothing was installed."),
        ));
    }
    Ok(written)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The hash check: equal in every digit.
pub fn hash_matches(got: &str, want: &str) -> bool {
    got.len() == 128 && got.eq_ignore_ascii_case(want)
}

/// SHA-512 of a file, as the download computes it.
#[cfg(test)]
pub fn sha512_of(path: &Path) -> String {
    let mut hash = Sha512::new();
    hash.update(std::fs::read(path).unwrap());
    hex(&hash.finalize())
}

/// Installs the package. A fresh install tells Wazuh's installer the
/// manager, so its stock block doesn't keep the placeholder.
/// The manager as Windows Installer properties for a fresh MSI install.
/// The one place job text reaches a command line: the address passed
/// text::check_address (an IP literal or labels of `[A-Za-z0-9-]`), so it
/// holds no space, quote, `=` or `;` that could add a property, and the
/// port is a number.
pub fn msi_properties(manager: &Manager) -> [String; 2] {
    [
        format!("WAZUH_MANAGER={}", manager.address),
        format!("WAZUH_MANAGER_PORT={}", manager.port),
    ]
}

/// What an installer run left: whether Windows wants a restart before the
/// new files are used (msiexec's 3010 and 1641).
#[derive(Debug, PartialEq, Eq)]
pub struct Installed {
    pub restart_pending: bool,
}

pub fn install(
    file: &Path,
    package: &Package,
    manager: &Manager,
    fresh: bool,
    budget: Duration,
) -> Result<Installed, Failed> {
    let port = manager.port.to_string();
    let mut command = match package.format.as_str() {
        "msi" => {
            let mut c = Command::new("msiexec.exe");
            c.arg("/i").arg(file).args(["/qn", "/norestart"]);
            if fresh {
                c.args(msi_properties(manager));
            }
            c
        }
        #[cfg(target_os = "macos")]
        "pkg" => super::mac::installer(file),
        "deb" => {
            let mut c = if which("apt-get") {
                let mut c = Command::new("apt-get");
                c.args(["install", "-y", "--no-install-recommends"]);
                c
            } else {
                let mut c = Command::new("dpkg");
                c.arg("-i");
                c
            };
            c.arg(file);
            c.env("DEBIAN_FRONTEND", "noninteractive");
            c
        }
        _ => {
            let mut c = if which("dnf") {
                let mut c = Command::new("dnf");
                c.args(["install", "-y"]);
                c
            } else if which("yum") {
                let mut c = Command::new("yum");
                c.args(["install", "-y"]);
                c
            } else {
                let mut c = Command::new("rpm");
                c.arg("-Uvh");
                c
            };
            c.arg(file);
            c
        }
    };
    // macOS's installer hands no environment on: the package reads a file,
    // which stays ours until it is done
    #[cfg(target_os = "macos")]
    let environment =
        super::mac::environment(fresh.then_some((manager.address.as_str(), manager.port)))?;
    if fresh && package.format != "msi" {
        command.env("WAZUH_MANAGER", &manager.address);
        command.env("WAZUH_MANAGER_PORT", &port);
    }
    let outcome = process::run(command, budget).map_err(|err| {
        failed(
            "install_failed",
            format!("The installer could not start: {err}"),
        )
    })?;
    if outcome.timed_out {
        #[cfg(target_os = "macos")]
        environment.stays();
        return Err(failed(
            "install_failed",
            "The installer did not finish in time.",
        ));
    }
    if package.format == "msi" {
        use super::acl::Msi;
        return match super::acl::msi_exit(outcome.exit_code) {
            Msi::Done => Ok(Installed {
                restart_pending: false,
            }),
            Msi::RestartNeeded | Msi::Restarting => Ok(Installed {
                restart_pending: true,
            }),
            _ => Err(failed(
                "install_failed",
                super::acl::msi_sentence(outcome.exit_code),
            )),
        };
    }
    match outcome.exit_code {
        Some(0) => Ok(Installed {
            restart_pending: false,
        }),
        code => Err(failed(
            "install_failed",
            format!(
                "The installer failed ({code:?}): {}",
                text::cut(outcome.output.trim(), 2000)
            ),
        )),
    }
}

/// The package manager that knows the agent's package: "deb", "rpm",
/// "pkg", or None when none does (or this is Windows).
#[cfg(not(windows))]
pub fn package_known(deadline: Deadline) -> Option<&'static str> {
    let limit = deadline.cap(Duration::from_secs(30));
    #[cfg(target_os = "macos")]
    return super::mac::package_known(limit).then_some("pkg");
    #[allow(unreachable_code)]
    if which("dpkg-query") {
        // Removed but not purged ("config-files") still has files
        if let Ok(status) = process::quick(
            "dpkg-query",
            &["-W", "-f=${db:Status-Status}", "wazuh-agent"],
            limit,
        ) {
            if !matches!(status.trim(), "" | "not-installed") {
                return Some("deb");
            }
        }
    }
    if which("rpm") && process::quick("rpm", &["-q", "wazuh-agent"], limit).is_ok() {
        return Some("rpm");
    }
    None
}

/// Where the service's unit files can be.
#[cfg(not(windows))]
const UNIT_FILES: [&str; 3] = [
    "/usr/lib/systemd/system/wazuh-agent.service",
    "/lib/systemd/system/wazuh-agent.service",
    "/etc/systemd/system/wazuh-agent.service",
];

/// Whether anything of the agent is here: its folder, its package or its
/// service. Remove answers `installed: false` only when none is.
#[cfg(not(windows))]
pub fn present(p: &Paths, deadline: Deadline) -> bool {
    #[cfg(target_os = "macos")]
    if super::mac::job_present() {
        return true;
    }
    std::fs::symlink_metadata(&p.dir).is_ok()
        || package_known(deadline).is_some()
        || UNIT_FILES
            .iter()
            .any(|f| std::fs::symlink_metadata(f).is_ok())
}

/// Stops the agent's service and keeps it from starting again.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn stop(deadline: Deadline) {
    let limit = deadline.cap(Duration::from_secs(90));
    if cfg!(windows) {
        let _ = process::quick("net.exe", &["stop", SERVICE], limit);
    } else if systemd() {
        let _ = process::quick("systemctl", &["stop", SERVICE], limit);
        let _ = process::quick("systemctl", &["disable", SERVICE], limit);
    } else {
        let _ = process::quick("/var/ossec/bin/wazuh-control", &["stop"], limit);
    }
}

/// Uninstalls the agent with its configuration: the service stopped, the
/// package purged by the package manager that knows it, then whatever is
/// left of its folder removed through folder handles without following
/// links (files.rs).
#[cfg(not(windows))]
pub fn uninstall(p: &Paths, budget: Duration) -> Result<(), Failed> {
    let deadline = Deadline::after(budget);
    #[cfg(target_os = "macos")]
    return super::mac::uninstall(p, deadline);
    #[allow(unreachable_code)]
    uninstall_package(p, deadline)
}

#[cfg(not(windows))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn uninstall_package(p: &Paths, deadline: Deadline) -> Result<(), Failed> {
    stop(deadline);
    let run = |program: &str, args: &[&str]| -> Result<(), Failed> {
        let mut command = Command::new(program);
        command.args(args).env("DEBIAN_FRONTEND", "noninteractive");
        let out = process::run(command, deadline.cap(Duration::from_secs(600))).map_err(|err| {
            failed(
                "uninstall_failed",
                format!("{program} could not start: {err}"),
            )
        })?;
        match out.exit_code {
            Some(0) if !out.timed_out => Ok(()),
            code => Err(failed(
                "uninstall_failed",
                format!(
                    "{program} failed ({code:?}): {}",
                    text::cut(out.output.trim(), 2000)
                ),
            )),
        }
    };
    match package_known(deadline) {
        Some("deb") if which("apt-get") => run("apt-get", &["purge", "-y", "wazuh-agent"])?,
        Some("deb") => run("dpkg", &["--purge", "wazuh-agent"])?,
        Some(_) if which("dnf") => run("dnf", &["remove", "-y", "wazuh-agent"])?,
        Some(_) if which("yum") => run("yum", &["remove", "-y", "wazuh-agent"])?,
        Some(_) => run("rpm", &["-e", "wazuh-agent"])?,
        None => {}
    }
    remove_folder(p).map_err(|err| {
        failed(
            "uninstall_failed",
            format!(
                "What the package left in the agent's folder can't be removed: {}",
                super::files::unsafe_reason(&err)
                    .map(str::to_owned)
                    .unwrap_or_else(|| err.kind().to_string())
            ),
        )
    })?;
    if systemd() {
        let limit = deadline.cap(Duration::from_secs(30));
        let _ = process::quick("systemctl", &["reset-failed", SERVICE], limit);
        let _ = process::quick("systemctl", &["daemon-reload"], limit);
    }
    Ok(())
}

/// Whether anything of the agent is here (Windows): its folder, its
/// product in Windows Installer or its service.
#[cfg(windows)]
pub fn present(p: &Paths, deadline: Deadline) -> bool {
    std::fs::symlink_metadata(&p.dir).is_ok()
        || !super::win::product_codes().is_empty()
        || service(p, deadline) != Service::Missing
}

/// Uninstalls the agent (Windows): the service stopped, the product
/// removed by Windows Installer with its product code from the registry,
/// then what is left of the agent's folder, once only administrators can
/// change it.
#[cfg(windows)]
pub fn uninstall(p: &Paths, budget: Duration) -> Result<(), Failed> {
    let deadline = Deadline::after(budget);
    stop(deadline);
    for code in super::win::product_codes() {
        let mut command = Command::new("msiexec.exe");
        command.args(["/x", code.as_str(), "/qn", "/norestart"]);
        let out = process::run(command, deadline.cap(Duration::from_secs(600))).map_err(|err| {
            failed(
                "uninstall_failed",
                format!("msiexec could not start: {err}"),
            )
        })?;
        // 3010: a restart is asked for; 1605: the product is gone already
        match out.exit_code {
            Some(0) | Some(3010) | Some(1605) if !out.timed_out => {}
            code => {
                return Err(failed(
                    "uninstall_failed",
                    format!(
                        "msiexec failed ({code:?}): {}",
                        text::cut(out.output.trim(), 2000)
                    ),
                ))
            }
        }
    }
    super::win::remove_folder(&p.dir).map_err(|err| {
        failed(
            "uninstall_failed",
            format!(
                "What the uninstall left in the agent's folder can't be removed: {}",
                super::win::unsafe_reason(&err)
                    .map(str::to_owned)
                    .unwrap_or_else(|| err.kind().to_string())
            ),
        )
    })
}

/// Removes the agent's folder and everything in it through the handle of
/// its parent, which must be root's and writable by nobody else.
#[cfg(not(windows))]
pub fn remove_folder(p: &Paths) -> std::io::Result<()> {
    let (Some(parent), Some(name)) = (p.dir.parent(), p.dir.file_name()) else {
        return Err(std::io::Error::other("no parent folder"));
    };
    let parent = super::files::Dir::open_trusted(parent, &p.trust)?;
    parent.remove_tree(&name.to_string_lossy())
}

/// Starts the agent, or restarts it when `restart` is set; every command
/// within `deadline`.
pub fn start(restart: bool, deadline: Deadline) -> Result<(), Failed> {
    let run = |program: &str, args: &[&str]| -> Result<String, String> {
        if deadline.left().is_zero() {
            return Err(format!("{program}: the job's time is up"));
        }
        process::quick(program, args, deadline.cap(Duration::from_secs(90)))
    };
    #[cfg(target_os = "macos")]
    let on_mac = Some(super::mac::start(&paths(), deadline).map(|_| String::new()));
    #[cfg(not(target_os = "macos"))]
    let on_mac: Option<Result<String, String>> = None;
    let result = if let Some(done) = on_mac {
        done
    } else if cfg!(windows) {
        if restart {
            let _ = run("net.exe", &["stop", SERVICE]);
        }
        let _ = run("sc.exe", &["config", SERVICE, "start=", "auto"]);
        match run("net.exe", &["start", SERVICE]) {
            // 2182: the service runs already
            Err(out) if out.contains("2182") || out.contains("already been started") => {
                Ok(String::new())
            }
            other => other,
        }
    } else if systemd() {
        let _ = run("systemctl", &["daemon-reload"]);
        let _ = run("systemctl", &["enable", SERVICE]);
        run(
            "systemctl",
            &[if restart { "restart" } else { "start" }, SERVICE],
        )
    } else {
        run(
            "/var/ossec/bin/wazuh-control",
            &[if restart { "restart" } else { "start" }],
        )
    };
    result.map(|_| ()).map_err(|out| {
        failed(
            "service_failed",
            format!(
                "The Wazuh agent's service did not start: {}",
                text::cut(out.trim(), 1000)
            ),
        )
    })
}

/// Waits until the agent's state file says connected, at most `wait`.
/// Only a state file written after `since` counts: one left from before
/// the service was started or restarted in this run says nothing.
pub fn wait_connected(agent: &Agent, since: SystemTime, wait: Duration) -> bool {
    let until = Instant::now() + wait;
    loop {
        if let Some((state, at)) = agent.state() {
            if at >= since && state.status == "connected" {
                return true;
            }
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(
            Duration::from_secs(2).min(until.saturating_duration_since(Instant::now())),
        );
    }
}

/// The agent's folder under `root`, owned by this test's user.
#[cfg(all(test, unix))]
pub fn test_paths(root: &Path) -> Paths {
    let dir = root.join("ossec");
    let ids = unsafe { (hbb_common::libc::geteuid(), hbb_common::libc::getegid()) };
    Paths {
        dir,
        trust: super::files::Trust {
            base: root.to_path_buf(),
            owner: ids.0,
        },
        owner: Some(ids),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_check_needs_every_digit() {
        let want = "ab".repeat(64);
        assert!(hash_matches(&want, &want));
        assert!(hash_matches(&want.to_ascii_uppercase(), &want));
        let mut other = want.clone();
        other.replace_range(127..128, "c");
        assert!(!hash_matches(&other, &want));
        assert!(!hash_matches("", ""));
        assert!(!hash_matches(&want[..64], &want[..64]));
    }

    #[test]
    fn sha512_of_known_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "neodesk-wazuh-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("abc");
        std::fs::write(&file, b"abc").unwrap();
        // FIPS 180-2's example for "abc"
        assert_eq!(
            sha512_of(&file),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Desktop without full rights on Linux sees the agent's folder but
    /// not into it: the report says so instead of "not installed".
    #[cfg(target_os = "linux")]
    #[test]
    fn a_closed_agent_folder_is_reported_as_not_readable() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { hbb_common::libc::geteuid() } == 0 {
            return; // root reads every folder
        }
        let root = std::env::temp_dir().join(format!(
            "neodesk-wazuh-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let dir = root.join("ossec");
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::write(dir.join("bin/wazuh-agentd"), b"").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let p = test_paths(&root);
        let report = read_report(&p, None, Deadline::after(Duration::from_secs(30)));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert!(report.installed && !report.readable, "{report:?}");
        assert_eq!(report.error, "not_readable");
        assert_eq!(report.state, "unknown");
    }

    /// The download keeps nothing whose SHA-512 isn't the server's, and
    /// nothing larger than its limit.
    #[test]
    fn the_download_is_checked_against_the_servers_hash() {
        let dir = std::env::temp_dir().join(format!(
            "neodesk-wazuh-dl-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let abc = "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f";
        let store = |bytes: &[u8], limit: u64, want: &str, name: &str| {
            let mut file = std::fs::File::create(dir.join(name)).unwrap();
            store_checked(
                &mut std::io::Cursor::new(bytes.to_vec()),
                &mut file,
                limit,
                Duration::from_secs(30),
                want,
            )
        };
        assert_eq!(store(b"abc", 100, abc, "a").unwrap(), 3);
        assert_eq!(
            store(b"abd", 100, abc, "b").unwrap_err().code,
            "hash_mismatch"
        );
        assert_eq!(
            store(b"abc", 100, &"0".repeat(128), "c").unwrap_err().code,
            "hash_mismatch"
        );
        assert_eq!(
            store(b"abc", 2, abc, "d").unwrap_err().code,
            "download_too_large"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The manager reaches msiexec's command line as two properties, and
    /// only after the job's address check: nothing in it can add another.
    #[test]
    fn the_msi_properties_take_only_a_checked_address() {
        let job = |address: &str| {
            super::super::job::parse(
                &serde_json::json!({"v": 1, "action": "upgrade", "connection": "c", "agent_id": "017",
                "manager": {"address": address, "port": 1515, "version": "4.14.11"},
                "packages": [{"os": "windows", "arch": "any", "format": "msi", "version": "4.14.11",
                    "url": "https://packages.wazuh.com/4.x/windows/wazuh-agent-4.14.11-1.msi", "sha512": "ab".repeat(64)}]}),
            )
        };
        for bad in [
            "wazuh.example.com WAZUH_REGISTRATION_SERVER=evil",
            "a b",
            "wazuh\"x",
            "a=b",
            "a;b",
            "wazuh.example.com\tWAZUH_AGENT_GROUP=x",
            "a'b",
            "/qn",
        ] {
            assert_eq!(job(bad).unwrap_err().field, "manager.address", "{bad:?}");
        }
        let parsed = job("wazuh-1.example.com").unwrap();
        let props = msi_properties(parsed.manager.as_ref().unwrap());
        assert_eq!(
            props,
            [
                "WAZUH_MANAGER=wazuh-1.example.com".to_owned(),
                "WAZUH_MANAGER_PORT=1515".to_owned()
            ]
        );
        let v6 = job("fd00::5").unwrap();
        assert_eq!(
            msi_properties(v6.manager.as_ref().unwrap())[0],
            "WAZUH_MANAGER=fd00::5"
        );
    }

    #[test]
    fn the_key_fingerprint_is_the_servers() {
        // hex(sha256("neodesk-wazuh-agent-key-v1:" + key)), as the server's
        // KeyFingerprint computes it
        let key = "0123456789abcdef".repeat(4);
        assert_eq!(
            key_fingerprint(key.as_bytes()),
            "44d6dcbde6654827458a20ca9eb54a8e5cd49c4dd54bec16475610cac9ae3f4b"
        );
        let line = format!("017 pc-01-123456789 any {key}\n").into_bytes();
        let keys = Keys::of(line);
        assert_eq!(keys.agent_id.as_deref(), Some("017"));
        assert_eq!(
            keys.key_fp.as_deref(),
            Some("44d6dcbde6654827458a20ca9eb54a8e5cd49c4dd54bec16475610cac9ae3f4b")
        );
        assert!(!format!("{keys:?}").contains(&key));
        assert_eq!(Keys::of(b"017 x any short\n".to_vec()).key_fp, None);
    }
}
