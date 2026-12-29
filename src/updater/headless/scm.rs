//! The service manager's part in a Headless update on Windows (systemd.rs has
//! the same for Linux): the temporary service of the watcher, the state of the
//! service it watches, and the swap, which only works while that one is stopped.
//!
//! The settings of the "NeoDesk Headless" service are never touched, neither
//! its start nor what Windows does after a crash: a power loss at any moment
//! finds them as install.ps1 left them. Windows may start the service again
//! while the watcher replaces the program, after a crash a few seconds before.
//! Then the rename fails, as nobody can replace a program that runs, and
//! [`put_in_place`] stops it once more. Once the rename is done, whatever
//! starts is the right program.

use super::{
    disk::{self, remove},
    judge::Service,
    trial::Place,
};
use crate::platform::windows::get_process_executable_path;
use hbb_common::{anyhow::Context, bail, log, ResultType};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            GetProcessTimes, OpenProcess, TerminateProcess, WaitForSingleObject,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        },
    },
};
use windows_service::{
    define_windows_service,
    service::{
        Service as Entry, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl,
        ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceFailureActions,
        ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};
use winreg::{
    enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY},
    RegKey,
};

pub(crate) const SERVICE: &str = crate::headless::WINDOWS_APP_NAME;
/// install.ps1 names it as well
pub(crate) const WATCHER: &str = "NeoDesk Headless Update";
/// The argument the watcher's program gets.
pub(crate) const WATCH_ARG: &str = "--update-verify";

/// The value next to the installed version that says how this install came
/// here, as /etc/neodesk/install-kind does on Linux.
const KIND_VALUE: &str = "InstallKind";
/// What install.ps1 writes there. A package that is updated in another way
/// writes another word, and this updater leaves it alone.
const PORTABLE: &str = "portable";

/// The service gets this long to stop before its processes are ended.
const STOP_LIMIT: Duration = Duration::from_secs(20);
/// Processes of the program get this long once the service stopped.
const END_LIMIT: Duration = Duration::from_secs(5);
/// The program is tried to be replaced for this long.
const SWAP_LIMIT: Duration = Duration::from_secs(60);
const LOOK_EVERY: Duration = Duration::from_millis(250);
/// Before a service that took the stop is asked again.
const ASK_AGAIN: Duration = Duration::from_secs(5);

const ERROR_SERVICE_ALREADY_RUNNING: i32 = 1056;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_SERVICE_MARKED_FOR_DELETE: i32 = 1072;

/// install.ps1's folder, the one of Program Files for 64-bit programs.
pub(crate) fn install_dir() -> PathBuf {
    crate::platform::windows::program_files()
        .unwrap_or_else(|| r"C:\Program Files".into())
        .join(crate::headless::WINDOWS_APP_NAME)
}

fn code(err: &windows_service::Error) -> Option<i32> {
    match err {
        windows_service::Error::Winapi(err) => err.raw_os_error(),
        _ => None,
    }
}

fn manager(access: ServiceManagerAccess) -> ResultType<ServiceManager> {
    ServiceManager::local_computer(None::<&str>, access).context("the service manager doesn't answer")
}

/// None when there is no such service.
fn open(name: &str, access: ServiceAccess) -> ResultType<Option<Entry>> {
    match manager(ServiceManagerAccess::CONNECT)?.open_service(name, access) {
        Ok(entry) => Ok(Some(entry)),
        Err(err) if code(&err) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(err) => Err(err).with_context(|| format!("can't open the service {name}")),
    }
}

// Whose install it is

/// Whether install.ps1 made this install, so it updates itself. Only a clear
/// no counts as one: the watcher gives its backup up then.
pub(crate) fn is_portable() -> bool {
    match (kind(), command(SERVICE)) {
        (Ok(kind), Ok(command)) => updates_itself(kind.as_deref(), command.as_deref(), &Place::system().bin),
        (kind, command) => {
            for err in [kind.err(), command.err()].into_iter().flatten() {
                log::warn!("Whose install this is can't be read: {err:#}");
            }
            true
        }
    }
}

