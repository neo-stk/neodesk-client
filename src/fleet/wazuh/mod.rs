//! The `wazuh_agent` fleet task: install, enrol and report the Wazuh
//! agent on this computer. The wire format, what each step does and what
//! the report can and can't prove are in docs/wazuh-agent-job.md.
//!
//! The enrolment key arrives in the sealed heartbeat answer, lives in the
//! [`job::Enrolment`] of the running task (wiped when it is dropped) and
//! goes nowhere but `client.keys`: no log line, result, error text or
//! snapshot holds it. What leaves the client of `client.keys` is the
//! agent id and the key's fingerprint.
//!
//! Besides ensure and report the job takes remove, manage and upgrade
//! (capability `wazuh_agent_v2`), and places the configuration-check (SCA)
//! policy the server generated (`sca_policy`). It runs on Linux as root,
//! on Windows as SYSTEM and on macOS in the Companion's background service
//! (root_channel.rs).

pub mod acl;
mod agent;
#[cfg(unix)]
mod files;
pub mod job;
#[cfg(any(target_os = "macos", all(test, unix)))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mac;
pub mod text;
#[cfg(windows)]
pub(in crate::fleet) mod win;

use std::time::{Duration, SystemTime};

use hbb_common::log;
use serde_json::{json, Value};

pub use job::{Action, Job};

use agent::{Agent, Deadline, Keys};

/// The capability the client lists in its identity.
pub const CAPABILITY: &str = "wazuh_agent_v1";
/// The capability of the actions remove, manage and upgrade.
pub const ACTIONS_CAPABILITY: &str = "wazuh_agent_v2";
/// The capability of taking over an agent a former NeoDesk server of this
/// computer managed (`take_over`).
pub const TAKE_OVER_CAPABILITY: &str = "wazuh_agent_v3";
/// The option that tells the window what became of a former server's agent:
/// [`TAKEN_OVER`] or [`TAKEN_AWAY`] until the person closes the notice.
/// Nothing goes by it but the texts.
pub const NOTICE_OPTION: &str = "nd-wazuh-notice";
const TAKEN_OVER: &str = "taken-over";
const TAKEN_AWAY: &str = "removed";

/// Whether the job runs on Windows (as the SYSTEM service). Proven
/// against a manager by the harness part win-wazuh (W70).
const ON_WINDOWS: bool = true;

/// How long ensure waits for the agent to connect.
const CONNECT_WAIT: Duration = Duration::from_secs(90);
/// What a job keeps of its time for the report at its end.
const REPORT_RESERVE: Duration = Duration::from_secs(10);
/// NeoDesk's own state, in the folder downloads go to.
const STATE_FILE: &str = "managed.json";

/// Whether the job runs on `os` at all.
pub fn runs_on(os: &str) -> bool {
    matches!(os, "linux" | "macos") || (ON_WINDOWS && os == "windows")
}

/// Whether a client on `os` with these rights lists the capabilities: a
/// client of a system the job runs on, with full rights (root, SYSTEM).
pub fn announced(os: &str, elevated: bool) -> bool {
    runs_on(os) && elevated
}

/// Whether this client lists the capabilities.
pub fn capable() -> bool {
    announced(agent::os(), super::host::can_run_admin_tasks())
}

/// Why a job that changes the agent doesn't run on `os` with these
/// rights; None when it does.
fn refusal(os: &str, elevated: bool) -> Option<Outcome> {
    if !runs_on(os) {
        return Some((
            "unsupported",
            "unsupported_os",
            "This version manages the Wazuh agent on Linux, Windows and macOS only.".to_owned(),
        ));
    }
    if !elevated {
        return Some((
            "permission_denied",
            "not_elevated",
            "This device can't run tasks that need administrator rights.".to_owned(),
        ));
    }
    None
}

/// NeoDesk's record of the agent it manages (docs/wazuh-agent-job.md,
/// "NeoDesk's own state"): the connection, the manager and the
/// registration it enrolled the agent with, the digest of the block it
/// wrote, and that the install finished. A record without a finished
/// install proves nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Managed {
    pub connection: String,
    pub manager_address: String,
    pub manager_port: u16,
    pub agent_id: String,
    pub key_fp: String,
    pub block: String,
    pub installed: bool,
    /// The name of the policy file NeoDesk placed in the agent's folder;
    /// empty when there is none
    pub policy: String,
    /// The managers the agent connects to, which an isolation keeps
    /// reachable: the job's for an agent NeoDesk installed, those of the
    /// agent's own configuration for one it took over (1 to 4)
    pub servers: Vec<text::Server>,
}

/// The servers of a record as JSON.
fn servers_json(servers: &[text::Server]) -> Value {
    Value::Array(
        servers
            .iter()
            .map(|s| json!({"address": s.address, "port": s.port, "protocol": s.protocol()}))
            .collect(),
    )
}

/// The servers of a record; None when one isn't valid or there are none
/// or too many. Each address passes the check of the job's.
fn servers_from(v: &Value) -> Option<Vec<text::Server>> {
    let list = v.as_array()?;
    if list.is_empty() || list.len() > text::MAX_SERVERS {
        return None;
    }
    list.iter()
        .map(|s| {
            let address = s.get("address")?.as_str()?.to_owned();
            text::check_address(&address).ok()?;
            let port = u16::try_from(s.get("port")?.as_u64()?)
                .ok()
                .filter(|p| *p > 0)?;
            let udp = match s.get("protocol")?.as_str()? {
                "tcp" => false,
                "udp" => true,
                _ => return None,
            };
            Some(text::Server { address, port, udp })
        })
        .collect()
}

impl Managed {
    /// The record in `bytes`; None when it is not one in every field. An
    /// empty identity is never one.
    pub fn parse(bytes: &[u8]) -> Option<Managed> {
        let v: Value = serde_json::from_slice(bytes).ok()?;
        if v.get("v").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let m = Managed {
            connection: field("connection")?,
            manager_address: field("manager_address")?,
            manager_port: u16::try_from(v.get("manager_port")?.as_u64()?).ok()?,
            agent_id: field("agent_id")?,
            key_fp: field("key_fp")?,
            block: field("block")?,
            installed: v.get("installed")?.as_bool()?,
            policy: match v.get("policy") {
                None => String::new(),
                Some(name) => name.as_str()?.to_owned(),
            },
            servers: servers_from(v.get("servers")?)?,
        };
        let token = |t: &str| {
            (1..=64).contains(&t.len())
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        (token(&m.connection)
            && text::check_address(&m.manager_address).is_ok()
            && m.manager_port > 0
            && text::is_agent_id(&m.agent_id)
            && text::is_fingerprint(&m.key_fp)
            && text::is_fingerprint(&m.block)
            && (m.policy.is_empty() || text::is_policy_name(&m.policy)))
        .then_some(m)
    }

    pub fn json(&self) -> Vec<u8> {
        let mut v = json!({"v": 1, "connection": self.connection, "manager_address": self.manager_address,
            "manager_port": self.manager_port, "agent_id": self.agent_id, "key_fp": self.key_fp,
            "block": self.block, "installed": self.installed, "servers": servers_json(&self.servers)});
        if !self.policy.is_empty() {
            v["policy"] = json!(self.policy);
        }
        v.to_string().into_bytes()
    }

    /// Whether this is a finished install whose agent id and key
    /// `client.keys` holds.
    pub fn matches(&self, keys: &Keys) -> bool {
        self.installed
            && keys.agent_id.as_deref() == Some(self.agent_id.as_str())
            && keys.key_fp.as_deref() == Some(self.key_fp.as_str())
    }

    /// Whether this record is for the same connection, manager and
    /// registration as `other`.
    fn same_enrolment(&self, other: &Managed) -> bool {
        self.connection == other.connection
            && self.manager_address == other.manager_address
            && self.manager_port == other.manager_port
            && self.agent_id == other.agent_id
            && self.key_fp == other.key_fp
    }
}

/// Where NeoDesk's state is kept.
trait StateStore {
    fn read(&self) -> Result<Option<Managed>, String>;
    fn write(&self, state: Option<&Managed>) -> Result<(), String>;
}

/// The state file in NeoDesk's own folder, opened as the device audit
/// folder is: parent chain checked, root only.
struct StateFolder;

impl StateFolder {
    fn folder(dir: &std::path::Path) -> Result<hbb_common::audit::Folder, String> {
        hbb_common::audit::Folder::open_or_create(dir).map_err(|err| {
            hbb_common::audit::file::unavailable_reason(&err).unwrap_or_else(|| err.to_string())
        })
    }

    /// Only a new record or a download makes the folder: looking for a record
    /// doesn't bring it back after the agent was removed.
    fn missing(dir: &std::path::Path) -> bool {
        matches!(std::fs::symlink_metadata(dir), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
    }

    fn read_at(dir: &std::path::Path) -> Result<Option<Managed>, String> {
        if Self::missing(dir) {
            return Ok(None);
        }
        let bytes = Self::folder(dir)?
            .read_state(STATE_FILE)
            .map_err(|err| err.to_string())?;
        // A file that doesn't parse is no record: nothing is NeoDesk's
        Ok(bytes.and_then(|b| Managed::parse(&b)))
    }

    /// Removes the record, and the folder with it when nothing else is in it.
    fn forget_at(dir: &std::path::Path) -> Result<(), String> {
        if Self::missing(dir) {
            return Ok(());
        }
        let folder = Self::folder(dir)?;
        folder
            .remove_state(STATE_FILE)
            .map_err(|err| err.to_string())?;
        // It passed the checks of folder(), so it is NeoDesk's. remove_dir
        // takes only an empty one; a folder that stays does no harm
        let ours = folder.still_ours();
        drop(folder);
        if ours {
            let _ = std::fs::remove_dir(dir);
        }
        Ok(())
    }
}

impl StateStore for StateFolder {
    fn read(&self) -> Result<Option<Managed>, String> {
        Self::read_at(&agent::download_dir())
    }

    fn write(&self, state: Option<&Managed>) -> Result<(), String> {
        let dir = agent::download_dir();
        match state {
            Some(m) => Self::folder(&dir)?
                .write_state_mode(
                    STATE_FILE,
                    &m.json(),
                    hbb_common::audit::StateMode::Private,
                )
                .map_err(|err| err.to_string()),
            None => Self::forget_at(&dir),
        }
    }
}

/// The managers the agent NeoDesk manages here connects to, with port and
/// protocol: the isolation keeps them reachable
/// (docs/response-actions.md). Empty without NeoDesk's record.
pub fn managed_servers() -> Vec<text::Server> {
    if !capable() {
        return Vec::new();
    }
    StateFolder
        .read()
        .ok()
        .flatten()
        .filter(|m| m.installed)
        .map(|m| m.servers)
        .unwrap_or_default()
}

/// NeoDesk's record of the agent that is here when it is a former
/// server's and the job takes it over: the job says so, the record is of
/// another connection, and `client.keys` still holds the agent and the key
/// it names. The server says so only for an agent none of its own
/// connections registered or adopted, which this computer can't know: a
/// server can have several connections.
fn former<'a>(state: Option<&'a Managed>, keys: Option<&Keys>, job: &Job) -> Option<&'a Managed> {
    state.filter(|m| {
        job.take_over && m.connection != job.connection && keys.map_or(false, |k| m.matches(k))
    })
}

/// A former server's agent that someone else had installed: its own
/// configuration names its manager, so no install goes over it.
fn adopted() -> Outcome {
    (
        "error",
        "agent_not_managed",
        "Someone installed the Wazuh agent here without NeoDesk, and a former server only managed it. NeoDesk left it as it is."
            .to_owned(),
    )
}

/// Whether ensure may change the agent that is here, by NeoDesk's own
/// state: only an agent whose install NeoDesk finished for this
/// connection, this manager and this registration, still with the agent
/// id and key NeoDesk wrote, or one a former server installed that the
/// job takes over ([`former`]).
fn ownership(
    state: Option<&Managed>,
    keys: &Keys,
    want: &Managed,
    job: &Job,
    installed_by_neodesk: impl FnOnce() -> Result<bool, Outcome>,
) -> Result<(), Outcome> {
    if former(state, Some(keys), job).is_some() {
        return if installed_by_neodesk()? { Ok(()) } else { Err(adopted()) };
    }
    match state.filter(|m| m.installed) {
        None => Err((
            "error",
            "agent_not_managed",
            "A Wazuh agent that NeoDesk didn't install is already here. NeoDesk left it as it is."
                .to_owned(),
        )),
        Some(m) if !m.same_enrolment(want) || !m.matches(keys) => Err((
            "error",
            "agent_managed_elsewhere",
            "The Wazuh agent here is enrolled with another manager or registration. NeoDesk left it as it is."
                .to_owned(),
        )),
        Some(_) => Ok(()),
    }
}

/// NeoDesk's record of a finished install (or of an agent it took over)
/// for the job's connection and agent: `agent_not_managed` without one
/// for the connection, `agent_managed_elsewhere` when it names another
/// agent.
fn record_named<'a>(state: Option<&'a Managed>, job: &Job) -> Result<&'a Managed, Outcome> {
    let record = match state.filter(|m| m.installed) {
        Some(m) if m.connection == job.connection => m,
        _ => return Err((
            "error",
            "agent_not_managed",
            "NeoDesk doesn't manage the Wazuh agent here for this connection. Nothing was changed."
                .to_owned(),
        )),
    };
    if record.agent_id != job.agent_id {
        return Err(elsewhere());
    }
    Ok(record)
}

/// [`record_named`] for a removal that finds no agent, or only parts of one:
/// the record of a former server's agent the job takes over counts too.
fn record_left<'a>(state: Option<&'a Managed>, job: &Job) -> Result<&'a Managed, Outcome> {
    match state {
        Some(m) if job.take_over && m.installed && m.agent_id == job.agent_id => Ok(m),
        _ => record_named(state, job),
    }
}

fn elsewhere() -> Outcome {
    (
        "error",
        "agent_managed_elsewhere",
        "The Wazuh agent here is not the one NeoDesk manages for this connection. Nothing was changed."
            .to_owned(),
    )
}

/// Whether remove and upgrade may change the agent that is here: the
/// record of [`record_named`], and `client.keys` (`keys`, None when it
/// can't be there) still holding its agent id and a key of the recorded
/// fingerprint. Gives the record.
fn record_for<'a>(
    state: Option<&'a Managed>,
    keys: Option<&Keys>,
    job: &Job,
) -> Result<&'a Managed, Outcome> {
    let record = record_named(state, job)?;
    if !keys.map_or(false, |k| record.matches(k)) {
        return Err(elsewhere());
    }
    Ok(record)
}

