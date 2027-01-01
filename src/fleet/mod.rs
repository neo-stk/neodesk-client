//! Fleet tasks a NeoDesk server sends through the sealed heartbeat:
//! fleet.run (scripts and other tasks), fleet.resources (printers, network
//! drives, DNS, VPN and proxy) and fleet.compliance (checks and installed
//! software).
//!
//! The heartbeat loop must not wait for them, so each command runs on a
//! thread of its own. Finished results wait in a queue that the loop sends
//! with its next heartbeat ([`take_results`]). A command id runs once: the
//! ids of running jobs, the last results and, for fleet.run, a ledger that
//! survives a restart of the client answer a command the server sends again.
//!
//! Every server counts its ids from 1, so an id says nothing without the
//! server it came from ([`Server`]). After a move the new server's commands
//! run whatever ids the former one used, and results go only to the server
//! that sent the command.

mod compliance;
#[cfg_attr(target_os = "linux", allow(dead_code))]
mod dns;
mod host;
mod identity;
pub(crate) mod place;
pub(crate) mod process;
pub(crate) mod quote;
mod resources;
pub(crate) use resources::{leave_former_server, remove_all as remove_resources, retry_removals};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use resources::revision as resources_revision;
mod run;
pub mod wazuh;
#[cfg(windows)]
pub(crate) mod win;

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use hbb_common::log;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const RUN: &str = "fleet.run";
pub const RESOURCES: &str = "fleet.resources";
pub const COMPLIANCE: &str = "fleet.compliance";

/// Arrival number for resources lists. accept() takes the commands of a
/// heartbeat one after another and hands one out to each resources list, so
/// apply() can keep the list that arrived last and skip an older one that
/// takes the lock late. It does not depend on the server's command ids, which
/// go back when an administrator restores a server's backup.
static RESOURCE_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_resource_seq() -> u64 {
    RESOURCE_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// Final results kept to answer a command the server sends again
const FINISHED_KEPT: usize = 16;
/// fleet.run command ids the ledger remembers across restarts, for each server
const LEDGER_KEPT: usize = 64;
const LEDGER_OPTION: &str = "nd-fleet-runs";

pub(crate) fn device_identity() -> identity::FleetIdentity {
    // On a Mac the background service runs these tasks, not this process
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let root_service = crate::root_channel::listed().ready;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let root_service = false;
    identity::fields(
        crate::onboard::is_allowed_companion(),
        host::can_run_admin_tasks() || root_service,
        std::env::consts::OS,
    )
}

/// Whether this process runs as SYSTEM (Windows) or root.
pub fn host_is_elevated() -> bool {
    host::is_elevated()
}

pub fn is_fleet_command(name: &str) -> bool {
    matches!(name, RUN | RESOURCES | COMPLIANCE)
}

/// A server by the start of its key's digest, "" while it isn't known. An
/// unknown one counts as any: a command never runs twice for that.
#[derive(Clone, Debug, Default, Hash, PartialEq, Eq)]
pub struct Server(String);

impl Server {
    pub fn of(key: &str) -> Self {
        let key = key.trim();
        if key.is_empty() {
            return Self::default();
        }
        let digest = Sha256::digest(key.as_bytes());
        Self(digest[..8].iter().map(|b| format!("{b:02x}")).collect())
    }

    pub fn may_be(&self, other: &Self) -> bool {
        self.0.is_empty() || other.0.is_empty() || self == other
    }
}

/// What runs on a job thread. A fleet.run job is keyed by its run id, so a
/// second command for the same run waits for the first one's result.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Job {
    Run(i64),
    Command(i64),
}

#[derive(Default)]
struct State {
    /// The command ids that wait for each running job
    jobs: HashMap<(Server, Job), Vec<i64>>,
    /// The last final results, by command id
    finished: VecDeque<(Server, i64, Value)>,
    /// Final results for the next heartbeat
    queue: VecDeque<(Server, Value)>,
}

impl State {
    fn is_running(&self, server: &Server, id: i64) -> bool {
        self.jobs
            .iter()
            .any(|((from, _), ids)| from.may_be(server) && ids.contains(&id))
    }
}

lazy_static::lazy_static! {
    static ref STATE: Mutex<State> = Mutex::new(State::default());
    static ref LEDGER_LOCK: Mutex<()> = Mutex::new(());
}

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|err| err.into_inner())
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// One entry of the heartbeat's results
fn entry(id: i64, status: &str, result: Value) -> Value {
    json!({"id": id, "status": status, "result": result})
}