fn kind() -> ResultType<Option<String>> {
    let subkey = format!("SOFTWARE\\NeoDesk\\{SERVICE}");
    let value = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(&subkey, KEY_READ | KEY_WOW64_64KEY)
        .and_then(|key| key.get_value(KIND_VALUE));
    match value {
        Ok(kind) => Ok(Some(kind)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("HKLM\\{subkey}")),
    }
}

/// The command line of a service, None when there is no such service.
fn command(name: &str) -> ResultType<Option<OsString>> {
    let Some(entry) = open(name, ServiceAccess::QUERY_CONFIG)? else {
        return Ok(None);
    };
    Ok(Some(entry.query_config()?.executable_path.into_os_string()))
}

/// By the word the installer wrote (`kind`) and the service's `command`. An
/// install without the word is one from before it: only install.ps1 made the
/// service then, and it starts exactly this program.
fn updates_itself(kind: Option<&str>, command: Option<&OsStr>, bin: &Path) -> bool {
    let ours = format!("\"{}\" --service", bin.display());
    kind.map_or(true, |kind| kind == PORTABLE)
        && command.map_or(false, |command| command.to_string_lossy().eq_ignore_ascii_case(&ours))
}

// Processes

struct Process(HANDLE);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The processes that run now with the ones that started them.
fn processes() -> ResultType<Vec<(u32, u32)>> {
    let mut found = vec![];
    unsafe {
        let snapshot = Process(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = Process32FirstW(snapshot.0, &mut entry);
        while next.is_ok() {
            found.push((entry.th32ProcessID, entry.th32ParentProcessID));
            next = Process32NextW(snapshot.0, &mut entry);
        }
    }
    Ok(found)
}

fn runs(pid: u32, program: &Path) -> bool {
    pid > 0
        && get_process_executable_path(pid)
            .map_or(false, |path| path.as_os_str().eq_ignore_ascii_case(program.as_os_str()))
}

/// Whether process `pid` runs the file that is at `BIN` now: nobody can
/// replace it while it does.
pub(crate) fn runs_bin(place: &Place, pid: u32) -> bool {
    runs(pid, &place.bin)
}

/// When a process started, in seconds since 1970.
pub(super) fn started_at(pid: u32) -> Option<i64> {
    /// 1601 to 1970
    const EPOCH: i64 = 11_644_473_600;
    let (mut created, mut exited, mut kernel, mut user) = <(FILETIME, FILETIME, FILETIME, FILETIME)>::default();
    unsafe {
        let process = Process(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?);
        GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
    }
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Some((ticks / 10_000_000) as i64 - EPOCH)
}

/// Waits until no process runs `program`, and ends those that still do after
/// `limit`.
fn end_processes(program: &Path, limit: Duration) -> ResultType<()> {
    let since = Instant::now();
    loop {
        let left: Vec<u32> = processes()?
            .into_iter()
            .map(|(pid, _)| pid)
            .filter(|pid| *pid != std::process::id() && runs(*pid, program))
            .collect();
        if left.is_empty() {
            return Ok(());
        }
        if since.elapsed() >= limit {
            for pid in left {
                log::info!("Ending process {pid} of {}", program.display());
                if let Err(err) = end(pid) {
                    log::warn!("Process {pid} doesn't end: {err}");
                }
            }
            if since.elapsed() >= limit + END_LIMIT {
                bail!("{} is still running", program.display());
            }
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

fn end(pid: u32) -> ResultType<()> {
    unsafe {
        let process = Process(OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid)?);
        TerminateProcess(process.0, 1)?;
        WaitForSingleObject(process.0, 5000);
    }
    Ok(())
}

// The service of NeoDesk

/// Asks a service to stop and waits for it. Windows starts one that was asked
/// not again by itself. False when it still runs after `limit`.
fn stop(name: &str, limit: Duration) -> ResultType<bool> {
    let Some(entry) = open(name, ServiceAccess::STOP | ServiceAccess::QUERY_STATUS)? else {
        return Ok(true);
    };
    let since = Instant::now();
    let mut asked: Option<Instant> = None;
    loop {
        if entry.query_status()?.current_state == ServiceState::Stopped {
            return Ok(true);
        }
        if since.elapsed() >= limit {
            return Ok(false);
        }
        if asked.map_or(true, |at| at.elapsed() >= ASK_AGAIN) {
            match entry.stop() {
                Ok(_) => asked = Some(Instant::now()),
                // One that is about to start or to stop takes no word
                Err(err) => log::debug!("{name} doesn't take the stop: {:?}", code(&err)),
            }
        }
        std::thread::sleep(LOOK_EVERY);
    }
}

fn start(name: &str) -> ResultType<()> {
    let entry = open(name, ServiceAccess::START)?.with_context(|| format!("there is no service {name}"))?;
    match entry.start::<&OsStr>(&[]) {
        Err(err) if code(&err) != Some(ERROR_SERVICE_ALREADY_RUNNING) => {
            Err(err).with_context(|| format!("can't start {name}"))
        }
        _ => Ok(()),
    }
}

/// Stops the service with everything that runs its program.
fn stop_program(place: &Place) -> ResultType<()> {
    if !stop(SERVICE, STOP_LIMIT)? {
        log::warn!("{SERVICE} doesn't stop, its processes are ended");
        return end_processes(&place.bin, Duration::ZERO);
    }
    end_processes(&place.bin, END_LIMIT)
}

/// Gives `file` the name of the program, in one rename, with the service
/// stopped. It is not started again here.
pub(crate) fn put_in_place(place: &Place, file: &Path) -> ResultType<()> {
    // While the service still runs: a scanner may take its time with a file
    disk::wait_until_free(file);
    let since = Instant::now();
    loop {
        let stopped = stop_program(place);
        super::test_step("stopped");
        let err = match stopped.map(|_| disk::rename_now(file, &place.bin)) {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(err)) if !disk::is_held(&err) => return Err(err).with_context(|| format!("can't replace {}", place.bin.display())),
            Ok(Err(err)) => hbb_common::anyhow::Error::from(err),
            Err(err) => err,
        };
        if since.elapsed() >= SWAP_LIMIT {
            return Err(err).with_context(|| format!("can't replace {}", place.bin.display()));
        }
        log::info!("{} is held, trying again: {err:#}", place.bin.display());
        std::thread::sleep(LOOK_EVERY);
    }
}

pub(crate) fn reload() -> ResultType<()> {
    Ok(())
}

pub(crate) fn restart() -> ResultType<()> {
    stop(SERVICE, STOP_LIMIT)?;
    start(SERVICE)
}

/// What a watcher has seen running, to count the starts nobody asked for.
#[derive(Debug, Default)]
struct Starts {
    service: u32,
    /// The process that has the sessions and the registration, a child of the
    /// service, and the Windows session it is in
    server: Option<(u32, u32)>,
    count: u32,
}

impl Starts {
    /// Takes one look. The service starts its server process anew in another
    /// Windows session when somebody signs in: that is no crash.
    fn look(&mut self, service: u32, server: Option<(u32, u32)>) -> u32 {
        if service > 0 && service != self.service {
            if self.service > 0 {
                self.count += 1;
            }
            self.service = service;
            self.server = None;
        }
        if let Some((pid, session)) = server {
            if self.server.map_or(false, |(before, there)| before != pid && there == session) {
                self.count += 1;
            }
            self.server = server;
        }
        self.count
    }
}

/// The service, how often it or its server process started again, and whether
/// it still runs another program than `BIN`.
pub(crate) fn service(place: &Place) -> ResultType<(Service, u32, bool)> {
    static STARTS: Mutex<Option<Starts>> = Mutex::new(None);
    let entry = open(SERVICE, ServiceAccess::QUERY_STATUS)?.with_context(|| format!("there is no service {SERVICE}"))?;
    let status = entry.query_status()?;
    let pid = status.process_id.unwrap_or(0);
    let running = status.current_state == ServiceState::Running;
    let server = if running {
        processes()?
            .into_iter()
            .find(|(child, parent)| *parent == pid && runs_bin(place, *child))
            .and_then(|(child, _)| Some((child, crate::platform::windows::get_session_id_of_process(child)?)))
    } else {
        None
    };
    let mut starts = STARTS.lock().unwrap_or_else(|err| err.into_inner());
    let count = starts.get_or_insert_with(Starts::default).look(if running { pid } else { 0 }, server);
    let outdated = running && pid > 0 && !runs_bin(place, pid);
    Ok((stands(status.current_state, outdated), count, outdated))
}

fn stands(state: ServiceState, outdated: bool) -> Service {
    match state {
        ServiceState::Running if outdated => Service::Starting,
        ServiceState::Running => Service::Up,
        ServiceState::StartPending | ServiceState::ContinuePending => Service::Starting,
        _ => Service::Down,
    }
}

// The watcher

fn watcher_info(place: &Place) -> ServiceInfo {
    ServiceInfo {
        name: WATCHER.into(),
        display_name: WATCHER.into(),
        service_type: ServiceType::OWN_PROCESS,
        // Brings the old version back after a power loss
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: place.old_bin(),
        launch_arguments: vec![WATCH_ARG.into()],
        dependencies: vec![],
        // LocalSystem
        account_name: None,
        account_password: None,
    }
}

/// Whether the watcher's service starts with the computer and runs the backup.
fn is_ours(start: ServiceStartType, command: &Path, place: &Place) -> bool {
    let program = place.old_bin();
    let ours = [format!("\"{}\" {WATCH_ARG}", program.display()), format!("{} {WATCH_ARG}", program.display())];
    start == ServiceStartType::AutoStart
        && ours.iter().any(|ours| command.to_string_lossy().eq_ignore_ascii_case(ours))
}

/// Installs and starts the watcher, all of it on the disk before this returns.
/// It runs as SYSTEM, so first of all nobody else may have a hand in its
/// program.
pub(crate) fn install_watcher(place: &Place) -> ResultType<()> {
    disk::check_updater(place)?;
    let info = watcher_info(place);
    let access = ServiceAccess::QUERY_CONFIG | ServiceAccess::CHANGE_CONFIG | ServiceAccess::START;
    let entry = match open(WATCHER, access)? {
        Some(entry) => {
            entry.change_config(&info).context("can't set up the update service")?;
            entry
        }
        None => manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?
            .create_service(&info, access)
            .context("can't make the update service")?,
    };
    entry.set_description(
        "Temporary: watches whether the new version of NeoDesk Headless works, and brings the one before back if not. It removes itself.",
    )?;
    // Whatever ends the watcher, a judge comes back until the verdict. The
    // last action of the list goes for every further time
    entry.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::Never,
        reboot_msg: None,
        command: None,
        actions: Some(vec![ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(5) }]),
    })?;
    entry.set_failure_actions_on_non_crash_failures(true)?;
    flush_registry()?;
    if !watcher_installed(place) {
        bail!("the update service is not as it was set up");
    }
    start_watcher()
}