/// The agent's report now (docs/wazuh-agent-job.md, "The report").
pub fn report() -> Value {
    report_within(Deadline::after(Duration::from_secs(60)))
}

fn report_within(deadline: Deadline) -> Value {
    let paths = agent::paths();
    // NeoDesk's state is root's: read only where the agent is there
    let managed = if runs_on(agent::os()) && agent::installed(&paths) {
        StateFolder.read().ok().flatten()
    } else {
        None
    };
    agent::read_report(&paths, managed.as_ref(), deadline).json()
}

/// The report as a telemetry snapshot.
pub fn snapshot() -> Value {
    snapshot_of(report())
}

fn snapshot_of(report: Value) -> Value {
    json!({
        "kind": "wazuh_agent",
        "sample_id": uuid::Uuid::new_v4().to_string(),
        "status": "ok",
        "collected_at": crate::fleet::now_rfc3339(),
        "data": report,
    })
}

/// What ensure changed, in the order it happened.
#[derive(Default)]
struct Changes(Vec<&'static str>, TookOver);

/// Whether the job took over a former server's agent.
type TookOver = bool;

impl Changes {
    fn add(&mut self, what: &'static str) {
        if !self.0.contains(&what) {
            self.0.push(what);
        }
    }
}

/// The final status, the code and a sentence for the console.
type Outcome = (&'static str, &'static str, String);

/// Carries out the job and gives the status and the result of the run.
pub fn execute(run_id: i64, job: &Job, timeout: Duration, elevated: bool) -> (String, Value) {
    let started_at = crate::fleet::now_rfc3339();
    let deadline = Deadline::after(timeout);
    let mut changes = Changes::default();
    let (status, code, output) = match job.action {
        Action::Report => ("ok", "", "The Wazuh agent was read.".to_owned()),
        action => match refusal(agent::os(), elevated) {
            Some(refused) => refused,
            None => match one_at_a_time(deadline.minus(REPORT_RESERVE)) {
                None => (
                    "error",
                    "busy",
                    "Another Wazuh agent job ran on this device for all of this job's time. Nothing was changed."
                        .to_owned(),
                ),
                Some(_running) => match action {
                    Action::Ensure => ensure(job, deadline, &mut changes, &StateFolder),
                    Action::Manage => manage(job, deadline, &mut changes, &StateFolder),
                    Action::Remove => remove(job, deadline, &mut changes, &StateFolder),
                    _ => upgrade(job, deadline, &mut changes, &StateFolder),
                },
            },
        },
    };
    let report = report_within(Deadline::after(deadline.left().max(Duration::from_secs(1))));
    if changes.1 && status == "ok" {
        log::info!("wazuh agent job {run_id}: the agent of this computer's former server was taken over");
        // Nothing changed for the person when a former server's agent that
        // someone else installed only lost NeoDesk's part
        let notice = match job.action {
            Action::Remove if changes.0.contains(&"removed") => TAKEN_AWAY,
            Action::Remove => "",
            _ => TAKEN_OVER,
        };
        hbb_common::config::Config::set_option(NOTICE_OPTION.to_owned(), notice.to_owned());
    }
    log::info!(
        "wazuh agent job {run_id}: {status} {code} changes={:?}",
        changes.0
    );
    let mut result = json!({
        "run_id": run_id,
        "exit_code": Value::Null,
        "output": output,
        "started_at": started_at,
        "finished_at": crate::fleet::now_rfc3339(),
        "changes": changes.0,
        "wazuh_agent": report.clone(),
        "snapshot": snapshot_of(report),
    });
    if !code.is_empty() {
        result["code"] = json!(code);
    }
    (status.to_owned(), result)
}

/// The one job that changes the agent at a time: fleet tasks run on
/// threads of their own, and two jobs on the same files would interleave.
static CHANGING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Waits until no other changing job runs, at most until `deadline`; None
/// when the time ran out. report never waits.
fn one_at_a_time(deadline: Deadline) -> Option<std::sync::MutexGuard<'static, ()>> {
    loop {
        match CHANGING.try_lock() {
            Ok(guard) => return Some(guard),
            // A job that panicked left nothing half done that the lock
            // guards: its files have their own checks
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        let left = deadline.left();
        if left.is_zero() {
            return None;
        }
        std::thread::sleep(left.min(Duration::from_millis(500)));
    }
}

fn folder_failed(err: &std::io::Error, what: &str) -> Outcome {
    let code = agent::folder_code(err);
    let message = if code == "agent_folder_unsafe" {
        format!(
            "The agent's folder holds something NeoDesk doesn't use ({what}). Nothing was changed."
        )
    } else {
        format!("{what} can't be read.")
    };
    ("error", code, message)
}

fn ensure(
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
) -> Outcome {
    let outcome = ensure_steps(job, job_deadline, changes, store);
    if outcome.0 != "ok" {
        forget_unfinished(store);
    }
    outcome
}

/// After a failed ensure: a record without a finished install (or one
/// that doesn't parse) proves nothing and goes.
fn forget_unfinished(store: &dyn StateStore) {
    if let Ok(state) = store.read() {
        if state.map_or(true, |m| !m.installed) {
            let _ = store.write(None);
        }
    }
}

/// NeoDesk's state as read, or the outcome when it can't be read.
fn read_state(store: &dyn StateStore) -> Result<Option<Managed>, Outcome> {
    store.read().map_err(|why| {
        (
            "error",
            "config_failed",
            format!("NeoDesk's own state can't be read ({why})."),
        )
    })
}

/// The agent's folders, opened; `missing` is the outcome when they are
/// not there.
fn open_agent(paths: &agent::Paths, missing: Outcome) -> Result<Agent, Outcome> {
    match Agent::open(paths) {
        Ok(Some(agent)) => Ok(agent),
        Ok(None) => Err(missing),
        Err(err) => Err(folder_failed(&err, "the agent's folder")),
    }
}

/// The policy file's full path for the block.
fn policy_path(paths: &agent::Paths, policy: Option<&job::Policy>) -> Option<String> {
    policy.map(|p| {
        agent::policy_path(paths, &p.name)
            .to_string_lossy()
            .to_string()
    })
}

fn ensure_steps(
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
) -> Outcome {
    ensure_at(&agent::paths(), job, job_deadline, changes, store)
}

fn ensure_at(
    paths: &agent::Paths,
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
) -> Outcome {
    let job_started = SystemTime::now();
    let deadline = job_deadline.minus(REPORT_RESERVE);
    let Some(manager) = job.manager.as_ref() else {
        return (
            "error",
            "invalid_job",
            "The job names no manager.".to_owned(),
        );
    };
    let Some(enrolment) = job.enrolment.as_ref() else {
        return (
            "error",
            "enrolment_missing",
            "The job brought no enrolment.".to_owned(),
        );
    };
    if agent::is_manager(paths) {
        return (
            "error",
            "agent_not_managed",
            "A Wazuh manager is installed on this computer; NeoDesk leaves it alone.".to_owned(),
        );
    }
    let state = match read_state(store) {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    // What NeoDesk's state will say once this install finished; the block
    // digest comes when the block is written
    let mut next = Managed {
        connection: job.connection.clone(),
        manager_address: manager.address.clone(),
        manager_port: manager.port,
        agent_id: enrolment.agent_id.clone(),
        key_fp: enrolment.key_fp(),
        block: String::new(),
        installed: true,
        policy: job
            .policy
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_default(),
        servers: vec![text::Server {
            address: manager.address.clone(),
            port: manager.port,
            udp: manager.protocol == "udp",
        }],
    };
    let installed_before = agent::installed(paths);
    if !installed_before {
        if let Err(refused) = nothing_of_an_agent(agent::present(paths, deadline)) {
            return refused;
        }
    }
    let mut installed_version = None;
    if installed_before {
        let agent = match open_agent(
            paths,
            (
                "error",
                "agent_folder_unsafe",
                "The agent's folder can't be opened.".to_owned(),
            ),
        ) {
            Ok(agent) => agent,
            Err(outcome) => return outcome,
        };
        let keys = match agent.keys() {
            Ok(keys) => keys,
            Err(err) => return folder_failed(&err, "client.keys"),
        };
        if let Err(refused) =
            ownership(state.as_ref(), &keys, &next, job, || block_names_manager(&agent))
        {
            return refused;
        }
        changes.1 = former(state.as_ref(), Some(&keys), job).is_some();
        match installed_version_of(&agent, manager.version) {
            Ok(version) => installed_version = Some(version),
            Err(refused) => return refused,
        }
    }
    // The block found must be the one NeoDesk wrote; on an agent this job
    // installs there is none
    let expect_block = state
        .as_ref()
        .filter(|_| installed_before)
        .map(|m| m.block.clone());
    let package = match pick_package(job, manager) {
        Ok(package) => package,
        Err(outcome) => return outcome,
    };
    let needs_install = installed_version.map_or(true, |v| v < package.version);
    if needs_install {
        let fresh = !installed_before;
        if let Err(outcome) = fetch_and_install(package, manager, fresh, deadline) {
            return outcome;
        }
        changes.add(if fresh { "installed" } else { "upgraded" });
        if !agent::installed(paths) {
            return (
                "error",
                "install_failed",
                "The installer ended, but the agent is not there.".to_owned(),
            );
        }
    }
    let agent = match open_agent(
        paths,
        (
            "error",
            "install_failed",
            "The agent's folder is not there.".to_owned(),
        ),
    ) {
        Ok(agent) => agent,
        Err(outcome) => return outcome,
    };
    let staging = match agent.staging() {
        Ok(staging) => staging,
        Err(err) => return folder_failed(&err, "the staging folder in the agent's folder"),
    };
    let block = text::Block {
        address: manager.address.clone(),
        port: manager.port,
        protocol: manager.protocol.clone(),
        server: true,
        labels: job.labels.clone(),
        audit_file: job.audit_file.then(audit_file_path),
        policy: policy_path(paths, job.policy.as_ref()),
    };
    let mut line = match enrolment.keys_line() {
        Ok(line) => line,
        Err(_) => {
            return (
                "error",
                "invalid_job",
                "The enrolment is not valid.".to_owned(),
            )
        }
    };
    let written = write_files(
        &agent,
        &staging,
        &Writes {
            block: &block,
            keys_line: Some(line.as_bytes()),
            policy: job.policy.as_ref(),
            expect_block: expect_block.as_deref(),
        },
        changes,
    );
    job::wipe(&mut line);
    let (undo, block_text) = match written {
        Ok(written) => written,
        Err(outcome) => return outcome,
    };
    next.block = agent::block_digest(&block_text);
    if let Err(outcome) = connect(
        &agent,
        paths,
        &manager.address,
        job_started,
        changes,
        deadline,
    ) {
        return fail_after_writes(undo, &agent, &staging, outcome, changes, job_deadline);
    }
    // The install finished: NeoDesk's state says so
    if state.as_ref() != Some(&next) {
        if let Err(why) = store.write(Some(&next)) {
            return fail_after_writes(
                undo,
                &agent,
                &staging,
                (
                    "error",
                    "config_failed",
                    format!("NeoDesk's own state can't be written ({why}). The earlier configuration and key were put back."),
                ),
                changes,
                job_deadline,
            );
        }
    }
    drop(undo);
    forget_old_policy(&agent, state.as_ref(), &next);
    let version = agent.version().map(|v| v.to_string()).unwrap_or_default();
    (
        "ok",
        "",
        if changes.0.is_empty() {
            format!(
                "The Wazuh agent {version} is connected (agent {}); nothing changed.",
                next.agent_id
            )
        } else {
            format!(
                "The Wazuh agent {version} is installed and connected (agent {}).",
                next.agent_id
            )
        },
    )
}

/// A fresh install goes ahead only when nothing of an agent is here: no
/// folder, package or product, or service without its program (another
/// install folder, a broken install). An installer run over that could
/// change an agent NeoDesk doesn't manage.
fn nothing_of_an_agent(present: bool) -> Result<(), Outcome> {
    if present {
        return Err((
            "error",
            "agent_not_managed",
            "Parts of a Wazuh agent are here (its folder, package or service) without its program. NeoDesk left them as they are."
                .to_owned(),
        ));
    }
    Ok(())
}

/// The device audit file the block names.
fn audit_file_path() -> String {
    hbb_common::audit::file::path()
        .to_string_lossy()
        .to_string()
}

/// The package of the job for this computer, never one above the
/// manager.
fn pick_package<'a>(job: &'a Job, manager: &job::Manager) -> Result<&'a job::Package, Outcome> {
    let Some(format) = agent::package_format() else {
        return Err((
            "error",
            "no_package",
            "This computer has neither dpkg nor rpm.".to_owned(),
        ));
    };
    let Some(package) = job::pick(&job.packages, agent::os(), agent::arch(), format) else {
        return Err((
            "error",
            "no_package",
            format!(
                "The job has no package for {} {} ({format}).",
                agent::os(),
                agent::arch()
            ),
        ));
    };
    if package.version > manager.version {
        return Err((
            "error",
            "package_newer_than_manager",
            "The package is newer than the manager.".to_owned(),
        ));
    }
    Ok(package)
}

/// Downloads the package within the job's time, keeping time for the
/// connection, checks its hash and installs it. The file is gone
/// afterwards in every case.
fn fetch_and_install(
    package: &job::Package,
    manager: &job::Manager,
    fresh: bool,
    deadline: Deadline,
) -> Result<agent::Installed, Outcome> {
    let budget = deadline.left().saturating_sub(CONNECT_WAIT);
    if budget < Duration::from_secs(10) {
        return Err((
            "error",
            "download_failed",
            "The job's time is too short to download the package.".to_owned(),
        ));
    }
    let file = agent::download(package, budget).map_err(|f| ("error", f.code, f.message))?;
    let install_budget = match deadline.left().saturating_sub(CONNECT_WAIT) {
        short if short < Duration::from_secs(30) => deadline.left(),
        left => left,
    };
    #[cfg(target_os = "macos")]
    if install_budget < mac::INSTALL_TIME {
        return Err((
            "error",
            "download_failed",
            "The download took so long that the job has no time left to install the package.".to_owned(),
        ));
    }
    let installed = agent::install(&file.path, package, manager, fresh, install_budget)
        .map_err(|f| ("error", f.code, f.message))?;
    drop(file);
    Ok(installed)
}