/// Whether no task runs and no result waits to be sent: both end with the
/// process, so an update of NeoDesk Headless waits for them.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn idle() -> bool {
    let state = state();
    state.jobs.is_empty() && state.queue.is_empty()
}

/// Whether an update has the service, so no task may start. Asked with the
/// state locked: the update takes its hold first and looks for tasks then
/// ([`idle`]), so it sees every task that came before.
fn update_holds(_state: &State) -> bool {
    #[cfg(any(target_os = "linux", windows))]
    return crate::updater::headless::sessions_held();
    #[cfg(not(any(target_os = "linux", windows)))]
    return false;
}

/// The answer to a task that comes while NeoDesk is being updated. Nothing
/// is noted: sent again later, it runs.
fn being_updated(id: i64, run_id: Value) -> Value {
    #[cfg(any(target_os = "linux", windows))]
    let output = crate::updater::headless::UPDATING_TEXT;
    #[cfg(not(any(target_os = "linux", windows)))]
    let output = "";
    entry(
        id,
        "error",
        json!({"run_id": run_id, "exit_code": null, "code": "client_updating", "output": output}),
    )
}

/// Takes fleet command `id` of `server`, which the dedupe set of the telemetry
/// commands has not seen yet. Returns the result to send at once, if any:
/// a refusal, an argument error, "running" for a fleet.run that started,
/// or the result of a command that ran before.
pub fn accept(
    server: &Server,
    id: i64,
    command: &str,
    args: &Value,
    refused: bool,
) -> Option<Value> {
    // An incoming-only app takes no fleet work (fleet-contract.md); the
    // Companion takes it like the full client
    if refused {
        let mut result = json!({"code": "support_agent_restricted"});
        if command == RUN {
            result["run_id"] = json!(run::run_id_of(args));
        }
        return Some(entry(id, "permission_denied", result));
    }
    // Scripts and scans wait for it as well, whoever they run as
    if crate::server_rights::withheld() {
        let refusal = run::not_allowed(crate::server_rights::why_withheld());
        return Some(entry(id, refusal.status, run::refusal_result(run::run_id_of(args), &refusal)));
    }
    if !is_fleet_command(command) {
        return Some(entry(
            id,
            "unsupported",
            json!({"code": "command_not_supported"}),
        ));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if command == RESOURCES && crate::root_channel::service_takes_resources() {
        return Some(entry(id, "permission_denied", resources::not_elevated(args)));
    }
    {
        let state = state();
        if state.is_running(server, id) {
            return None;
        }
        if let Some((_, _, result)) = state
            .finished
            .iter()
            .find(|(from, done, _)| *done == id && from.may_be(server))
        {
            return Some(result.clone());
        }
    }
    match command {
        RUN => accept_run(server, id, args),
        RESOURCES => {
            let args = args.clone();
            let from = server.clone();
            let seq = next_resource_seq();
            start(server, id, move || resources::apply(seq, &from, &args))
        }
        _ => {
            let remediate = compliance::remediate_requested(args);
            start(server, id, move || compliance::collect(remediate))
        }
    }
}

fn accept_run(server: &Server, id: i64, args: &Value) -> Option<Value> {
    let task = match run::parse(args) {
        Ok(task) => task,
        Err(refusal) => {
            return Some(entry(
                id,
                refusal.status,
                run::refusal_result(run::run_id_of(args), &refusal),
            ))
        }
    };
    if let Some(status) = ledger_status(server, id) {
        return Some(entry_from_ledger(id, task.run_id, &status));
    }
    let job = (server.clone(), Job::Run(task.run_id));
    let running = entry(
        id,
        "running",
        json!({"run_id": task.run_id, "started_at": now_rfc3339()}),
    );
    {
        let mut state = state();
        if let Some(waiting) = state.jobs.get_mut(&job) {
            // The same run under another command id: it gets the result
            // of the one that runs
            waiting.push(id);
            drop(state);
            ledger_put(server, id, "running");
            return Some(running);
        }
        if update_holds(&state) {
            return Some(being_updated(id, json!(task.run_id)));
        }
        state.jobs.insert(job.clone(), vec![id]);
    }
    // Without the note it would run again after a restart
    if !ledger_put(server, id, "running") {
        state().jobs.remove(&job);
        log::error!("fleet task {id} did not start: the disk doesn't take the note about it");
        return Some(entry(
            id,
            "error",
            json!({
                "run_id": task.run_id,
                "exit_code": null,
                "code": "client_error",
                "output": "The task was not started: NeoDesk can't write to this computer's disk.",
            }),
        ));
    }
    spawn(job, move || run::execute(&task));
    Some(running)
}

/// Starts command `id`, which gets the result itself. Returns a refusal.
fn start(
    server: &Server,
    id: i64,
    work: impl FnOnce() -> (String, Value) + Send + 'static,
) -> Option<Value> {
    let job = (server.clone(), Job::Command(id));
    {
        let mut state = state();
        if update_holds(&state) {
            return Some(being_updated(id, Value::Null));
        }
        state.jobs.insert(job.clone(), vec![id]);
    }
    spawn(job, work);
    None
}

fn spawn(job: (Server, Job), work: impl FnOnce() -> (String, Value) + Send + 'static) {
    let to_finish = job.clone();
    let spawned = std::thread::Builder::new()
        .name("fleet-task".to_owned())
        .spawn(move || {
            let (status, result) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|_| ("error".to_owned(), json!({"code": "client_error"})));
            finish(to_finish, &status, result);
        });
    if let Err(err) = spawned {
        log::error!("fleet task thread did not start: {err}");
        finish(
            job,
            "error",
            json!({"code": "client_error", "output": "The client could not start the task."}),
        );
    }
}