/// Windows writes the registry to the disk when it sees fit, which can be long
/// after the swap.
fn flush_registry() -> ResultType<()> {
    use windows::Win32::System::Registry::{RegFlushKey, HKEY};
    let key = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(format!("SYSTEM\\CurrentControlSet\\Services\\{WATCHER}"), KEY_READ)
        .context("the update service is not in the registry")?;
    unsafe { RegFlushKey(HKEY(key.raw_handle() as _)) }
        .ok()
        .context("the registry can't be written to the disk")
}

pub(crate) fn start_watcher() -> ResultType<()> {
    start(WATCHER)
}

pub(crate) fn stop_watcher() {
    if let Err(err) = stop(WATCHER, STOP_LIMIT) {
        log::warn!("{err:#}");
    }
}

/// Whether the watcher's service runs its program, before anything is swapped.
pub(crate) fn check_watcher(place: &Place) -> ResultType<()> {
    let entry = open(WATCHER, ServiceAccess::QUERY_STATUS)?.context("the update service is gone")?;
    let status = entry.query_status()?;
    let runs = status.current_state == ServiceState::Running
        && runs(status.process_id.unwrap_or(0), &place.old_bin());
    if !runs || !watcher_installed(place) {
        bail!("the update service doesn't run");
    }
    Ok(())
}