/// Puts the owner, mode or access list of `ossec.conf` and `client.keys`
/// right without changing their content, after a package ran over them or
/// for an agent someone else installed: on Windows SYSTEM and
/// Administrators only, on Linux `root:wazuh` 0660 and 0640. Each file is
/// rewritten only when its rights differ, and only while it is still the
/// file that was read; the key's bytes are wiped.
fn rights_right(
    agent: &Agent,
    staging: &agent::Staging,
    keys_too: bool,
    changes: &mut Changes,
) -> Result<(), Outcome> {
    if let Ok(Some((conf, id))) = agent.conf_read() {
        match agent.write_conf(staging, &conf, Some(id)) {
            Ok(Some(_)) => changes.add("config"),
            Ok(None) => {}
            Err(err) => return Err(folder_failed(&err, "ossec.conf")),
        }
    }
    if keys_too {
        match agent.keys_read() {
            Ok(Some((mut bytes, id))) => {
                let written = agent.write_keys(staging, &bytes, Some(id));
                bytes.iter_mut().for_each(|b| *b = 0);
                match written {
                    Ok(Some(_)) => changes.add("keys"),
                    Ok(None) => {}
                    Err(err) => return Err(folder_failed(&err, "client.keys")),
                }
            }
            Ok(None) => {}
            Err(err) => return Err(folder_failed(&err, "client.keys")),
        }
    }
    Ok(())
}

/// Starts the service, or restarts it when this run changed the agent,
/// and waits for `connected` in a state file written after that.
fn connect(
    agent: &Agent,
    paths: &agent::Paths,
    manager: &str,
    job_started: SystemTime,
    changes: &mut Changes,
    deadline: Deadline,
) -> Result<(), Outcome> {
    let running = agent::service(paths, deadline) == agent::Service::Running;
    let restart = changes
        .0
        .iter()
        .any(|c| matches!(*c, "config" | "keys" | "upgraded"));
    let mut since = job_started;
    if !running || restart {
        since = SystemTime::now();
        if let Err(f) = agent::start(running, deadline) {
            changes.add("service");
            return Err(("error", f.code, f.message));
        }
        changes.add("service");
    }
    let wait = deadline.cap(CONNECT_WAIT);
    if !agent::wait_connected(agent, since, wait) {
        return Err((
            "error",
            "not_connected",
            format!(
                "The agent did not connect to {manager} within {} seconds.",
                wait.as_secs()
            ),
        ));
    }
    Ok(())
}

/// A failure after this run wrote the agent's files: they come back, and
/// the service is restarted with them when this run had restarted it.
fn fail_after_writes(
    undo: Undo,
    agent: &Agent,
    staging: &agent::Staging,
    outcome: Outcome,
    changes: &Changes,
    job_deadline: Deadline,
) -> Outcome {
    let outcome = undone(undo, agent, staging, outcome);
    if changes.0.contains(&"service") {
        let _ = agent::start(true, job_deadline);
    }
    outcome
}

/// After a finished job: the policy file NeoDesk placed earlier goes when
/// the job named another or none. Its name is one of NeoDesk's own.
fn forget_old_policy(agent: &Agent, before: Option<&Managed>, now: &Managed) {
    if let Some(old) = before.map(|m| m.policy.as_str()) {
        if !old.is_empty() && old != now.policy && text::is_policy_name(old) {
            let _ = agent.remove_policy(old);
        }
    }
}

/// manage: NeoDesk takes over an agent someone else installed. Its block
/// goes in without a server, so the agent keeps its manager; client.keys
/// is never written. NeoDesk's state then names the agent with the
/// fingerprint of the key the agent has.
fn manage(
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
) -> Outcome {
    manage_at(
        &agent::paths(),
        job,
        job_deadline,
        changes,
        store,
        &System::REAL,
    )
}

/// The steps of a job that touch the system beyond the agent's files:
/// the package's download and install, and the service's start with the
/// wait for `connected`. The tests put their own in.
struct System<'a> {
    install: &'a dyn Fn(
        &job::Package,
        &job::Manager,
        bool,
        Deadline,
    ) -> Result<agent::Installed, Outcome>,
    connect: &'a dyn Fn(
        &Agent,
        &agent::Paths,
        &str,
        SystemTime,
        &mut Changes,
        Deadline,
    ) -> Result<(), Outcome>,
}

impl System<'static> {
    const REAL: System<'static> = System {
        install: &fetch_and_install,
        connect: &connect,
    };
}