fn finish(job: (Server, Job), status: &str, result: Value) {
    let ids = {
        let mut state = state();
        let ids = state.jobs.remove(&job).unwrap_or_default();
        for id in &ids {
            let done = entry(*id, status, result.clone());
            state.queue.push_back((job.0.clone(), done.clone()));
            state.finished.push_back((job.0.clone(), *id, done));
            while state.finished.len() > FINISHED_KEPT {
                state.finished.pop_front();
            }
        }
        ids
    };
    let (server, job) = job;
    if let Job::Run(_) = job {
        for id in &ids {
            ledger_put(&server, *id, status);
        }
    }
    log::info!("fleet task {job:?} finished: {status}");
}

/// The finished results for the next heartbeats to `server`, oldest first.
/// The caller keeps them until the server has them
/// (hbbs_http/result_pace.rs). A former server's are dropped: the new one
/// would take them for its own commands with the same ids.
pub fn take_results(server: &Server) -> Vec<Value> {
    // On Unix the root service collects results independently of heartbeats.
    #[cfg(not(windows))]
    resources::retry_removals();
    state()
        .queue
        .drain(..)
        .filter(|(from, _)| from.may_be(server))
        .map(|(_, result)| result)
        .collect()
}

/// `--remove-fleet-resources`, with which the uninstallers take away what the
/// console's resources set up. A command of its own: `--lift-resource-rules`
/// also runs when the service is only switched off or the app is installed
/// over itself, and the resources stay then.
pub fn remove_resources_command() {
    // On Windows an uninstall runs as an administrator, and only the service
    // has the rights and the record. So it does it, before it is stopped.
    #[cfg(windows)]
    {
        if !host::is_elevated() {
            // One that is stopped; it fails for one that runs
            let _ = crate::platform::windows::start_self_service();
            crate::ipc::command::wait_for_server();
        }
        match crate::ipc::remove_fleet_resources() {
            Ok(answer) => {
                log::info!("The service on the resources set up from the console: {answer}");
                return;
            }
            Err(err) => log::info!("The service doesn't remove the resources: {err}"),
        }
    }
    // The packages and the MSI stop the service first and run this as root or
    // SYSTEM, which does it itself
    match remove_resources() {
        Ok(true) => {}
        Ok(false) => log::info!(
            "Nothing set up from the console is on record in {}",
            hbb_common::config::Config::path("").display()
        ),
        Err(err) => {
            log::error!("The resources set up from the console are not all removed: {err}");
            eprintln!("NeoDesk could not remove everything the console set up here: {err}");
        }
    }
}

// The ledger: "@server;id:status;id:status", the last LEDGER_KEPT fleet.run
// command ids with the status they had, each of the server named before it.
// Ids before the first server are of one that isn't known. "running" means
// the client stopped while it ran: the task may have restarted or updated
// the computer or the client, so it does not run again.

#[derive(Clone, Debug, PartialEq, Eq)]
struct Ran {
    server: Server,
    id: i64,
    status: String,
}