/// Whether a start of the computer starts the watcher, and its program is there.
pub(crate) fn watcher_installed(place: &Place) -> bool {
    let config = open(WATCHER, ServiceAccess::QUERY_CONFIG)
        .and_then(|entry| Ok(entry.context("no such service")?.query_config()?));
    place.old_bin().is_file()
        && config.map_or(false, |config| is_ours(config.start_type, &config.executable_path, place))
}

/// Whether a finished or interrupted update left something.
pub(crate) fn has_leftovers(place: &Place) -> bool {
    place.stage().exists() || !matches!(open(WATCHER, ServiceAccess::QUERY_STATUS), Ok(None))
}

/// Removes the watcher and the stage with its program, the backup. The
/// watcher itself can only have its service removed, which is gone once it
/// ends; NeoDesk's service takes the stage away then (`settle`), as Windows
/// deletes no program that runs.
pub(crate) fn remove_watcher(place: &Place) -> ResultType<()> {
    let own = runs(std::process::id(), &place.old_bin());
    if !own {
        stop_watcher();
    }
    if let Some(entry) = open(WATCHER, ServiceAccess::DELETE)? {
        match entry.delete() {
            Err(err) if code(&err) != Some(ERROR_SERVICE_MARKED_FOR_DELETE) => {
                return Err(err).context("can't remove the update service");
            }
            _ => {}
        }
    }
    if own {
        return Ok(());
    }
    end_processes(&place.old_bin(), END_LIMIT)?;
    remove(&place.stage())
}