fn manage_at(
    paths: &agent::Paths,
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
    system: &System,
) -> Outcome {
    let job_started = SystemTime::now();
    let deadline = job_deadline.minus(REPORT_RESERVE);
    let Some(manager) = job.manager.as_ref() else {
        return (
            "error",
            "invalid_job",
            "The job names no manager.".to_owned(),
        );
    };
    let missing = || -> Outcome {
        (
            "error",
            "agent_missing",
            "No Wazuh agent is installed here.".to_owned(),
        )
    };
    if agent::is_manager(paths) || !agent::installed(paths) {
        return missing();
    }
    let state = match read_state(store) {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    let agent = match open_agent(paths, missing()) {
        Ok(agent) => agent,
        Err(outcome) => return outcome,
    };
    if let Err(refused) = installed_version_of(&agent, manager.version) {
        return refused;
    }
    let keys = match agent.keys() {
        Ok(keys) => keys,
        Err(err) => return folder_failed(&err, "client.keys"),
    };
    let key_fp = match manage_record(state.as_ref(), &keys, job) {
        Ok(key_fp) => key_fp,
        Err(refused) => return refused,
    };
    // The managers the agent really uses, which an isolation must keep
    // reachable: read from its configuration once, at the adoption. A
    // later manage keeps the recorded ones: Wazuh's own account can write
    // ossec.conf, and an isolation in force must not widen because of it
    let (servers, note) = match kept_servers(state.as_ref(), job, &key_fp) {
        Some(servers) => (servers, String::new()),
        None => match agent_servers(&agent) {
            Ok(read) => read,
            Err(refused) => return refused,
        },
    };
    // A block NeoDesk's state doesn't name is someone else's
    let expect_block = state
        .as_ref()
        .filter(|m| m.installed)
        .map(|m| m.block.clone());
    let staging = match agent.staging() {
        Ok(staging) => staging,
        Err(err) => return folder_failed(&err, "the staging folder in the agent's folder"),
    };
    // An agent a former server installed has its manager in NeoDesk's block:
    // it stays there
    let taken = former(state.as_ref(), Some(&keys), job).cloned();
    changes.1 = taken.is_some();
    let in_block = match taken.as_ref().map(|_| block_names_manager(&agent)) {
        None => None,
        Some(Err(outcome)) => return outcome,
        Some(Ok(names)) => taken.as_ref().and_then(|m| m.servers.first()).filter(|_| names),
    };
    let block = text::Block {
        address: in_block.map_or(&manager.address, |s| &s.address).clone(),
        port: in_block.map_or(manager.port, |s| s.port),
        protocol: in_block.map_or(manager.protocol.as_str(), |s| s.protocol()).to_owned(),
        server: in_block.is_some(),
        labels: job.labels.clone(),
        audit_file: job.audit_file.then(audit_file_path),
        policy: policy_path(paths, job.policy.as_ref()),
    };
    let (undo, block_text) = match write_files(
        &agent,
        &staging,
        &Writes {
            block: &block,
            keys_line: None,
            policy: job.policy.as_ref(),
            expect_block: expect_block.as_deref(),
        },
        changes,
    ) {
        Ok(written) => written,
        Err(outcome) => return outcome,
    };
    // An adopted agent's key keeps its content, and gets NeoDesk's rights
    if let Err(outcome) = rights_right(&agent, &staging, true, changes) {
        return fail_after_writes(undo, &agent, &staging, outcome, changes, job_deadline);
    }
    let next = Managed {
        connection: job.connection.clone(),
        manager_address: manager.address.clone(),
        manager_port: manager.port,
        agent_id: job.agent_id.clone(),
        key_fp,
        block: agent::block_digest(&block_text),
        installed: true,
        policy: job
            .policy
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_default(),
        servers,
    };
    if let Err(outcome) =
        (system.connect)(&agent, paths, "its manager", job_started, changes, deadline)
    {
        return fail_after_writes(undo, &agent, &staging, outcome, changes, job_deadline);
    }
    if state.as_ref() != Some(&next) {
        if let Err(why) = store.write(Some(&next)) {
            return fail_after_writes(
                undo,
                &agent,
                &staging,
                (
                    "error",
                    "config_failed",
                    format!("NeoDesk's own state can't be written ({why}). The earlier configuration was put back."),
                ),
                changes,
                job_deadline,
            );
        }
    }
    drop(undo);
    forget_old_policy(&agent, state.as_ref(), &next);
    (
        "ok",
        "",
        if changes.0.is_empty() {
            format!(
                "NeoDesk manages the Wazuh agent here (agent {}); nothing changed.{note}",
                next.agent_id
            )
        } else {
            format!(
                "NeoDesk manages the Wazuh agent here now (agent {}); it is connected.{note}",
                next.agent_id
            )
        },
    )
}

/// The servers NeoDesk's record keeps for an agent it already manages
/// through this connection with this key, or managed for a former server;
/// None for an adoption.
fn kept_servers(state: Option<&Managed>, job: &Job, key_fp: &str) -> Option<Vec<text::Server>> {
    state
        .filter(|m| {
            m.installed
                && (m.connection == job.connection || job.take_over)
                && m.agent_id == job.agent_id
                && m.key_fp == key_fp
        })
        .map(|m| m.servers.clone())
}

/// The managers an agent's own configuration names (text::servers_of):
/// what manage records for the isolation. An agent whose configuration
/// names none NeoDesk takes is refused.
fn agent_servers(agent: &Agent) -> Result<(Vec<text::Server>, String), Outcome> {
    let mut servers = match agent.conf() {
        Ok(Some(conf)) => text::servers_of(&String::from_utf8_lossy(&conf)),
        Ok(None) => Vec::new(),
        Err(err) => return Err(folder_failed(&err, "ossec.conf")),
    };
    // Only the first ones are recorded; the job's answer says so
    let note = if servers.len() > text::MAX_SERVERS {
        let named = servers.len();
        servers.truncate(text::MAX_SERVERS);
        format!(
            " The agent's configuration names {named} managers; an isolation keeps the first {} reachable.",
            text::MAX_SERVERS
        )
    } else {
        String::new()
    };
    if servers.is_empty() {
        return Err((
            "error",
            "config_failed",
            "The agent's configuration names no manager (a <server> with an address NeoDesk takes). Nothing was changed."
                .to_owned(),
        ));
    }
    Ok((servers, note))
}

/// Whether manage may take the agent whose `client.keys` says `keys`: it
/// must name the job's agent with a key, and NeoDesk's state must name no
/// other connection or agent. Gives the key's fingerprint.
fn manage_record(state: Option<&Managed>, keys: &Keys, job: &Job) -> Result<String, Outcome> {
    let Some(agent_id) = keys.agent_id.as_deref() else {
        return Err((
            "error",
            "agent_missing",
            "The agent here has no key (client.keys names no agent).".to_owned(),
        ));
    };
    if agent_id != job.agent_id {
        return Err((
            "error",
            "agent_managed_elsewhere",
            format!(
                "The agent here is agent {agent_id}, not agent {}. Nothing was changed.",
                job.agent_id
            ),
        ));
    }
    let Some(key_fp) = keys.key_fp.clone() else {
        return Err((
            "error",
            "agent_missing",
            "The agent here has no valid key in client.keys.".to_owned(),
        ));
    };
    if former(state, Some(keys), job).is_some() {
        return Ok(key_fp);
    }
    if let Some(m) = state.filter(|m| m.installed) {
        if m.connection != job.connection || m.agent_id != job.agent_id || m.key_fp != key_fp {
            return Err((
                "error",
                "agent_managed_elsewhere",
                "NeoDesk manages the agent here through another connection or registration. Nothing was changed."
                    .to_owned(),
            ));
        }
    }
    Ok(key_fp)
}

/// remove: uninstalls the agent NeoDesk manages with its configuration,
/// removes what the package left in its folder without following links,
/// then NeoDesk's state.
fn remove(
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
) -> Outcome {
    remove_at(
        &agent::paths(),
        job,
        job_deadline,
        changes,
        store,
        &agent::uninstall,
        &restart_agent,
    )
}

/// Whether NeoDesk's block in the agent's configuration names its manager.
fn block_names_manager(agent: &Agent) -> Result<bool, Outcome> {
    match agent.conf() {
        Ok(Some(conf)) => Ok(text::block_names_manager(&String::from_utf8_lossy(&conf))),
        Ok(None) => Ok(false),
        Err(err) => Err(folder_failed(&err, "ossec.conf")),
    }
}

/// Takes NeoDesk's block, policy file and record away from an agent a former
/// server only managed, and leaves the agent running with its own
/// configuration (`restart`). None for an agent NeoDesk installed, which
/// remove uninstalls.
fn release_adopted(
    paths: &agent::Paths,
    record: &Managed,
    changes: &mut Changes,
    store: &dyn StateStore,
    restart: &dyn Fn() -> Result<(), agent::Failed>,
) -> Result<Option<Outcome>, Outcome> {
    let agent = open_agent(paths, elsewhere())?;
    if block_names_manager(&agent)? {
        return Ok(None);
    }
    let failed = |why: String| -> Outcome { ("error", "config_failed", why) };
    let Some((conf, id)) = agent.conf_read().map_err(|err| folder_failed(&err, "ossec.conf"))? else {
        return Err(failed("The agent has no ossec.conf.".to_owned()));
    };
    let conf = String::from_utf8(conf)
        .map_err(|_| failed("The agent's configuration is not UTF-8 text.".to_owned()))?;
    let next = text::without_block(&conf, |found| match found {
        None => Ok(()),
        Some(found) if text::single_element(found) && agent::block_digest(found) == record.block => Ok(()),
        Some(_) => Err(text::Invalid("block_changed")),
    })
    .map_err(|_| -> Outcome {
        (
            "error",
            "block_changed",
            "NeoDesk's block in ossec.conf is not the one NeoDesk wrote. NeoDesk left the file as it is.".to_owned(),
        )
    })?;
    let staging = agent
        .staging()
        .map_err(|err| folder_failed(&err, "the staging folder in the agent's folder"))?;
    if agent
        .write_conf(&staging, next.as_bytes(), Some(id))
        .map_err(|err| folder_failed(&err, "ossec.conf"))?
        .is_some()
    {
        changes.add("config");
    }
    // The block named the policy file: it goes once nothing does
    if !record.policy.is_empty() {
        agent
            .remove_policy(&record.policy)
            .map_err(|err| folder_failed(&err, &record.policy))?;
    }
    // The agent reads its configuration at the start only. The record stays
    // until it runs without NeoDesk's part, so a failed job can be repeated
    restart().map_err(|f| -> Outcome { ("error", f.code, f.message) })?;
    changes.add("service");
    store
        .write(None)
        .map_err(|why| failed(format!("NeoDesk's own state can't be removed ({why}).")))?;
    Ok(Some((
        "ok",
        "",
        format!(
            "NeoDesk no longer manages the Wazuh agent here (agent {}). Someone else installed it, so it stays.",
            record.agent_id
        ),
    )))
}

/// What uninstalls the agent: agent::uninstall; the tests count calls.
type Uninstall<'a> = &'a dyn Fn(&agent::Paths, Duration) -> Result<(), agent::Failed>;
/// What restarts an agent that stays: agent::start.
type Restart<'a> = &'a dyn Fn(&agent::Paths, Deadline) -> Result<(), agent::Failed>;

/// Starts the agent again with what its configuration says now.
fn restart_agent(paths: &agent::Paths, deadline: Deadline) -> Result<(), agent::Failed> {
    agent::start(agent::service(paths, deadline) == agent::Service::Running, deadline)
}

fn remove_at(
    paths: &agent::Paths,
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
    uninstall: Uninstall,
    restart: Restart,
) -> Outcome {
    let deadline = job_deadline.minus(REPORT_RESERVE);
    if agent::is_manager(paths) {
        return (
            "error",
            "agent_not_managed",
            "A Wazuh manager is installed on this computer; NeoDesk leaves it alone.".to_owned(),
        );
    }
    let state = match read_state(store) {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    let gone = |store: &dyn StateStore| -> Outcome {
        match store.write(None) {
            Ok(()) => (
                "ok",
                "",
                "The Wazuh agent is not installed here.".to_owned(),
            ),
            Err(why) => (
                "error",
                "config_failed",
                format!(
                    "The Wazuh agent is gone, but NeoDesk's own state can't be removed ({why})."
                ),
            ),
        }
    };
    if !agent::present(paths, deadline) {
        // Gone already: only the record goes, and only when it is this
        // job's
        return match record_left(state.as_ref(), job) {
            Ok(_) => gone(store),
            Err(refused) => refused,
        };
    }
    if agent::installed(paths) {
        let keys = match Agent::open(paths) {
            Ok(Some(agent)) => match agent.keys() {
                Ok(keys) => Some(keys),
                Err(err) => return folder_failed(&err, "client.keys"),
            },
            Ok(None) => None,
            Err(err) => return folder_failed(&err, "the agent's folder"),
        };
        if let Some(record) = former(state.as_ref(), keys.as_ref(), job).filter(|m| m.agent_id == job.agent_id) {
            changes.1 = true;
            // A former server only managed it: NeoDesk's part goes, the
            // agent stays
            match release_adopted(paths, record, changes, store, &|| restart(paths, deadline)) {
                Ok(None) => {}
                Ok(Some(outcome)) | Err(outcome) => return outcome,
            }
        } else if let Err(refused) = record_for(state.as_ref(), keys.as_ref(), job) {
            return refused;
        }
    } else if let Err(refused) = record_left(state.as_ref(), job) {
        // The agent's program is gone (a remove that stopped half way, after
        // the package took client.keys): the record alone says what is left
        // is NeoDesk's
        return refused;
    }
    let budget = deadline.left();
    if let Err(f) = uninstall(paths, budget) {
        return ("error", f.code, f.message);
    }
    changes.add("removed");
    if agent::present(paths, deadline) {
        return (
            "error",
            "uninstall_failed",
            "The uninstall ended, but parts of the Wazuh agent are still here.".to_owned(),
        );
    }
    match store.write(None) {
        Ok(()) => (
            "ok",
            "",
            format!("The Wazuh agent was removed (agent {}).", job.agent_id),
        ),
        Err(why) => (
            "error",
            "config_failed",
            format!(
                "The Wazuh agent was removed, but NeoDesk's own state can't be removed ({why})."
            ),
        ),
    }
}

/// upgrade: installs a newer package over the agent NeoDesk manages,
/// keeping its block and its key, and restarts it.
fn upgrade(
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
) -> Outcome {
    upgrade_at(
        &agent::paths(),
        job,
        job_deadline,
        changes,
        store,
        &System::REAL,
    )
}

fn upgrade_at(
    paths: &agent::Paths,
    job: &Job,
    job_deadline: Deadline,
    changes: &mut Changes,
    store: &dyn StateStore,
    system: &System,
) -> Outcome {
    let job_started = SystemTime::now();
    let deadline = job_deadline.minus(REPORT_RESERVE);
    let Some(manager) = job.manager.as_ref() else {
        return (
            "error",
            "invalid_job",
            "The job names no manager.".to_owned(),
        );
    };
    if agent::is_manager(paths) {
        return (
            "error",
            "agent_not_managed",
            "A Wazuh manager is installed on this computer; NeoDesk leaves it alone.".to_owned(),
        );
    }
    let state = match read_state(store) {
        Ok(state) => state,
        Err(outcome) => return outcome,
    };
    let missing = || -> Outcome {
        (
            "error",
            "agent_missing",
            "No Wazuh agent is installed here.".to_owned(),
        )
    };
    if !agent::installed(paths) {
        return match record_named(state.as_ref(), job) {
            Ok(_) => missing(),
            Err(refused) => refused,
        };
    }
    let agent = match open_agent(paths, missing()) {
        Ok(agent) => agent,
        Err(outcome) => return outcome,
    };
    let keys = match agent.keys() {
        Ok(keys) => keys,
        Err(err) => return folder_failed(&err, "client.keys"),
    };
    let record = match record_for(state.as_ref(), Some(&keys), job) {
        Ok(record) => record.clone(),
        Err(refused) => return refused,
    };
    let version = match installed_version_of(&agent, manager.version) {
        Ok(version) => version,
        Err(refused) => return refused,
    };
    let package = match pick_package(job, manager) {
        Ok(package) => package,
        Err(outcome) => return outcome,
    };
    if version >= package.version {
        return (
            "ok",
            "",
            format!("The Wazuh agent is at {version} already; nothing changed."),
        );
    }
    drop(agent);
    let installed = match (system.install)(package, manager, false, deadline) {
        Ok(installed) => installed,
        Err(outcome) => return outcome,
    };
    if installed.restart_pending {
        return (
            "error",
            "install_failed",
            format!(
                "The package {} is installed, but a restart of Windows is needed before the agent runs it. NeoDesk didn't restart the agent.",
                package.version
            ),
        );
    }
    let unchanged = |what: &str| -> Outcome {
        (
            "error",
            if what == "client.keys" {
                "file_changed"
            } else {
                "block_changed"
            },
            format!(
                "The package {} is installed, but {what} is not the one NeoDesk recorded. NeoDesk didn't restart the agent (Wazuh's Linux packages restart an agent that was running).",
                package.version
            ),
        )
    };
    let agent = match open_agent(
        paths,
        (
            "error",
            "install_failed",
            "The agent's folder is gone after the upgrade.".to_owned(),
        ),
    ) {
        Ok(agent) => agent,
        Err(outcome) => return outcome,
    };
    // The block and the key must be the recorded ones still
    let block_digest = agent
        .conf()
        .ok()
        .flatten()
        .and_then(|conf| String::from_utf8(conf).ok())
        .and_then(|conf| {
            let (start, end) = text::find_block(&conf).ok()??;
            Some(agent::block_digest(&conf[start..end]))
        });
    if block_digest.as_deref() != Some(record.block.as_str()) {
        return unchanged("NeoDesk's block in ossec.conf");
    }
    match agent.keys() {
        Ok(keys) if record.matches(&keys) => {}
        _ => return unchanged("client.keys"),
    }
    // Upgraded only when the agent is at the package's version
    if let Err(outcome) = upgraded_to(agent.version(), package.version) {
        return outcome;
    }
    changes.add("upgraded");
    let staging = match agent.staging() {
        Ok(staging) => staging,
        Err(err) => return folder_failed(&err, "the staging folder in the agent's folder"),
    };
    if let Err(outcome) = rights_right(&agent, &staging, true, changes) {
        return outcome;
    }
    if let Err((status, code, why)) =
        (system.connect)(&agent, paths, "its manager", job_started, changes, deadline)
    {
        return (
            status,
            code,
            format!("The Wazuh agent was upgraded to {}. {why}", package.version),
        );
    }
    let now = agent.version().map(|v| v.to_string()).unwrap_or_default();
    (
        "ok",
        "",
        format!(
            "The Wazuh agent was upgraded to {now} and is connected (agent {}).",
            record.agent_id
        ),
    )
}

/// Whether the agent is at the package's version after the installer ran:
/// a package manager that kept the old one, or files waiting for a restart,
/// is no upgrade.
fn upgraded_to(now: Option<text::Version>, want: text::Version) -> Result<(), Outcome> {
    match now {
        Some(now) if now == want => Ok(()),
        now => Err((
            "error",
            "install_failed",
            format!(
                "The installer ended, but the agent is at {}, not {want}.",
                now.map(|v| v.to_string())
                    .unwrap_or_else(|| "an unreadable version".to_owned()),
            ),
        )),
    }
}

/// The installed agent's version, refused when it can't be read (it could
/// be newer than the package, and no install may downgrade it) or is
/// newer than the manager.
fn installed_version_of(agent: &Agent, manager: text::Version) -> Result<text::Version, Outcome> {
    let Some(version) = agent.version() else {
        return Err((
            "error",
            "version_unreadable",
            "The installed agent's version can't be read. Nothing was changed.".to_owned(),
        ));
    };
    if version > manager {
        return Err((
            "error",
            "agent_newer_than_manager",
            format!("The agent here ({version}) is newer than the manager ({manager})."),
        ));
    }
    Ok(version)
}

/// What a job's writes replaced, to put it back after a failure: per
/// file the earlier bytes (None: no file) and the file this job wrote.
struct Undo {
    policy: Option<(String, Option<Vec<u8>>, agent::FileId)>,
    conf: Option<(Option<Vec<u8>>, agent::FileId)>,
    keys: Option<(Option<Vec<u8>>, agent::FileId)>,
}

impl Undo {
    /// Puts the earlier files back, each only while its name still holds
    /// the file this job wrote, in the opposite order of the writes. Names
    /// what couldn't be put back.
    fn restore(mut self, agent: &Agent, staging: &agent::Staging) -> Result<(), String> {
        let mut failed = Vec::new();
        if let Some((old, written)) = self.keys.take() {
            let mut old = old;
            if agent
                .put_back(staging, "client.keys", old.as_deref(), written)
                .is_err()
            {
                failed.push("client.keys".to_owned());
            }
            if let Some(bytes) = old.as_mut() {
                bytes.iter_mut().for_each(|b| *b = 0);
            }
        }
        if let Some((old, written)) = self.conf.take() {
            if agent
                .put_back(staging, "ossec.conf", old.as_deref(), written)
                .is_err()
            {
                failed.push("ossec.conf".to_owned());
            }
        }
        if let Some((name, old, written)) = self.policy.take() {
            if agent
                .put_back(staging, &name, old.as_deref(), written)
                .is_err()
            {
                failed.push(name);
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join(" and "))
        }
    }
}

impl Drop for Undo {
    fn drop(&mut self) {
        if let Some((Some(old), _)) = self.keys.as_mut() {
            old.iter_mut().for_each(|b| *b = 0);
        }
    }
}

/// `outcome` after putting the earlier files back; a rollback that fails
/// is an outcome of its own, `rollback_failed`.
fn undone(undo: Undo, agent: &Agent, staging: &agent::Staging, outcome: Outcome) -> Outcome {
    match undo.restore(agent, staging) {
        Ok(()) if outcome.1 == "not_connected" => (
            outcome.0,
            outcome.1,
            format!("{} The earlier configuration was put back.", outcome.2),
        ),
        Ok(()) => outcome,
        Err(what) => (
            "error",
            "rollback_failed",
            format!(
                "{} Putting back the earlier {what} failed as well: the agent's files may hold this job's version.",
                outcome.2
            ),
        ),
    }
}

/// What a job writes into the agent's folder.
struct Writes<'a> {
    block: &'a text::Block,
    /// The line of `client.keys`; None leaves the file as it is (manage)
    keys_line: Option<&'a [u8]>,
    /// The policy file the block names
    policy: Option<&'a job::Policy>,
    /// The digest of the block NeoDesk wrote before; None: there must be
    /// none
    expect_block: Option<&'a str>,
}

/// Writes the policy file, NeoDesk's block and `client.keys`, in that
/// order (the configuration never names a policy that isn't there), each
/// only when it changes and only while its name still holds the file that
/// was read. Everything is read and checked before the first write: the
/// block found must be the one NeoDesk wrote. A failed write puts back
/// what was written before it. Gives the undo and the block's text as
/// written.
fn write_files(
    agent: &Agent,
    staging: &agent::Staging,
    w: &Writes,
    changes: &mut Changes,
) -> Result<(Undo, String), Outcome> {
    let (conf, conf_id) = match agent.conf_read() {
        Ok(Some(conf)) => conf,
        Ok(None) => {
            return Err((
                "error",
                "config_failed",
                "The agent has no ossec.conf.".to_owned(),
            ))
        }
        Err(err) => return Err(folder_failed(&err, "ossec.conf")),
    };
    let Ok(conf_text) = std::str::from_utf8(&conf) else {
        return Err((
            "error",
            "config_failed",
            "The agent's configuration is not UTF-8 text.".to_owned(),
        ));
    };
    let expect_block = w.expect_block;
    let ours = |found: Option<&str>| match (found, expect_block) {
        (None, None) => Ok(()),
        (Some(found), Some(digest))
            if text::single_element(found) && agent::block_digest(found) == digest =>
        {
            Ok(())
        }
        _ => Err(text::Invalid("block_changed")),
    };
    let (next_conf, block_text) =
        match text::with_block(conf_text, w.block, ours, agent::MAX_CONF as usize) {
            Ok(done) => done,
            Err(text::Invalid("block_changed")) => {
                return Err((
                    "error",
                    "block_changed",
                    "NeoDesk's block in ossec.conf is not the one NeoDesk wrote. NeoDesk left the file as it is."
                        .to_owned(),
                ))
            }
            Err(text::Invalid(what)) => {
                return Err((
                    "error",
                    "config_failed",
                    format!("NeoDesk's block can't be written ({what}). Nothing was changed."),
                ))
            }
        };
    let old_policy = match w.policy {
        Some(p) => match agent.policy_read(&p.name) {
            Ok(read) => Some(read),
            Err(err) => return Err(folder_failed(&err, &p.name)),
        },
        None => None,
    };
    let (old_keys, keys_id) = match w.keys_line {
        None => (None, None),
        Some(_) => match agent.keys_read() {
            Ok(Some((bytes, id))) => (Some(bytes), Some(id)),
            Ok(None) => (None, None),
            Err(err) => return Err(folder_failed(&err, "client.keys")),
        },
    };
    let mut old_keys = old_keys;
    let wipe_old_keys = |old: &mut Option<Vec<u8>>| {
        if let Some(bytes) = old.as_mut() {
            bytes.iter_mut().for_each(|b| *b = 0);
        }
    };
    let mut undo = Undo {
        policy: None,
        conf: None,
        keys: None,
    };
    let write_failed = |err: &std::io::Error, what: &str| -> Outcome {
        match agent::folder_code(err) {
            "file_changed" => (
                "error",
                "file_changed",
                format!("{what} changed while NeoDesk was writing it. NeoDesk left it as it is."),
            ),
            "agent_folder_unsafe" => folder_failed(err, what),
            _ => (
                "error",
                if what == "client.keys" {
                    "keys_failed"
                } else {
                    "config_failed"
                },
                format!("{what} can't be written: {}", err.kind()),
            ),
        }
    };
    if let (Some(p), Some((old, old_id))) = (w.policy, old_policy) {
        match agent.write_policy(staging, &p.name, p.content.as_bytes(), old_id) {
            Ok(Some(written)) => {
                undo.policy = Some((p.name.clone(), old, written));
                changes.add("config");
            }
            Ok(None) => {}
            Err(err) => {
                wipe_old_keys(&mut old_keys);
                return Err(write_failed(&err, &p.name));
            }
        }
    }
    {
        // Unchanged text is still put right when its owner or mode isn't
        let conf_next = next_conf.as_ref().map_or(&conf[..], |t| t.as_bytes());
        match agent.write_conf(staging, conf_next, Some(conf_id)) {
            Ok(Some(written)) => {
                undo.conf = Some((Some(conf.clone()), written));
                changes.add("config");
            }
            Ok(None) => {}
            Err(err) => {
                wipe_old_keys(&mut old_keys);
                let outcome = write_failed(&err, "ossec.conf");
                return Err(undone(undo, agent, staging, outcome));
            }
        }
    }
    if let Some(line) = w.keys_line {
        match agent.write_keys(staging, line, keys_id) {
            Ok(Some(written)) => {
                undo.keys = Some((old_keys.take(), written));
                changes.add("keys");
            }
            Ok(None) => {}
            Err(err) => {
                wipe_old_keys(&mut old_keys);
                let outcome = write_failed(&err, "client.keys");
                return Err(undone(undo, agent, staging, outcome));
            }
        }
    }
    wipe_old_keys(&mut old_keys);
    Ok((undo, block_text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn ensure_job() -> Value {
        json!({
            "v": 1, "action": "ensure", "connection": "conn-1", "ref": "r1",
            "manager": {"address": "wazuh.example.com", "version": "4.14.11"},
            "packages": [{"os": "linux", "arch": "x86_64", "format": "deb", "version": "4.14.11",
                "url": "https://packages.wazuh.com/x.deb", "sha512": "ab".repeat(64)}],
            "labels": {"neodesk.device_id": "123"},
            "enrolment": {"agent_id": "017", "agent_name": "pc-123", "key": "0f".repeat(32)}
        })
    }

    #[test]
    fn an_unprivileged_ensure_changes_nothing_and_says_why() {
        let job = job::parse(&ensure_job()).unwrap();
        let (status, result) = execute(5, &job, Duration::from_secs(60), false);
        assert_eq!(status, "permission_denied");
        assert_eq!(result["code"], "not_elevated");
        assert_eq!(result["changes"], json!([]));
        assert_eq!(result["snapshot"]["kind"], "wazuh_agent");
        assert_eq!(result["wazuh_agent"]["v"], 1);
        assert!(
            !result.to_string().contains(&"0f".repeat(32)),
            "the key is in the result"
        );
    }

    #[test]
    fn a_client_with_full_rights_takes_the_job_where_wazuh_has_an_agent() {
        for os in ["linux", "windows", "macos"] {
            assert!(announced(os, true), "{os}");
            assert!(!announced(os, false), "{os}");
            assert!(refusal(os, true).is_none(), "{os}");
            assert_eq!(refusal(os, false).unwrap().1, "not_elevated", "{os}");
        }
        assert!(!announced("freebsd", true));
        let (status, code, _) = refusal("freebsd", true).unwrap();
        assert_eq!((status, code), ("unsupported", "unsupported_os"));
    }

    #[test]
    fn report_runs_anywhere_and_holds_every_member() {
        let job = job::parse(&json!({"v": 1, "action": "report"})).unwrap();
        let (status, result) = execute(6, &job, Duration::from_secs(30), false);
        assert_eq!(status, "ok");
        let report = &result["wazuh_agent"];
        for member in [
            "supported",
            "readable",
            "installed",
            "managed",
            "version",
            "agent_id",
            "key_fp",
            "manager",
            "service",
            "state",
            "last_keepalive",
            "last_ack",
            "error",
            "policy",
            "servers",
        ] {
            assert!(report.get(member).is_some(), "{member} is missing");
        }
        assert_eq!(result["snapshot"]["data"], *report);
    }

    fn fp(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn keys(id: &str, key_fp: &str) -> Keys {
        Keys {
            agent_id: (!id.is_empty()).then(|| id.to_owned()),
            key_fp: (!key_fp.is_empty()).then(|| key_fp.to_owned()),
        }
    }

    fn managed(connection: &str, id: &str, key_fp: &str) -> Managed {
        Managed {
            connection: connection.to_owned(),
            manager_address: "wazuh.example.com".to_owned(),
            manager_port: 1514,
            agent_id: id.to_owned(),
            key_fp: key_fp.to_owned(),
            block: fp('d'),
            installed: true,
            policy: String::new(),
            servers: vec![server("wazuh.example.com", 1514, false)],
        }
    }

    fn server(address: &str, port: u16, udp: bool) -> text::Server {
        text::Server {
            address: address.to_owned(),
            port,
            udp,
        }
    }

    #[test]
    fn only_an_agent_of_neodesks_own_finished_install_is_changed() {
        let mine = managed("conn-1", "017", &fp('a'));
        let here = keys("017", &fp('a'));
        let job = job::parse(&ensure_job()).unwrap();
        assert!(ownership(Some(&mine), &here, &mine, &job, || Ok(true)).is_ok());
        let code = |state: Option<&Managed>, k: &Keys, want: &Managed| {
            ownership(state, k, want, &job, || Ok(true)).unwrap_err().1
        };
        assert_eq!(code(None, &here, &mine), "agent_not_managed");
        // A record without a finished install proves nothing
        let unfinished = Managed {
            installed: false,
            ..mine.clone()
        };
        assert_eq!(code(Some(&unfinished), &here, &mine), "agent_not_managed");
        // Another connection, manager or registration in the job
        for want in [
            managed("conn-2", "017", &fp('a')),
            Managed {
                manager_address: "other.example.com".to_owned(),
                ..mine.clone()
            },
            Managed {
                manager_port: 1515,
                ..mine.clone()
            },
            managed("conn-1", "018", &fp('a')),
            managed("conn-1", "017", &fp('b')),
        ] {
            assert_eq!(
                code(Some(&mine), &here, &want),
                "agent_managed_elsewhere",
                "{want:?}"
            );
        }
        // client.keys holds another agent or key than the record
        for found in [keys("018", &fp('a')), keys("017", &fp('b')), keys("", "")] {
            assert_eq!(
                code(Some(&mine), &found, &mine),
                "agent_managed_elsewhere",
                "{found:?}"
            );
        }
    }

    fn action(action: &str, connection: &str, agent_id: &str) -> Job {
        job::parse(
            &json!({"v": 1, "action": action, "connection": connection, "agent_id": agent_id,
            "manager": {"address": "wazuh.example.com", "version": "4.14.11"},
            "packages": [{"os": "linux", "arch": "x86_64", "format": "deb", "version": "4.14.11",
                "url": "https://packages.wazuh.com/x.deb", "sha512": "ab".repeat(64)}],
            "labels": {"neodesk.device_id": "123"}}),
        )
        .unwrap()
    }

    #[test]
    fn remove_and_upgrade_change_only_the_agent_of_this_connections_record() {
        let mine = managed("conn-1", "017", &fp('a'));
        let here = keys("017", &fp('a'));
        let job = action("remove", "conn-1", "017");
        assert_eq!(record_for(Some(&mine), Some(&here), &job).unwrap(), &mine);
        let code = |state: Option<&Managed>, k: Option<&Keys>, job: &Job| {
            record_for(state, k, job).unwrap_err().1
        };
        // No record, an unfinished one, one of another connection
        assert_eq!(code(None, Some(&here), &job), "agent_not_managed");
        let unfinished = Managed {
            installed: false,
            ..mine.clone()
        };
        assert_eq!(
            code(Some(&unfinished), Some(&here), &job),
            "agent_not_managed"
        );
        assert_eq!(
            code(
                Some(&mine),
                Some(&here),
                &action("upgrade", "conn-2", "017")
            ),
            "agent_not_managed"
        );
        // The record or client.keys names another agent or key
        assert_eq!(
            code(Some(&mine), Some(&here), &action("remove", "conn-1", "018")),
            "agent_managed_elsewhere"
        );
        for found in [keys("018", &fp('a')), keys("017", &fp('b')), keys("", "")] {
            assert_eq!(
                code(Some(&mine), Some(&found), &job),
                "agent_managed_elsewhere",
                "{found:?}"
            );
        }
        assert_eq!(code(Some(&mine), None, &job), "agent_managed_elsewhere");
        // A gone agent needs the record only
        assert!(record_named(Some(&mine), &job).is_ok());
    }

    #[test]
    fn manage_takes_only_the_named_agent_and_no_one_elses_record() {
        let job = action("manage", "conn-1", "017");
        let here = keys("017", &fp('a'));
        assert_eq!(manage_record(None, &here, &job).unwrap(), fp('a'));
        let code = |state: Option<&Managed>, k: &Keys| manage_record(state, k, &job).unwrap_err().1;
        assert_eq!(code(None, &keys("", "")), "agent_missing");
        assert_eq!(code(None, &keys("017", "")), "agent_missing");
        assert_eq!(
            code(None, &keys("018", &fp('a'))),
            "agent_managed_elsewhere"
        );
        // A record of this connection and agent: the job only checks
        let mine = managed("conn-1", "017", &fp('a'));
        assert_eq!(manage_record(Some(&mine), &here, &job).unwrap(), fp('a'));
        for other in [
            managed("conn-2", "017", &fp('a')),
            managed("conn-1", "018", &fp('a')),
            managed("conn-1", "017", &fp('b')),
        ] {
            assert_eq!(
                code(Some(&other), &here),
                "agent_managed_elsewhere",
                "{other:?}"
            );
        }
        // A record without a finished install proves nothing either way
        let unfinished = Managed {
            installed: false,
            ..managed("conn-2", "017", &fp('a'))
        };
        assert!(manage_record(Some(&unfinished), &here, &job).is_ok());
    }

    #[test]
    fn the_state_file_takes_only_its_own_form() {
        let mine = managed("conn-1", "017", &fp('a'));
        assert_eq!(Managed::parse(&mine.json()), Some(mine.clone()));
        for bad in [
            managed("", "017", &fp('a')),
            managed("conn 1", "017", &fp('a')),
            managed("conn-1", "017", ""),
            managed("conn-1", "", &fp('a')),
            managed("conn-1", "", ""),
            managed("conn-1", "17", &fp('a')),
            managed("conn-1", "017", &fp('A')),
            Managed {
                block: String::new(),
                ..mine.clone()
            },
            Managed {
                manager_address: "bad host".to_owned(),
                ..mine.clone()
            },
            Managed {
                manager_port: 0,
                ..mine.clone()
            },
        ] {
            assert_eq!(Managed::parse(&bad.json()), None, "{bad:?}");
        }
        // The managers, one to four of them, each a valid one
        let two = Managed {
            servers: vec![
                server("10.0.0.7", 1515, true),
                server("wazuh-2.lan", 1514, false),
            ],
            ..mine.clone()
        };
        assert_eq!(Managed::parse(&two.json()), Some(two.clone()));
        assert!(String::from_utf8(two.json())
            .unwrap()
            .contains(r#"{"address":"10.0.0.7","port":1515,"protocol":"udp"}"#));
        for servers in [
            vec![],
            vec![server("10.0.0.1", 1514, false); 5],
            vec![server("a b", 1514, false)],
            vec![server("10.0.0.1", 0, false)],
        ] {
            let bad = Managed {
                servers: servers.clone(),
                ..mine.clone()
            };
            assert_eq!(Managed::parse(&bad.json()), None, "{servers:?}");
        }
        let odd_protocol = String::from_utf8(mine.json())
            .unwrap()
            .replace(r#""protocol":"tcp""#, r#""protocol":"sctp""#);
        assert_eq!(Managed::parse(odd_protocol.as_bytes()), None);
        // The policy NeoDesk placed, by a name of its own
        let with_policy = Managed {
            policy: "neodesk-client.yml".to_owned(),
            ..mine.clone()
        };
        assert_eq!(Managed::parse(&with_policy.json()), Some(with_policy));
        let bad_policy = Managed {
            policy: "../ossec.conf".to_owned(),
            ..mine.clone()
        };
        assert_eq!(Managed::parse(&bad_policy.json()), None);
        assert!(!String::from_utf8(mine.json()).unwrap().contains("policy"));
        // The form of the earlier version is no record
        assert_eq!(
            Managed::parse(br#"{"v":1,"connection":"c","agent_id":"","key_fp":""}"#),
            None
        );
        assert_eq!(Managed::parse(b"not json"), None);
    }

    /// NeoDesk's state in memory, failing writes on request.
    struct MemoryState {
        state: RefCell<Option<Managed>>,
        fail_writes: bool,
    }

    impl StateStore for MemoryState {
        fn read(&self) -> Result<Option<Managed>, String> {
            Ok(self.state.borrow().clone())
        }
        fn write(&self, state: Option<&Managed>) -> Result<(), String> {
            if self.fail_writes {
                return Err("refused".to_owned());
            }
            *self.state.borrow_mut() = state.cloned();
            Ok(())
        }
    }

    #[test]
    fn a_failed_ensure_removes_a_record_without_a_finished_install() {
        let mine = managed("conn-1", "017", &fp('a'));
        let store = MemoryState {
            state: RefCell::new(Some(mine.clone())),
            fail_writes: false,
        };
        forget_unfinished(&store);
        assert_eq!(*store.state.borrow(), Some(mine.clone()));
        *store.state.borrow_mut() = Some(Managed {
            installed: false,
            ..mine
        });
        forget_unfinished(&store);
        assert_eq!(*store.state.borrow(), None);
    }

    #[cfg(target_os = "linux")]
    struct Fake {
        root: std::path::PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Looking for NeoDesk's record, which happens again and again, doesn't
    /// make the folder that went with the agent.
    #[test]
    fn looking_for_the_record_makes_no_folder() {
        let dir = std::env::temp_dir().join(format!(
            "neodesk-wazuh-none-{}",
            uuid::Uuid::new_v4().simple()
        ));
        assert_eq!(StateFolder::read_at(&dir).map(|m| m.is_none()), Ok(true));
        assert_eq!(StateFolder::forget_at(&dir), Ok(()));
        assert!(!dir.exists());
    }

    /// An agent's folder with a stock ossec.conf and an old key.
    #[cfg(target_os = "linux")]
    fn fake_agent() -> (Fake, agent::Paths) {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "neodesk-wazuh-mod-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("ossec/etc")).unwrap();
        for dir in ["", "ossec"] {
            std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(0o750))
                .unwrap();
        }
        std::fs::write(
            root.join("ossec/etc/ossec.conf"),
            b"<ossec_config>\n</ossec_config>\n",
        )
        .unwrap();
        std::fs::write(
            root.join("ossec/etc/client.keys"),
            format!("016 old any {}\n", "1".repeat(64)),
        )
        .unwrap();
        let paths = agent::test_paths(&root);
        (Fake { root }, paths)
    }

    #[cfg(target_os = "linux")]
    fn block() -> text::Block {
        text::Block {
            address: "wazuh.example.com".to_owned(),
            port: 1514,
            protocol: "tcp".to_owned(),
            server: true,
            labels: ["123".to_owned(), String::new(), String::new()],
            audit_file: None,
            policy: None,
        }
    }

    /// write_files with a block, a keys line and a policy.
    #[cfg(target_os = "linux")]
    fn wf(
        agent: &Agent,
        staging: &agent::Staging,
        block: &text::Block,
        keys_line: Option<&[u8]>,
        expect_block: Option<&str>,
        changes: &mut Changes,
    ) -> Result<(Undo, String), Outcome> {
        write_files(
            agent,
            staging,
            &Writes {
                block,
                keys_line,
                policy: None,
                expect_block,
            },
            changes,
        )
    }

    #[cfg(target_os = "linux")]
    fn read(paths: &agent::Paths, name: &str) -> Vec<u8> {
        std::fs::read(paths.dir.join("etc").join(name)).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_step_puts_the_earlier_key_and_configuration_back() {
        let (fake, paths) = fake_agent();
        let conf_before = read(&paths, "ossec.conf");
        let keys_before = read(&paths, "client.keys");
        let agent = Agent::open(&paths).unwrap().unwrap();
        let staging = agent.staging().unwrap();
        let line = format!("017 pc-123 any {}\n", "0f".repeat(32));
        let mut changes = Changes::default();
        let (undo, text) = wf(
            &agent,
            &staging,
            &block(),
            Some(line.as_bytes()),
            None,
            &mut changes,
        )
        .unwrap();
        assert_eq!(changes.0, ["config", "keys"]);
        assert_eq!(read(&paths, "client.keys"), line.as_bytes());
        // A later step fails: both files come back, the outcome stays
        let outcome = undone(
            undo,
            &agent,
            &staging,
            ("error", "not_connected", "x".to_owned()),
        );
        assert_eq!(outcome.1, "not_connected");
        assert!(outcome.2.ends_with("put back."), "{}", outcome.2);
        assert_eq!(read(&paths, "ossec.conf"), conf_before);
        assert_eq!(read(&paths, "client.keys"), keys_before);
        // Written again; a second run with the block's digest writes nothing
        let mut changes = Changes::default();
        drop(
            wf(
                &agent,
                &staging,
                &block(),
                Some(line.as_bytes()),
                None,
                &mut changes,
            )
            .unwrap(),
        );
        let digest = agent::block_digest(&text);
        let mut again = Changes::default();
        drop(
            wf(
                &agent,
                &staging,
                &block(),
                Some(line.as_bytes()),
                Some(&digest),
                &mut again,
            )
            .unwrap(),
        );
        assert!(again.0.is_empty(), "{:?}", again.0);
        // The same text with other rights is put right
        use std::os::unix::fs::PermissionsExt;
        let conf_path = paths.dir.join("etc/ossec.conf");
        std::fs::set_permissions(&conf_path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let mut fixed = Changes::default();
        drop(
            wf(
                &agent,
                &staging,
                &block(),
                Some(line.as_bytes()),
                Some(&digest),
                &mut fixed,
            )
            .unwrap(),
        );
        assert_eq!(fixed.0, ["config"]);
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::metadata(&conf_path).unwrap().mode() & 0o7777,
            0o660
        );
        drop(fake);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn manage_writes_its_block_and_policy_and_never_the_key() {
        use std::os::unix::fs::MetadataExt;
        let (_fake, paths) = fake_agent();
        let keys_before = read(&paths, "client.keys");
        let agent = Agent::open(&paths).unwrap().unwrap();
        let staging = agent.staging().unwrap();
        let policy = job::Policy {
            name: "neodesk-client.yml".to_owned(),
            content: "policy:\n  id: neodesk_client\n".to_owned(),
        };
        let mut b = block();
        b.server = false;
        b.policy = Some(
            agent::policy_path(&paths, &policy.name)
                .to_string_lossy()
                .to_string(),
        );
        let writes = |expect: Option<&'static str>| Writes {
            block: &b,
            keys_line: None,
            policy: Some(&policy),
            expect_block: expect,
        };
        let mut changes = Changes::default();
        let (undo, text) = write_files(&agent, &staging, &writes(None), &mut changes).unwrap();
        assert_eq!(changes.0, ["config"]);
        assert_eq!(
            read(&paths, "client.keys"),
            keys_before,
            "client.keys changed"
        );
        let conf = String::from_utf8(read(&paths, "ossec.conf")).unwrap();
        assert!(!text.contains("<server>") && conf.contains(&text));
        assert!(text.contains("/etc/neodesk-client.yml</policy>"), "{text}");
        assert_eq!(
            read(&paths, "neodesk-client.yml"),
            policy.content.as_bytes()
        );
        let meta = std::fs::metadata(paths.dir.join("etc/neodesk-client.yml")).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o640);
        // A failure after it: the configuration comes back, the policy goes
        let outcome = undone(
            undo,
            &agent,
            &staging,
            ("error", "not_connected", "x".to_owned()),
        );
        assert_eq!(outcome.1, "not_connected");
        assert_eq!(
            read(&paths, "ossec.conf"),
            b"<ossec_config>\n</ossec_config>\n"
        );
        assert!(
            !paths.dir.join("etc/neodesk-client.yml").exists(),
            "the policy stays"
        );
        // Written again; a second run with the block's digest writes nothing
        let mut changes = Changes::default();
        drop(write_files(&agent, &staging, &writes(None), &mut changes).unwrap());
        let digest: &'static str = Box::leak(agent::block_digest(&text).into_boxed_str());
        let mut again = Changes::default();
        drop(write_files(&agent, &staging, &writes(Some(digest)), &mut again).unwrap());
        assert!(again.0.is_empty(), "{:?}", again.0);
        // A policy someone changed is put back as the job has it
        std::fs::write(paths.dir.join("etc/neodesk-client.yml"), b"policy: other\n").unwrap();
        let mut fixed = Changes::default();
        drop(write_files(&agent, &staging, &writes(Some(digest)), &mut fixed).unwrap());
        assert_eq!(fixed.0, ["config"]);
        assert_eq!(
            read(&paths, "neodesk-client.yml"),
            policy.content.as_bytes()
        );
        // The policy of an earlier job goes once a job names another
        let before = Managed {
            policy: "neodesk-client.yml".to_owned(),
            ..managed("conn-1", "016", &fp('a'))
        };
        forget_old_policy(
            &agent,
            Some(&before),
            &Managed {
                policy: "neodesk-other.yml".to_owned(),
                ..before.clone()
            },
        );
        assert!(!paths.dir.join("etc/neodesk-client.yml").exists());
    }

    /// manage records the managers the agent's own configuration names,
    /// not the job's: another address, port and protocol, all of them, and
    /// refuses an agent whose configuration names none.
    #[cfg(target_os = "linux")]
    #[test]
    fn manage_records_the_managers_the_agent_really_uses() {
        let (_fake, paths) = fake_agent();
        let conf = paths.dir.join("etc/ossec.conf");
        let agent = Agent::open(&paths).unwrap().unwrap();
        std::fs::write(
            &conf,
            "<ossec_config><client><server><address>10.0.0.7</address><port>1515</port><protocol>udp</protocol></server></client></ossec_config>\n",
        )
        .unwrap();
        // The job says wazuh.example.com:1514 over TCP
        assert_eq!(
            agent_servers(&agent).unwrap().0,
            vec![server("10.0.0.7", 1515, true)]
        );
        std::fs::write(
            &conf,
            "<ossec_config><client><server><address>10.0.0.7</address></server><server><address>10.0.0.8</address><protocol>tcp</protocol></server></client></ossec_config>\n",
        )
        .unwrap();
        assert_eq!(
            agent_servers(&agent).unwrap().0,
            vec![
                server("10.0.0.7", 1514, false),
                server("10.0.0.8", 1514, false)
            ]
        );
        // More than four: the first four, and the answer says so
        let six: String = (1..=6)
            .map(|n| format!("<server><address>10.0.1.{n}</address></server>"))
            .collect();
        std::fs::write(
            &conf,
            format!("<ossec_config><client>{six}</client></ossec_config>\n"),
        )
        .unwrap();
        let (four, note) = agent_servers(&agent).unwrap();
        assert_eq!(four.len(), 4);
        assert_eq!(four[3].address, "10.0.1.4");
        assert!(note.contains("names 6 managers"), "{note}");
        std::fs::write(&conf, "<ossec_config>\n</ossec_config>\n").unwrap();
        assert_eq!(agent_servers(&agent).unwrap_err().1, "config_failed");
        // The report names what the record keeps reachable, only while
        // the record is the agent's
        std::fs::create_dir_all(paths.dir.join("bin")).unwrap();
        std::fs::write(paths.dir.join("bin/wazuh-agentd"), b"").unwrap();
        let old_fp = agent::key_fingerprint("1".repeat(64).as_bytes());
        let deadline = Deadline::after(Duration::from_secs(30));
        let mine = Managed {
            servers: vec![server("10.0.0.7", 1515, true)],
            ..managed("conn-1", "016", &old_fp)
        };
        let report = agent::read_report(&paths, Some(&mine), deadline).json();
        assert_eq!(
            report["servers"],
            json!([{"address": "10.0.0.7", "port": 1515, "protocol": "udp"}])
        );
        let other = managed("conn-1", "016", &fp('b'));
        assert_eq!(
            agent::read_report(&paths, Some(&other), deadline).json()["servers"],
            json!([])
        );
        // The report names the policy file NeoDesk's record names, "" for
        // none, so the server can see a policy it should replace or remove
        assert_eq!(report["policy"], json!(""));
        let with_policy = Managed {
            policy: "neodesk-client-1a2b3c4d.yml".to_owned(),
            ..mine.clone()
        };
        assert_eq!(
            agent::read_report(&paths, Some(&with_policy), deadline).json()["policy"],
            json!("neodesk-client-1a2b3c4d.yml")
        );
        assert_eq!(
            agent::read_report(&paths, None, deadline).json()["policy"],
            json!("")
        );
    }

    /// A second manage of an agent NeoDesk took over, carrying another
    /// policy (the rollout sends it when the policy changed): the block
    /// names the new file, the new file is there and the old one is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_manage_with_another_policy_replaces_it() {
        let (_fake, paths) = fake_agent();
        let agent = Agent::open(&paths).unwrap().unwrap();
        let staging = agent.staging().unwrap();
        let policy = |name: &str, text: &str| job::Policy {
            name: name.to_owned(),
            content: text.to_owned(),
        };
        let (old, new) = (
            policy(
                "neodesk-client-1a2b3c4d.yml",
                "policy:\n  id: neodesk_client\n# 1.6.0\n",
            ),
            policy(
                "neodesk-client-5e6f7a8b.yml",
                "policy:\n  id: neodesk_client\n# 1.6.1\n",
            ),
        );
        let block_for = |p: &job::Policy| {
            let mut b = block();
            b.server = false;
            b.policy = Some(
                agent::policy_path(&paths, &p.name)
                    .to_string_lossy()
                    .to_string(),
            );
            b
        };
        let first = block_for(&old);
        let mut changes = Changes::default();
        let (undo, text) = write_files(
            &agent,
            &staging,
            &Writes {
                block: &first,
                keys_line: None,
                policy: Some(&old),
                expect_block: None,
            },
            &mut changes,
        )
        .unwrap();
        drop(undo);
        let record = Managed {
            policy: old.name.clone(),
            block: agent::block_digest(&text),
            ..managed("conn-1", "016", &fp('a'))
        };
        // The second manage, with the record's block digest
        let second = block_for(&new);
        let mut changes = Changes::default();
        let (undo, text) = write_files(
            &agent,
            &staging,
            &Writes {
                block: &second,
                keys_line: None,
                policy: Some(&new),
                expect_block: Some(&record.block),
            },
            &mut changes,
        )
        .unwrap();
        drop(undo);
        assert_eq!(changes.0, ["config"]);
        let now = Managed {
            policy: new.name.clone(),
            block: agent::block_digest(&text),
            ..record.clone()
        };
        forget_old_policy(&agent, Some(&record), &now);
        let conf = String::from_utf8(read(&paths, "ossec.conf")).unwrap();
        assert!(
            conf.contains("/etc/neodesk-client-5e6f7a8b.yml</policy>"),
            "{conf}"
        );
        assert!(!conf.contains("1a2b3c4d"), "{conf}");
        assert_eq!(read(&paths, &new.name), new.content.as_bytes());
        assert!(
            !paths.dir.join("etc").join(&old.name).exists(),
            "the old policy stays"
        );
    }

    /// A fake agent with its program, version 4.14.10, and a configuration
    /// whose manager is 10.0.0.7 over UDP (the jobs name
    /// wazuh.example.com over TCP).
    #[cfg(target_os = "linux")]
    fn fake_adoptable() -> (Fake, agent::Paths) {
        let (fake, paths) = fake_agent();
        std::fs::create_dir_all(paths.dir.join("bin")).unwrap();
        std::fs::write(paths.dir.join("bin/wazuh-agentd"), b"").unwrap();
        std::fs::write(
            paths.dir.join("VERSION.json"),
            br#"{"version": "v4.14.10"}"#,
        )
        .unwrap();
        std::fs::write(
            paths.dir.join("etc/ossec.conf"),
            "<ossec_config><client><server><address>10.0.0.7</address><protocol>udp</protocol></server></client></ossec_config>\n",
        )
        .unwrap();
        (fake, paths)
    }

    #[cfg(target_os = "linux")]
    fn manage_job(policy_text: &str) -> Job {
        use sha2::Digest;
        let sha: String = sha2::Sha256::digest(policy_text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let name = format!("neodesk-client-{}.yml", &sha[..8]);
        job::parse(
            &json!({"v": 1, "action": "manage", "connection": "conn-1", "agent_id": "016",
            "manager": {"address": "wazuh.example.com", "version": "4.14.11"},
            "labels": {"neodesk.device_id": "123"},
            "sca_policy": {"name": name, "sha256": sha, "content": policy_text}}),
        )
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn no_system<'a>(
        connects: &'a std::cell::Cell<u32>,
        install: &'a dyn Fn(
            &job::Package,
            &job::Manager,
            bool,
            Deadline,
        ) -> Result<agent::Installed, Outcome>,
    ) -> System<'a> {
        System {
            install,
            connect: Box::leak(Box::new(
                move |_: &Agent,
                      _: &agent::Paths,
                      _: &str,
                      _: SystemTime,
                      _: &mut Changes,
                      _: Deadline| {
                    connects.set(connects.get() + 1);
                    Ok(())
                },
            )),
        }
    }

    /// The managers of an adopted agent are read once, at the adoption: a
    /// server added to its configuration later doesn't widen an isolation,
    /// while a second manage still replaces the policy.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_later_manage_keeps_the_recorded_managers() {
        let (_fake, paths) = fake_adoptable();
        let store = MemoryState {
            state: RefCell::new(None),
            fail_writes: false,
        };
        let connects = std::cell::Cell::new(0);
        let no_install =
            |_: &job::Package,
             _: &job::Manager,
             _: bool,
             _: Deadline|
             -> Result<agent::Installed, Outcome> { panic!("manage installs nothing") };
        let system = no_system(&connects, &no_install);
        let deadline = Deadline::after(Duration::from_secs(60));
        let first = manage_job("policy:\n  id: neodesk_client\n# a\n");
        let mut changes = Changes::default();
        let (status, code, _) = manage_at(&paths, &first, deadline, &mut changes, &store, &system);
        assert_eq!((status, code), ("ok", ""));
        let adopted = store.state.borrow().clone().unwrap();
        assert_eq!(adopted.servers, vec![server("10.0.0.7", 1514, true)]);
        let old = first.policy.as_ref().unwrap().name.clone();
        assert_eq!(adopted.policy, old);
        // Wazuh's account adds a manager to the configuration
        let conf = String::from_utf8(read(&paths, "ossec.conf")).unwrap();
        std::fs::write(
            paths.dir.join("etc/ossec.conf"),
            format!("<ossec_config><client><server><address>203.0.113.9</address><port>443</port></server></client></ossec_config>\n{conf}"),
        )
        .unwrap();
        let second = manage_job("policy:\n  id: neodesk_client\n# b\n");
        let mut changes = Changes::default();
        let (status, code, _) = manage_at(&paths, &second, deadline, &mut changes, &store, &system);
        assert_eq!((status, code), ("ok", ""));
        let now = store.state.borrow().clone().unwrap();
        assert_eq!(
            now.servers, adopted.servers,
            "the record's managers changed"
        );
        let new = second.policy.as_ref().unwrap().name.clone();
        assert_eq!(now.policy, new);
        assert!(paths.dir.join("etc").join(&new).exists());
        assert!(!paths.dir.join("etc").join(&old).exists());
    }

    /// Whose agent a take-over covers: one a former server installed. Not one
    /// without NeoDesk's record, one with another key than the record, or one
    /// the former server only managed; and nothing without the job's word.
    #[test]
    fn an_install_goes_over_a_former_servers_agent_only() {
        let theirs = managed("conn-1", "017", &fp('a'));
        let want = managed("conn-2", "003", &fp('b'));
        let here = keys("017", &fp('a'));
        let mut job = ensure_job();
        job["connection"] = json!("conn-2");
        let told = |take_over: bool| {
            let mut job = job.clone();
            job["take_over"] = json!(take_over);
            job::parse(&job).unwrap()
        };
        let code = |state: Option<&Managed>, k: &Keys, take_over: bool, installed: bool| {
            ownership(state, k, &want, &told(take_over), || Ok(installed)).map_err(|err| err.1)
        };
        assert_eq!(code(Some(&theirs), &here, true, true), Ok(()));
        assert_eq!(code(Some(&theirs), &here, false, true), Err("agent_managed_elsewhere"));
        assert_eq!(code(Some(&theirs), &here, true, false), Err("agent_not_managed"));
        assert_eq!(code(None, &here, true, true), Err("agent_not_managed"));
        assert_eq!(code(Some(&theirs), &keys("017", &fp('c')), true, true), Err("agent_managed_elsewhere"));
        // Another registration of the connection that manages it already
        let mine = managed("conn-2", "017", &fp('a'));
        assert_eq!(code(Some(&mine), &here, true, true), Err("agent_managed_elsewhere"));
    }

    /// A former server's agent with the new server's connection: manage takes
    /// the record over and keeps the managers and where they stand, remove
    /// takes NeoDesk's part away from an agent someone else installed and
    /// uninstalls one NeoDesk installed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_server_takes_a_former_servers_agent() {
        let no_install =
            |_: &job::Package,
             _: &job::Manager,
             _: bool,
             _: Deadline|
             -> Result<agent::Installed, Outcome> { panic!("manage installs nothing") };
        let deadline = Deadline::after(Duration::from_secs(60));
        let policy = "policy:\n  id: neodesk_client\n";
        let of_new = |mut job: Job| {
            job.connection = "conn-2".to_owned();
            job.take_over = true;
            job
        };
        let uninstalls = std::cell::Cell::new(0);
        for installed_by_neodesk in [false, true] {
            let (_fake, paths) = fake_adoptable();
            let before = read(&paths, "ossec.conf");
            let store = MemoryState {
                state: RefCell::new(None),
                fail_writes: false,
            };
            let connects = std::cell::Cell::new(0);
            let system = no_system(&connects, &no_install);
            let managed = |job: &Job| {
                let mut changes = Changes::default();
                let (status, code, why) = manage_at(&paths, job, deadline, &mut changes, &store, &system);
                assert_eq!((status, code), ("ok", ""), "{why}");
                changes.1
            };
            assert!(!managed(&manage_job(policy)));
            if installed_by_neodesk {
                // As ensure leaves it: the manager stands in NeoDesk's block
                let conf = String::from_utf8(read(&paths, "ossec.conf")).unwrap();
                let block = text::Block { server: true, ..block() };
                let (next, text) = text::with_block(&conf, &block, |_| Ok(()), 1 << 20).unwrap();
                std::fs::write(paths.dir.join("etc/ossec.conf"), next.unwrap()).unwrap();
                let mut state = store.state.borrow_mut();
                state.as_mut().unwrap().block = agent::block_digest(&text);
            }
            let theirs = store.state.borrow().clone().unwrap();

            // Without the server's word nothing is taken
            let mut changes = Changes::default();
            let mut untold = of_new(manage_job(policy));
            untold.take_over = false;
            let refused = manage_at(&paths, &untold, deadline, &mut changes, &store, &system);
            assert_eq!(refused.1, "agent_managed_elsewhere");
            let remove_untold = job::parse(&json!({"v": 1, "action": "remove", "connection": "conn-2", "agent_id": "016"})).unwrap();
            let restarts = std::cell::Cell::new(0);
            let restart = |_: &agent::Paths, _: Deadline| -> Result<(), agent::Failed> {
                restarts.set(restarts.get() + 1);
                Ok(())
            };
            let uninstall = |paths: &agent::Paths, _: Duration| -> Result<(), agent::Failed> {
                uninstalls.set(uninstalls.get() + 1);
                std::fs::remove_dir_all(&paths.dir).unwrap();
                Ok(())
            };
            let refused = remove_at(&paths, &remove_untold, deadline, &mut changes, &store, &uninstall, &restart);
            assert_eq!(refused.1, "agent_not_managed");
            assert_eq!(*store.state.borrow(), Some(theirs.clone()));

            assert!(managed(&of_new(manage_job(policy))));
            let mine = store.state.borrow().clone().unwrap();
            assert_eq!((mine.connection.as_str(), &mine.key_fp), ("conn-2", &theirs.key_fp));
            assert_eq!(mine.servers, theirs.servers);
            assert!(!mine.policy.is_empty() && paths.dir.join("etc").join(&mine.policy).exists());
            let conf = String::from_utf8(read(&paths, "ossec.conf")).unwrap();
            assert_eq!(text::block_names_manager(&conf), installed_by_neodesk);

            // Back to the first server, which removes it
            let mut remove = remove_untold;
            remove.connection = "conn-1".to_owned();
            remove.take_over = true;
            let mut changes = Changes::default();
            let (status, code, why) = remove_at(&paths, &remove, deadline, &mut changes, &store, &uninstall, &restart);
            assert_eq!((status, code), ("ok", ""), "{why}");
            assert!(changes.1);
            assert_eq!(*store.state.borrow(), None);
            if installed_by_neodesk {
                assert_eq!(uninstalls.get(), 1);
            } else {
                assert_eq!(uninstalls.get(), 0, "an agent someone else installed was uninstalled");
                assert_eq!(read(&paths, "ossec.conf"), before, "the configuration isn't as it was");
                assert!(!paths.dir.join("etc").join(&mine.policy).exists(), "NeoDesk's policy file stayed");
                assert_eq!(restarts.get(), 1, "the agent still runs with NeoDesk's part");
            }
        }
    }

    /// upgrade counts only when the installer brought the package's
    /// version: an installer that left the old one is install_failed.
    #[cfg(target_os = "linux")]
    #[test]
    fn upgrade_checks_the_version_the_installer_left() {
        let (_fake, paths) = fake_adoptable();
        let store = MemoryState {
            state: RefCell::new(None),
            fail_writes: false,
        };
        let connects = std::cell::Cell::new(0);
        let no_install =
            |_: &job::Package,
             _: &job::Manager,
             _: bool,
             _: Deadline|
             -> Result<agent::Installed, Outcome> { panic!("manage installs nothing") };
        let deadline = Deadline::after(Duration::from_secs(60));
        let mut changes = Changes::default();
        let adopt = manage_at(
            &paths,
            &manage_job("policy:\n  id: neodesk_client\n"),
            deadline,
            &mut changes,
            &store,
            &no_system(&connects, &no_install),
        );
        assert_eq!(adopt.0, "ok");
        let packages: Vec<Value> = [
            ("x86_64", "deb"),
            ("aarch64", "deb"),
            ("x86_64", "rpm"),
            ("aarch64", "rpm"),
        ]
        .iter()
        .map(|(arch, format)| {
            json!({"os": "linux", "arch": arch, "format": format, "version": "4.14.11",
                "url": "https://packages.wazuh.com/x", "sha512": "ab".repeat(64)})
        })
        .collect();
        let job = job::parse(&json!({"v": 1, "action": "upgrade", "connection": "conn-1", "agent_id": "016",
            "manager": {"address": "wazuh.example.com", "version": "4.14.11"}, "packages": packages}))
        .unwrap();
        let version = paths.dir.join("VERSION.json");
        // An installer that kept the old version
        let kept = |_: &job::Package,
                    _: &job::Manager,
                    _: bool,
                    _: Deadline|
         -> Result<agent::Installed, Outcome> {
            Ok(agent::Installed {
                restart_pending: false,
            })
        };
        let mut changes = Changes::default();
        let (status, code, _) = upgrade_at(
            &paths,
            &job,
            deadline,
            &mut changes,
            &store,
            &no_system(&connects, &kept),
        );
        assert_eq!((status, code), ("error", "install_failed"));
        assert!(!changes.0.contains(&"upgraded"));
        // One that brought it
        let brought = |_: &job::Package,
                       _: &job::Manager,
                       _: bool,
                       _: Deadline|
         -> Result<agent::Installed, Outcome> {
            std::fs::write(&version, br#"{"version": "v4.14.11"}"#).unwrap();
            Ok(agent::Installed {
                restart_pending: false,
            })
        };
        let before = connects.get();
        let mut changes = Changes::default();
        let (status, code, _) = upgrade_at(
            &paths,
            &job,
            deadline,
            &mut changes,
            &store,
            &no_system(&connects, &brought),
        );
        assert_eq!((status, code), ("ok", ""));
        assert!(changes.0.contains(&"upgraded"));
        assert_eq!(connects.get(), before + 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remove_of_a_gone_agent_drops_only_this_jobs_record() {
        let (fake, paths) = fake_agent();
        std::fs::remove_dir_all(&paths.dir).unwrap();
        let deadline = Deadline::after(Duration::from_secs(30));
        let store = |state: Option<Managed>| MemoryState {
            state: RefCell::new(state),
            fail_writes: false,
        };
        let run = |store: &MemoryState, job: &Job| {
            let mut changes = Changes::default();
            remove_at(&paths, job, deadline, &mut changes, store, &|_, _| {
                panic!("a gone agent is uninstalled")
            }, &|_, _| panic!("a gone agent is restarted"))
        };
        if agent::present(&paths, deadline) {
            return; // a real agent on this computer: nothing to learn here
        }
        let mine = managed("conn-1", "017", &fp('a'));
        let s = store(Some(mine.clone()));
        let (status, code, _) = run(&s, &action("remove", "conn-1", "017"));
        assert_eq!((status, code), ("ok", ""));
        assert_eq!(*s.state.borrow(), None);
        for (job, want) in [
            (action("remove", "conn-2", "017"), "agent_not_managed"),
            (action("remove", "conn-1", "018"), "agent_managed_elsewhere"),
        ] {
            let s = store(Some(mine.clone()));
            assert_eq!(run(&s, &job).1, want);
            assert_eq!(*s.state.borrow(), Some(mine.clone()), "the record went");
        }
        assert_eq!(
            run(&store(None), &action("remove", "conn-1", "017")).1,
            "agent_not_managed"
        );
        drop(fake);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remove_leaves_an_agent_that_isnt_this_records() {
        let (_fake, paths) = fake_agent();
        std::fs::create_dir_all(paths.dir.join("bin")).unwrap();
        std::fs::write(paths.dir.join("bin/wazuh-agentd"), b"").unwrap();
        let deadline = Deadline::after(Duration::from_secs(30));
        // client.keys holds agent 016 with another key than the record
        let other = managed("conn-1", "016", &fp('b'));
        let s = MemoryState {
            state: RefCell::new(Some(other.clone())),
            fail_writes: false,
        };
        let mut changes = Changes::default();
        let calls = std::cell::Cell::new(0);
        let (status, code, _) = remove_at(
            &paths,
            &action("remove", "conn-1", "016"),
            deadline,
            &mut changes,
            &s,
            &|_, _| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            &|_, _| panic!("someone else's agent is restarted"),
        );
        assert_eq!(calls.get(), 0, "the uninstaller ran");
        assert_eq!((status, code), ("error", "agent_managed_elsewhere"));
        assert!(changes.0.is_empty());
        assert!(
            paths.dir.join("etc/client.keys").exists(),
            "the agent's files went"
        );
        assert_eq!(*s.state.borrow(), Some(other));
    }

    /// A remove that stopped half way (the package took client.keys and the
    /// program, the folder's rest stayed) is finished by the next one: the
    /// record alone is enough once the program is gone.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_remove_retried_after_a_partial_uninstall_finishes() {
        let (_fake, paths) = fake_agent();
        let deadline = Deadline::after(Duration::from_secs(30));
        let nothing = agent::test_paths(&std::env::temp_dir().join("neodesk-wazuh-none"));
        if agent::present(&nothing, deadline) {
            return; // a real agent's package or unit on this computer
        }
        let old_fp = agent::key_fingerprint("1".repeat(64).as_bytes());
        let mine = managed("conn-1", "016", &old_fp);
        std::fs::remove_file(paths.dir.join("etc/client.keys")).unwrap();
        let s = MemoryState {
            state: RefCell::new(Some(mine.clone())),
            fail_writes: false,
        };
        let calls = std::cell::Cell::new(0);
        let uninstall = |p: &agent::Paths, _: Duration| {
            calls.set(calls.get() + 1);
            agent::remove_folder(p).map_err(|e| agent::failed("uninstall_failed", e.to_string()))
        };
        let mut changes = Changes::default();
        let (status, code, _) = remove_at(
            &paths,
            &action("remove", "conn-1", "016"),
            deadline,
            &mut changes,
            &s,
            &uninstall,
            &|_, _| panic!("an agent that goes is restarted"),
        );
        assert_eq!((status, code), ("ok", ""));
        assert_eq!(calls.get(), 1);
        assert!(!paths.dir.exists(), "the rest of the folder stays");
        assert_eq!(*s.state.borrow(), None);
        // Another connection's or agent's record still refuses it
        let (_fake2, paths2) = fake_agent();
        std::fs::remove_file(paths2.dir.join("etc/client.keys")).unwrap();
        for job in [
            action("remove", "conn-2", "016"),
            action("remove", "conn-1", "017"),
        ] {
            let s = MemoryState {
                state: RefCell::new(Some(mine.clone())),
                fail_writes: false,
            };
            let mut changes = Changes::default();
            let (status, _, _) = remove_at(&paths2, &job, deadline, &mut changes, &s, &uninstall, &|_, _| Ok(()));
            assert_eq!(status, "error");
            assert!(paths2.dir.exists());
        }
        assert_eq!(calls.get(), 1);
    }

    /// ensure over the rest of an agent without its program (another install
    /// folder, a broken install) installs nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn ensure_installs_nothing_over_parts_of_an_agent() {
        let (_fake, paths) = fake_agent();
        let before = read(&paths, "ossec.conf");
        let store = MemoryState {
            state: RefCell::new(None),
            fail_writes: false,
        };
        let job = job::parse(&ensure_job()).unwrap();
        let mut changes = Changes::default();
        let (status, code, _) = ensure_at(
            &paths,
            &job,
            Deadline::after(Duration::from_secs(30)),
            &mut changes,
            &store,
        );
        assert_eq!((status, code), ("error", "agent_not_managed"));
        assert!(changes.0.is_empty());
        assert_eq!(read(&paths, "ossec.conf"), before);
    }

    /// A second changing job waits for the first and answers busy when its
    /// time runs out; report never waits.
    #[test]
    fn one_changing_job_at_a_time() {
        let held = one_at_a_time(Deadline::after(Duration::from_secs(5))).unwrap();
        assert!(one_at_a_time(Deadline::after(Duration::from_millis(300))).is_none());
        if cfg!(target_os = "linux") {
            // An ensure without enrolment: should the lock let it through, it
            // ends at once with enrolment_missing and touches nothing
            let mut no_key = ensure_job();
            no_key.as_object_mut().unwrap().remove("enrolment");
            let job = job::parse(&no_key).unwrap();
            let (status, result) = execute(7, &job, Duration::from_secs(11), true);
            assert_eq!(
                (status.as_str(), result["code"].as_str()),
                ("error", Some("busy"))
            );
            assert_eq!(result["changes"], json!([]));
        }
        let report = job::parse(&json!({"v": 1, "action": "report"})).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(execute(8, &report, Duration::from_secs(30), true).0, "ok");
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(held);
        assert!(one_at_a_time(Deadline::after(Duration::from_secs(1))).is_some());
    }

    #[test]
    fn an_upgrade_is_done_only_at_the_packages_version() {
        let want = text::Version(4, 14, 11);
        assert!(upgraded_to(Some(want), want).is_ok());
        for now in [
            Some(text::Version(4, 14, 10)),
            Some(text::Version(4, 14, 12)),
            None,
        ] {
            assert_eq!(
                upgraded_to(now, want).unwrap_err().1,
                "install_failed",
                "{now:?}"
            );
        }
    }

    /// After a package ran, or for an agent someone else installed, the
    /// rights of ossec.conf and client.keys are put right; their content
    /// stays.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_files_rights_are_put_right_without_changing_them() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (_fake, paths) = fake_agent();
        let (conf, keys) = (read(&paths, "ossec.conf"), read(&paths, "client.keys"));
        for name in ["ossec.conf", "client.keys"] {
            std::fs::set_permissions(
                paths.dir.join("etc").join(name),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
        }
        let agent = Agent::open(&paths).unwrap().unwrap();
        let staging = agent.staging().unwrap();
        let mut changes = Changes::default();
        rights_right(&agent, &staging, true, &mut changes).unwrap();
        assert_eq!(changes.0, ["config", "keys"]);
        assert_eq!(
            (read(&paths, "ossec.conf"), read(&paths, "client.keys")),
            (conf, keys)
        );
        let mode = |name: &str| {
            std::fs::metadata(paths.dir.join("etc").join(name))
                .unwrap()
                .mode()
                & 0o7777
        };
        assert_eq!((mode("ossec.conf"), mode("client.keys")), (0o660, 0o640));
        let mut again = Changes::default();
        rights_right(&agent, &staging, true, &mut again).unwrap();
        assert!(again.0.is_empty(), "{:?}", again.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failing_rollback_is_reported_with_its_own_code() {
        let (_fake, paths) = fake_agent();
        let agent = Agent::open(&paths).unwrap().unwrap();
        let staging = agent.staging().unwrap();
        let line = format!("017 pc-123 any {}\n", "0f".repeat(32));
        let mut changes = Changes::default();
        let (undo, _) = wf(
            &agent,
            &staging,
            &block(),
            Some(line.as_bytes()),
            None,
            &mut changes,
        )
        .unwrap();
        // Someone else writes client.keys after the job did
        std::fs::write(paths.dir.join("etc/client.keys"), b"someone else\n").unwrap();
        let outcome = undone(
            undo,
            &agent,
            &staging,
            ("error", "not_connected", "x".to_owned()),
        );
        assert_eq!((outcome.0, outcome.1), ("error", "rollback_failed"));
        assert!(outcome.2.contains("client.keys"), "{}", outcome.2);
        // That file is left as it is
        assert_eq!(read(&paths, "client.keys"), b"someone else\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_block_someone_changed_is_left_and_reported() {
        let (_fake, paths) = fake_agent();
        let agent = Agent::open(&paths).unwrap().unwrap();
        let staging = agent.staging().unwrap();
        let line = format!("017 pc-123 any {}\n", "0f".repeat(32));
        let mut changes = Changes::default();
        let (undo, text) = wf(
            &agent,
            &staging,
            &block(),
            Some(line.as_bytes()),
            None,
            &mut changes,
        )
        .unwrap();
        drop(undo);
        let digest = agent::block_digest(&text);
        let conf = String::from_utf8(read(&paths, "ossec.conf")).unwrap();
        let keys_now = read(&paths, "client.keys");
        for edited in [
            conf.replace("<enabled>no</enabled>", "<enabled>yes</enabled>"),
            conf.replace(
                "</ossec_config>\n<!-- NeoDesk end",
                "</ossec_config>\n<ossec_config></ossec_config>\n<!-- NeoDesk end",
            ),
        ] {
            assert_ne!(edited, conf);
            std::fs::write(paths.dir.join("etc/ossec.conf"), &edited).unwrap();
            let mut changes = Changes::default();
            let err = wf(
                &agent,
                &staging,
                &block(),
                Some(line.as_bytes()),
                Some(&digest),
                &mut changes,
            )
            .err()
            .unwrap();
            assert_eq!(err.1, "block_changed");
            assert_eq!(read(&paths, "ossec.conf"), edited.as_bytes());
            assert_eq!(read(&paths, "client.keys"), keys_now);
            assert!(changes.0.is_empty());
        }
        // A block where NeoDesk's state names none is not taken either
        std::fs::write(paths.dir.join("etc/ossec.conf"), &conf).unwrap();
        let mut changes = Changes::default();
        let err = wf(
            &agent,
            &staging,
            &block(),
            Some(line.as_bytes()),
            None,
            &mut changes,
        )
        .err()
        .unwrap();
        assert_eq!(err.1, "block_changed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unsafe_name_stops_before_anything_is_written() {
        let (fake, paths) = fake_agent();
        let conf_before = read(&paths, "ossec.conf");
        std::fs::remove_file(&paths.dir.join("etc/client.keys")).unwrap();
        std::os::unix::fs::symlink(
            fake.root.join("elsewhere"),
            &paths.dir.join("etc/client.keys"),
        )
        .unwrap();
        let agent = Agent::open(&paths).unwrap().unwrap();
        let staging = agent.staging().unwrap();
        let mut changes = Changes::default();
        let err = wf(
            &agent,
            &staging,
            &block(),
            Some(b"017 pc any x\n"),
            None,
            &mut changes,
        )
        .err()
        .unwrap();
        assert_eq!(err.1, "agent_folder_unsafe");
        assert_eq!(read(&paths, "ossec.conf"), conf_before);
        assert!(changes.0.is_empty());
        assert!(!fake.root.join("elsewhere").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unreadable_version_is_refused_before_any_install() {
        let (_fake, paths) = fake_agent();
        let agent = Agent::open(&paths).unwrap().unwrap();
        let manager = text::Version(4, 14, 11);
        assert_eq!(
            installed_version_of(&agent, manager).unwrap_err().1,
            "version_unreadable"
        );
        // A link at VERSION.json is not read
        std::os::unix::fs::symlink("/etc/hostname", paths.dir.join("VERSION.json")).unwrap();
        assert_eq!(
            installed_version_of(&agent, manager).unwrap_err().1,
            "version_unreadable"
        );
        std::fs::remove_file(paths.dir.join("VERSION.json")).unwrap();
        std::fs::write(
            paths.dir.join("VERSION.json"),
            br#"{"version": "v4.14.12"}"#,
        )
        .unwrap();
        assert_eq!(
            installed_version_of(&agent, manager).unwrap_err().1,
            "agent_newer_than_manager"
        );
        std::fs::write(paths.dir.join("VERSION.json"), br#"{"version": "v4.10.5"}"#).unwrap();
        assert_eq!(
            installed_version_of(&agent, manager).unwrap(),
            text::Version(4, 10, 5)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn connected_counts_only_from_a_state_file_written_after_the_start() {
        let (_fake, paths) = fake_agent();
        std::fs::create_dir_all(paths.dir.join("var/run")).unwrap();
        std::fs::write(
            paths.dir.join("var/run/wazuh-agentd.state"),
            b"status='connected'\n",
        )
        .unwrap();
        let agent = Agent::open(&paths).unwrap().unwrap();
        let written = std::fs::metadata(paths.dir.join("var/run/wazuh-agentd.state"))
            .unwrap()
            .modified()
            .unwrap();
        // Started after the file was written: it says nothing
        let later = written + Duration::from_secs(1);
        assert!(!agent::wait_connected(&agent, later, Duration::ZERO));
        assert!(agent::wait_connected(&agent, written, Duration::ZERO));
    }

    #[test]
    fn a_deadline_caps_every_step() {
        let deadline = Deadline::after(Duration::from_secs(30));
        assert!(deadline.cap(Duration::from_secs(90)) <= Duration::from_secs(30));
        assert_eq!(deadline.cap(Duration::from_secs(5)), Duration::from_secs(5));
        assert!(deadline.minus(Duration::from_secs(20)).left() <= Duration::from_secs(10));
        assert_eq!(
            Deadline::after(Duration::ZERO).cap(Duration::from_secs(20)),
            Duration::ZERO
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_report_reads_the_fingerprint_and_managed_from_neodesks_state() {
        let (_fake, paths) = fake_agent();
        std::fs::create_dir_all(paths.dir.join("bin")).unwrap();
        std::fs::write(paths.dir.join("bin/wazuh-agentd"), b"").unwrap();
        let old_fp = agent::key_fingerprint("1".repeat(64).as_bytes());
        let deadline = Deadline::after(Duration::from_secs(30));
        let report = agent::read_report(&paths, None, deadline);
        assert_eq!(
            (report.agent_id.as_str(), report.key_fp.as_str()),
            ("016", old_fp.as_str())
        );
        assert!(!report.managed);
        let mine = managed("conn-1", "016", &old_fp);
        assert!(agent::read_report(&paths, Some(&mine), deadline).managed);
        // A record of an install that didn't finish proves nothing
        let unfinished = Managed {
            installed: false,
            ..mine.clone()
        };
        assert!(!agent::read_report(&paths, Some(&unfinished), deadline).managed);
        let other = managed("conn-1", "016", &fp('b'));
        assert!(!agent::read_report(&paths, Some(&other), deadline).managed);
        let json = agent::read_report(&paths, Some(&mine), deadline)
            .json()
            .to_string();
        assert!(!json.contains(&"1".repeat(64)), "the key is in the report");
    }
}