fn ledger_parse(text: &str) -> Vec<Ran> {
    let mut server = Server::default();
    let mut entries = Vec::new();
    for item in text.split(';').map(str::trim) {
        if let Some(name) = item.strip_prefix('@') {
            server = Server(name.to_owned());
            continue;
        }
        let Some((id, status)) = item.split_once(':') else {
            continue;
        };
        let (id, status) = (id.trim().parse().unwrap_or(0), status.trim());
        if id > 0 && !status.is_empty() {
            entries.push(Ran { server: server.clone(), id, status: status.to_owned() });
        }
    }
    entries
}

fn ledger_format(entries: &[Ran]) -> String {
    let mut server = Server::default();
    let mut items = Vec::new();
    for ran in entries {
        if ran.server != server {
            server = ran.server.clone();
            items.push(format!("@{}", server.0));
        }
        items.push(format!("{}:{}", ran.id, ran.status));
    }
    items.join(";")
}

fn ledger_with(text: &str, server: &Server, id: i64, status: &str, keep: usize) -> String {
    let mut entries = ledger_parse(text);
    entries.retain(|ran| ran.id != id || !ran.server.may_be(server));
    entries.push(Ran { server: server.clone(), id, status: status.to_owned() });
    let mut excess = entries.iter().filter(|ran| ran.server == *server).count().saturating_sub(keep);
    entries.retain(|ran| {
        let goes = excess > 0 && ran.server == *server;
        excess -= usize::from(goes);
        !goes
    });
    ledger_format(&entries)
}

fn ledger_marked(text: &str, server: &Server) -> String {
    let mut entries = ledger_parse(text);
    for ran in entries.iter_mut().filter(|ran| ran.server.0.is_empty()) {
        ran.server = server.clone();
    }
    ledger_format(&entries)
}

/// Runs from before the ledger named the server are of the one the computer
/// is on when the client starts. So are resources.
pub fn mark_server(server: &Server) {
    resources::mark_server(server);
    let _lock = LEDGER_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let text = host::load(LEDGER_OPTION);
    let marked = ledger_marked(&text, server);
    if marked != text {
        host::store(LEDGER_OPTION, marked);
    }
}

/// Whether the disk has it.
fn ledger_put(server: &Server, id: i64, status: &str) -> bool {
    let _lock = LEDGER_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let text = host::load(LEDGER_OPTION);
    host::store_for_sure(LEDGER_OPTION, ledger_with(&text, server, id, status, LEDGER_KEPT))
}

fn ledger_status(server: &Server, id: i64) -> Option<String> {
    let _lock = LEDGER_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    ledger_parse(&host::load(LEDGER_OPTION))
        .into_iter()
        .find(|ran| ran.id == id && ran.server.may_be(server))
        .map(|ran| ran.status)
}