// The watcher as a service of Windows

/// Held from the stop of NeoDesk's service until it runs again.
static BUSY: Mutex<()> = Mutex::new(());
static STATUS: OnceLock<ServiceStatusHandle> = OnceLock::new();

/// Whoever stops the watcher waits meanwhile, so it doesn't leave NeoDesk
/// stopped.
pub(super) fn busy() -> MutexGuard<'static, ()> {
    BUSY.lock().unwrap_or_else(|err| err.into_inner())
}

/// `neodesk.exe --update-verify`, which Windows starts as the service
/// [`WATCHER`].
pub(crate) fn watch() -> ResultType<()> {
    service_dispatcher::start(WATCHER, ffi_watcher_main).context("this runs only as the update service")
}

define_windows_service!(ffi_watcher_main, watcher_main);

fn watcher_main(_arguments: Vec<OsString>) {
    if let Err(err) = run_watcher() {
        log::error!("The update service: {err:#}");
    }
}

fn tell(state: ServiceState, code: u32, wait: Duration) {
    let Some(status) = STATUS.get() else {
        return;
    };
    let told = status.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running { ServiceControlAccept::STOP } else { ServiceControlAccept::empty() },
        exit_code: if code == 0 { ServiceExitCode::Win32(0) } else { ServiceExitCode::ServiceSpecific(code) },
        checkpoint: 0,
        wait_hint: wait,
        process_id: None,
    });
    if let Err(err) = told {
        log::error!("Windows doesn't hear of the state {state:?}: {err}");
    }
}