/// The answer to a fleet.run the ledger knows but this process did not run
fn entry_from_ledger(id: i64, run_id: i64, status: &str) -> Value {
    if status == "running" {
        return entry(
            id,
            "error",
            json!({
                "run_id": run_id,
                "exit_code": null,
                "code": "interrupted",
                "output": "The NeoDesk client stopped while this task ran. It was not started again.",
            }),
        );
    }
    entry(
        id,
        status,
        json!({
            "run_id": run_id,
            "exit_code": null,
            "code": "result_lost",
            "output": "This task ran before the NeoDesk client restarted. Its output is gone.",
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Server {
        Server::of("the server's key")
    }

    /// Waits until the result of command `id` is in the queue and takes it
    /// out, leaving the others.
    pub(crate) fn wait_result(id: i64, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            {
                let mut state = state();
                if let Some(at) = state.queue.iter().position(|(_, item)| item["id"] == id) {
                    return state.queue.remove(at).map(|(_, item)| item);
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[cfg(unix)]
    fn script_args(run_id: i64, script: &str) -> Value {
        json!({"run_id": run_id, "task_id": 1, "type": "script", "script": script, "timeout_seconds": 30})
    }

    #[cfg(windows)]
    fn script_args(run_id: i64, script: &str) -> Value {
        json!({"run_id": run_id, "task_id": 1, "type": "script", "script": script, "shell": "cmd", "timeout_seconds": 30})
    }

    /// A script that adds a line to `file` and takes a moment
    #[cfg(unix)]
    fn counting_script(file: &std::path::Path) -> String {
        format!("echo run >> '{}'; sleep 1", file.display())
    }

    #[cfg(windows)]
    fn counting_script(file: &std::path::Path) -> String {
        format!(
            "@echo run>> \"{}\"\r\n@ping -n 2 127.0.0.1 >nul",
            file.display()
        )
    }

    fn scratch_file(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "neodesk-fleet-test-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn lines(path: &std::path::Path) -> usize {
        std::fs::read_to_string(path)
            .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
            .unwrap_or(0)
    }

    #[test]
    fn the_support_agent_refuses_every_fleet_command() {
        let file = scratch_file("refused");
        for (id, command) in [(700_001, RUN), (700_002, RESOURCES), (700_003, COMPLIANCE)] {
            let args = script_args(41, &counting_script(&file));
            let answer = accept(&server(), id, command, &args, true).expect("an answer");
            assert_eq!(answer["status"], "permission_denied", "{command}");
            assert_eq!(answer["result"]["code"], "support_agent_restricted");
            assert!(!state().is_running(&server(), id), "{command} started");
        }
        let answer = accept(&server(), 700_001, RUN, &script_args(41, "true"), true).unwrap();
        assert_eq!(answer["result"]["run_id"], 41);
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(lines(&file), 0, "a refused script ran");
        assert!(wait_result(700_001, Duration::from_millis(50)).is_none());
    }

    #[test]
    fn a_command_runs_once_however_often_it_comes() {
        let _allowed = crate::server_rights::test_granted(true);
        let file = scratch_file("once");
        let args = script_args(42, &counting_script(&file));
        let first = accept(&server(), 700_010, RUN, &args, false).expect("running");
        assert_eq!(first["status"], "running");
        assert_eq!(first["result"]["run_id"], 42);
        // Sent again while it runs: nothing new to say, nothing runs
        assert!(accept(&server(), 700_010, RUN, &args, false).is_none());
        // Another command for the same run waits for the same result
        let second = accept(&server(), 700_011, RUN, &args, false).expect("running");
        assert_eq!(second["status"], "running");

        let done = wait_result(700_010, Duration::from_secs(30)).expect("a result");
        assert_eq!(done["status"], "ok", "{done}");
        let other = wait_result(700_011, Duration::from_secs(5)).expect("a result");
        assert_eq!(other["result"], done["result"]);

        // Sent again after it finished: the same result, not a second run
        let again = accept(&server(), 700_010, RUN, &args, false).expect("the result");
        assert_eq!(again["result"], done["result"]);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(lines(&file), 1);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn a_run_the_ledger_knows_does_not_run_again() {
        let _allowed = crate::server_rights::test_granted(true);
        let file = scratch_file("ledger");
        let args = script_args(43, &counting_script(&file));
        // As after a restart of the client in the middle of the task
        ledger_put(&server(), 700_020, "running");
        let answer = accept(&server(), 700_020, RUN, &args, false).expect("an answer");
        assert_eq!(answer["status"], "error");
        assert_eq!(answer["result"]["code"], "interrupted");
        assert_eq!(answer["result"]["run_id"], 43);

        ledger_put(&server(), 700_021, "ok");
        let answer = accept(&server(), 700_021, RUN, &args, false).expect("an answer");
        assert_eq!(answer["status"], "ok");
        assert_eq!(answer["result"]["code"], "result_lost");

        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(lines(&file), 0);
    }

    #[test]
    fn a_new_servers_task_runs_under_an_id_the_former_server_used() {
        let _allowed = crate::server_rights::test_granted(true);
        let file = scratch_file("moved");
        let args = script_args(45, &counting_script(&file));
        let (a, b) = (Server::of("key of a"), Server::of("key of b"));
        // One a restart of the client left in the ledger, and one that is
        // still in memory
        ledger_put(&a, 700_040, "ok");
        assert_eq!(accept(&a, 700_041, RUN, &args, false).unwrap()["status"], "running");
        assert!(wait_result(700_041, Duration::from_secs(30)).is_some());
        assert_eq!(lines(&file), 1);

        let first = accept(&b, 700_040, RUN, &args, false).expect("an answer");
        assert_eq!(first["status"], "running", "{first}");
        let done = wait_result(700_040, Duration::from_secs(30)).expect("a result");
        assert_eq!(done["result"]["run_id"], 45);
        let second = accept(&b, 700_041, RUN, &args, false).expect("an answer");
        assert_eq!(second["status"], "running", "{second}");
        assert!(wait_result(700_041, Duration::from_secs(30)).is_some());
        assert_eq!(lines(&file), 3);

        // Back on the first server its commands still don't run again
        assert_eq!(
            accept(&a, 700_040, RUN, &args, false).unwrap()["result"]["code"],
            "result_lost"
        );
        assert_eq!(accept(&a, 700_041, RUN, &args, false).unwrap()["status"], "ok");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(lines(&file), 3);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn a_task_the_disk_can_not_note_does_not_start() {
        let _allowed = crate::server_rights::test_granted(true);
        let file = scratch_file("full");
        let args = script_args(46, &counting_script(&file));
        host::FULL.with(|full| full.set(true));
        let answer = accept(&server(), 700_050, RUN, &args, false).expect("an answer");
        assert_eq!((answer["status"].as_str(), answer["result"]["run_id"].as_i64()), (Some("error"), Some(46)));
        assert!(!state().is_running(&server(), 700_050));
        // Once there is room it runs
        host::FULL.with(|full| full.set(false));
        assert_eq!(accept(&server(), 700_050, RUN, &args, false).unwrap()["status"], "running");
        assert!(wait_result(700_050, Duration::from_secs(30)).is_some());
        assert_eq!(lines(&file), 1);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn one_servers_runs_do_not_push_out_anothers() {
        let (a, b) = (Server::of("a"), Server::of("b"));
        let mut text = ledger_with("", &a, 5, "ok", 3);
        for id in 1..=9 {
            text = ledger_with(&text, &b, id, "ok", 3);
        }
        let ids = |server: &Server| {
            ledger_parse(&text).iter().filter(|ran| ran.server == *server).map(|ran| ran.id).collect::<Vec<_>>()
        };
        assert_eq!((ids(&a), ids(&b)), (vec![5], vec![7, 8, 9]));
    }

    #[test]
    fn a_ledger_without_servers_counts_for_the_one_at_the_start() {
        let (a, b) = (Server::of("a"), Server::of("b"));
        let known = |text: &str, server: &Server| {
            ledger_parse(text).iter().any(|ran| ran.id == 5 && ran.server.may_be(server))
        };
        assert!(known("5:running;6:ok", &a) && known("5:running;6:ok", &b));
        let marked = ledger_marked("5:running;6:ok", &a);
        assert_eq!(marked, format!("@{};5:running;6:ok", a.0));
        assert!(known(&marked, &a) && !known(&marked, &b));
        // Marked once, it stays the first server's
        assert_eq!(ledger_marked(&marked, &b), marked);
        // Each server keeps its own entry of the same id
        let both = ledger_with(&marked, &b, 5, "ok", LEDGER_KEPT);
        assert_eq!(both, format!("@{};5:running;6:ok;@{};5:ok", a.0, b.0));
    }

    #[test]
    fn invalid_run_arguments_are_answered_at_once() {
        let _allowed = crate::server_rights::test_granted(true);
        let answer = accept(
            &server(), 700_030,
            RUN,
            &json!({"run_id": 44, "type": "teleport"}),
            false,
        )
        .unwrap();
        assert_eq!(answer["status"], "unsupported");
        assert_eq!(answer["result"]["run_id"], 44);
        assert_eq!(answer["result"]["code"], "unsupported_type");
        let answer = accept(
            &server(), 700_031,
            RUN,
            &json!({"type": "script", "script": "true"}),
            false,
        )
        .unwrap();
        assert_eq!(answer["status"], "error");
        assert_eq!(answer["result"]["code"], "run_id_required");
        assert!(!state().is_running(&server(), 700_030));
        assert!(ledger_status(&server(), 700_030).is_none());
    }

    #[test]
    fn the_ledger_keeps_the_last_runs_with_their_status() {
        let mut text = String::new();
        for id in 1..=70 {
            text = ledger_with(&text, &server(), id, "running", LEDGER_KEPT);
        }
        let entries = ledger_parse(&text);
        assert_eq!(entries.len(), LEDGER_KEPT);
        assert_eq!(entries[0].id, 7);
        assert_eq!(entries.last().unwrap().id, 70);
        let text = ledger_with(&text, &server(), 30, "timeout", LEDGER_KEPT);
        let entries = ledger_parse(&text);
        assert_eq!(entries.len(), LEDGER_KEPT);
        let last = entries.last().unwrap();
        assert_eq!((last.id, last.status.as_str()), (30, "timeout"));
        assert_eq!(entries.iter().filter(|ran| ran.id == 30).count(), 1);
        assert!(ledger_parse("x:ok;-1:ok;5:;6:ok").len() == 1);
    }
}