fn run_watcher() -> ResultType<()> {
    let handler = |event| match event {
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        ServiceControl::Stop => {
            tell(ServiceState::StopPending, 0, SWAP_LIMIT + STOP_LIMIT);
            // Every step can be cut off (trial.rs), so it just ends
            std::thread::spawn(|| {
                let _busy = busy();
                log::info!("The update service was stopped");
                tell(ServiceState::Stopped, 0, Duration::ZERO);
                std::process::exit(0);
            });
            ServiceControlHandlerResult::NoError
        }
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = service_control_handler::register(WATCHER, handler)?;
    let _ = STATUS.set(status);
    tell(ServiceState::Running, 0, Duration::ZERO);
    let done = super::watcher::run();
    if let Err(err) = &done {
        // Windows starts it again
        log::error!("The update check stopped: {err:#}");
    }
    tell(ServiceState::Stopped, done.is_err() as u32, Duration::ZERO);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIN: &str = r"C:\Program Files\NeoDesk Headless\neodesk.exe";
    const SERVES: &str = r#""C:\Program Files\NeoDesk Headless\neodesk.exe" --service"#;

    #[test]
    fn the_installers_word_decides_and_an_install_before_it_by_its_service() {
        let of = |kind, command: Option<&str>| updates_itself(kind, command.map(OsStr::new), Path::new(BIN));
        assert!(of(Some("portable"), Some(SERVES)));
        assert!(of(None, Some(SERVES)), "install.ps1 from before the word");
        for kind in ["msi", "", "Portable"] {
            assert!(!of(Some(kind), Some(SERVES)), "{kind:?}");
        }
        for other in [
            r#""C:\Tools\neodesk.exe" --service"#,
            r#""C:\Program Files\NeoDesk Headless\neodesk.exe" --service --more"#,
            r#""C:\Program Files\NeoDesk Desktop\neodesk.exe" --service"#,
            BIN,
        ] {
            assert!(!of(None, Some(other)), "{other}");
            assert!(!of(Some("portable"), Some(other)), "{other}");
        }
        assert!(!of(Some("portable"), None) && !of(None, None), "no service, as after -Uninstall");
    }

    #[test]
    fn a_service_that_starts_again_and_again_is_counted() {
        let mut starts = Starts::default();
        assert_eq!(starts.look(0, None), 0);
        assert_eq!(starts.look(10, None), 0);
        assert_eq!(starts.look(10, Some((11, 1))), 0);
        // Its server process crashed
        assert_eq!(starts.look(10, None), 0);
        assert_eq!(starts.look(10, Some((12, 1))), 1);
        // The service itself, with a new server process: once
        assert_eq!(starts.look(0, None), 1);
        assert_eq!(starts.look(20, Some((21, 1))), 2);
        // Somebody signed in, the server process moved to their session
        assert_eq!(starts.look(20, Some((22, 2))), 2);
        assert_eq!(starts.look(20, Some((23, 2))), 3);
    }

    #[test]
    fn a_service_that_stopped_is_down_and_one_about_to_start_is_not() {
        assert_eq!(stands(ServiceState::Running, false), Service::Up);
        assert_eq!(stands(ServiceState::Running, true), Service::Starting);
        assert_eq!(stands(ServiceState::StartPending, false), Service::Starting);
        assert_eq!(stands(ServiceState::Stopped, false), Service::Down);
        assert_eq!(stands(ServiceState::StopPending, false), Service::Down);
    }

    #[test]
    fn the_watcher_starts_with_the_computer_from_the_backup() {
        let place = Place::system();
        let info = watcher_info(&place);
        let command = PathBuf::from(format!("\"{}\" {WATCH_ARG}", info.executable_path.display()));
        assert!(command.to_string_lossy().ends_with(r#"\NeoDesk Headless\update\stage\old\neodesk.exe" --update-verify"#), "{command:?}");
        assert!(is_ours(info.start_type, &command, &place));
        assert!(!is_ours(ServiceStartType::Disabled, &command, &place));
        assert!(!is_ours(info.start_type, Path::new(SERVES), &place));
    }
}
