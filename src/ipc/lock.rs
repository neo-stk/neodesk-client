//! The IPC side of the settings lock (settings_lock.rs,
//! neodeskapp/neodesk#439, #542): who sent a message, whether that process
//! may change the locked settings, and the [`SettingsLock`] messages that
//! unlock it. The server process of the installed service holds the lock at
//! the main IPC: on Windows it runs as LocalSystem, on Linux and macOS as
//! the person, started by the service. On Linux the root service holds it
//! at `_service` as well, against every process it did not start.

use super::{connect, Connection, Data, SettingsLock};
use crate::settings_lock::{PinCheck, Unlocked};
use hbb_common::{allow_err, bail, config::Config, log, tokio, ResultType};
use std::sync::Mutex;
use std::time::Instant;

/// The process at the other end of a main IPC connection.
pub(crate) struct Peer {
    pid: Option<u32>,
    /// Whether this process holds the lock (see the module).
    holds_lock: bool,
    /// LocalSystem, or an elevated administrator (not a token restricted
    /// with the Administrators group for deny only); root on Linux and
    /// macOS; at `_service` on Linux also a process the root service
    /// started (the person's server process).
    privileged: bool,
    /// Root itself at `_service`, by the socket's peer credentials, not a
    /// session host: the only peer allowed to pass a console password the
    /// root login-window process applied (neo-stk/neodesk#472).
    is_root: bool,
}

/// The listener of the tests that holds the lock as the service on
/// Windows does.
#[cfg(test)]
pub(crate) const TEST_LOCKED_POSTFIX: &str = "_nd_settings_lock";

/// The listener of the tests that holds the lock as the root service on
/// Linux does at `_service`.
#[cfg(test)]
pub(crate) const TEST_SERVICE_POSTFIX: &str = "_nd_settings_lock_service";

/// The listener of the tests that is the root service at `_service` for a
/// peer it started: the person's server process.
#[cfg(test)]
pub(crate) const TEST_SESSION_HOST_POSTFIX: &str = "_nd_session_host_service";

/// The listener of the tests that is the root service at `_service` for a
/// root peer: the login-window process (neo-stk/neodesk#472).
#[cfg(test)]
pub(crate) const TEST_ROOT_POSTFIX: &str = "_nd_root_service";

impl Peer {
    /// The peer of a connection to the listener of `postfix`.
    #[allow(unused_variables)]
    pub(crate) fn of(stream: &Connection, postfix: &str) -> Self {
        #[cfg(test)]
        if postfix == TEST_ROOT_POSTFIX {
            return Self {
                pid: stream.peer_pid(),
                holds_lock: true,
                privileged: true,
                is_root: true,
            };
        }
        #[cfg(test)]
        if postfix == TEST_SESSION_HOST_POSTFIX {
            return Self {
                pid: stream.peer_pid(),
                holds_lock: true,
                privileged: true,
                is_root: false,
            };
        }
        #[cfg(test)]
        if postfix == TEST_LOCKED_POSTFIX || postfix == TEST_SERVICE_POSTFIX {
            return Self {
                pid: stream.peer_pid(),
                holds_lock: true,
                privileged: false,
                is_root: false,
            };
        }
        #[cfg(windows)]
        if postfix.is_empty() {
            return Self::of_windows_main(stream);
        }
        // The server process the service started, at its main IPC
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if postfix.is_empty() {
            let holds_lock = crate::is_server() && crate::platform::is_installed();
            return Self {
                pid: stream.peer_pid(),
                holds_lock,
                privileged: holds_lock && stream.peer_uid() == Some(0),
                is_root: holds_lock && stream.peer_uid() == Some(0),
            };
        }
        // The root service, which takes the config of its own server
        // process and of root
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if postfix == crate::POSTFIX_SERVICE {
            let pid = stream.peer_pid();
            let uid = stream.peer_uid();
            let holds_lock = crate::platform::is_root();
            #[cfg(target_os = "linux")]
            let session_host = || pid.map_or(false, is_service_session_host);
            #[cfg(target_os = "macos")]
            let session_host = || match (uid, pid) {
                (Some(uid), Some(pid)) => crate::platform::macos::is_login_agent(uid, pid),
                _ => false,
            };
            return Self {
                pid,
                holds_lock,
                privileged: holds_lock && (uid == Some(0) || session_host()),
                is_root: holds_lock && uid == Some(0),
            };
        }
        Self {
            pid: None,
            holds_lock: false,
            privileged: false,
            is_root: false,
        }
    }

    /// The peer of a connection to the main pipe on Windows.
    #[cfg(windows)]
    fn of_windows_main(stream: &Connection) -> Self {
        let pid = stream.peer_pid();
        let holds_lock = crate::platform::is_root();
        // By the token of the pipe's other end, not by its process ID
        let privileged = holds_lock
            && stream.pipe_client_is_privileged().unwrap_or_else(|err| {
                log::warn!("The rights of the process {pid:?} on the main pipe can't be read: {err}");
                false
            });
        Self {
            pid,
            holds_lock,
            privileged,
            is_root: false,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn is_service_peer(&self) -> bool {
        self.holds_lock && self.privileged
    }

    /// Whether the peer is root itself at `_service` (not a session host),
    /// the only one allowed to pass a console password the login-window
    /// process applied (neo-stk/neodesk#472).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn is_root(&self) -> bool {
        self.is_root
    }

    /// Whether the peer may change the locked settings: always where this
    /// process holds no lock; else LocalSystem or root, an elevated
    /// administrator, or a process of the client that was unlocked and
    /// still runs.
    pub(crate) fn may_change_locked(&self) -> bool {
        !self.holds_lock || self.privileged || self.pid.map_or(false, is_unlocked)
    }

    /// Whether the peer may change the device's servers, or release them,
    /// while a block or an isolation of the device's IT is in force
    /// (response/mod.rs): LocalSystem or root and an elevated
    /// administrator; an unlocked process or the unlock PIN don't count.
    /// Where this process holds no lock, nothing is protected anyway.
    pub(crate) fn may_override_response(&self) -> bool {
        !self.holds_lock || self.privileged
    }

    /// Logs a locked change the peer may not make.
    pub(crate) fn refused(&self, what: &str) {
        log::warn!(
            "Refused {what} from the process {:?}: it is neither elevated nor unlocked",
            self.pid
        );
    }
}

/// A process of the client that was unlocked: on Windows the process
/// itself, opened with SYNCHRONIZE, which tells whether it still runs and
/// keeps its ID from going to another process meanwhile.
#[cfg(windows)]
struct Process(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for Process {}

#[cfg(windows)]
impl Process {
    fn open(pid: u32) -> Option<Self> {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
            .ok()
            .map(Self)
    }

    fn runs(&self) -> bool {
        use windows::Win32::{Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject};
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_TIMEOUT }
    }
}

#[cfg(windows)]
impl Drop for Process {
    fn drop(&mut self) {
        unsafe { windows::Win32::Foundation::CloseHandle(self.0) }.ok();
    }
}

/// An unlocked process on Linux and macOS: a process of the person's, as
/// the server process holding the lock is.
#[cfg(not(windows))]
struct Process(u32);

#[cfg(not(windows))]
impl Process {
    fn open(pid: u32) -> Option<Self> {
        let process = Self(pid);
        process.runs().then_some(process)
    }

    fn runs(&self) -> bool {
        unsafe { hbb_common::libc::kill(self.0 as _, 0) == 0 }
    }
}

/// Only the server reached through the service's root-owned launcher can
/// receive secrets. Its tray and other user-level descendants do not qualify.
#[cfg(target_os = "linux")]
fn is_service_session_host(pid: u32) -> bool {
    let proc = |pid, name| std::fs::read(format!("/proc/{pid}/{name}")).ok();
    let Some(args) = proc(pid, "cmdline") else {
        return false;
    };
    if args.split(|b| *b == 0).nth(1) != Some(b"--server") {
        return false;
    }
    let service = std::process::id();
    if !descends_from(pid, service) {
        return false;
    }
    let mut pid = pid;
    for _ in 0..4 {
        let Some(parent) = parent_of(pid) else {
            return false;
        };
        if parent == service {
            return true;
        }
        let root_launcher = proc(parent, "status")
            .and_then(|status| String::from_utf8(status).ok())
            .and_then(|status| {
                status.lines().find_map(|line| {
                    line.strip_prefix("Uid:")?
                        .split_whitespace()
                        .nth(1)?
                        .parse::<u32>()
                        .ok()
                })
            })
            == Some(0);
        if !root_launcher {
            return false;
        }
        pid = parent;
    }
    false
}

/// Whether the process `pid` is a child of `ancestor`, or a child's child
/// (the service starts its server process through sudo).
#[cfg(target_os = "linux")]
pub(crate) fn descends_from(pid: u32, ancestor: u32) -> bool {
    let mut pid = pid;
    for _ in 0..4 {
        match parent_of(pid) {
            Some(parent) if parent == ancestor => return true,
            Some(parent) if parent > 1 => pid = parent,
            _ => return false,
        }
    }
    false
}

/// The parent of the process `pid`, from /proc.
#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name in brackets may hold blanks; the state and the parent follow
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

fn is_unlocked(pid: u32) -> bool {
    UNLOCKED.lock().unwrap().holds(pid, Process::runs)
}

lazy_static::lazy_static! {
    static ref UNLOCKED: Mutex<Unlocked<Process>> = Mutex::new(Unlocked::default());
    static ref PIN_CHECK: Mutex<PinCheck> = Mutex::new(PinCheck::default());
}

/// Forgets every unlocked process, for a test that starts locked.
#[cfg(test)]
pub(crate) fn forget_unlocked() {
    *UNLOCKED.lock().unwrap() = Unlocked::default();
}

/// Unlocks the process `pid`, a process of the client in the session of
/// `by`. False when it is none.
fn unlock(pid: u32, by: Option<u32>) -> bool {
    #[cfg(windows)]
    {
        let session = crate::platform::windows::get_session_id_of_process;
        if by.and_then(session).is_none() || session(pid) != by.and_then(session) {
            log::warn!("Not unlocking the process {pid}: it runs in another session");
            return false;
        }
        if let Err(err) = super::ensure_peer_executable_matches_current_by_pid_opt(Some(pid), "") {
            log::warn!("Not unlocking the process {pid}: {err}");
            return false;
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = by;
        if let Err(err) = super::ipc_auth::ensure_peer_executable_matches_current_by_pid(pid, "") {
            log::warn!("Not unlocking the process {pid}: {err}");
            return false;
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let _ = by;
    match Process::open(pid) {
        Some(process) => {
            UNLOCKED.lock().unwrap().add(pid, process);
            log::info!("Unlocked the settings for the process {pid}");
            true
        }
        None => false,
    }
}

/// The holder's answer to a [`Data::SettingsLock`] message.
pub(crate) async fn serve(request: SettingsLock, stream: &mut Connection, peer: &Peer) {
    let answer = match request {
        // An elevated process (Unlock with administrator rights) unlocks
        // the window that started it
        SettingsLock::Unlock(pid) => {
            if !peer.holds_lock {
                true
            } else if peer.privileged {
                unlock(pid, peer.pid)
            } else {
                peer.refused("unlocking another process");
                false
            }
        }
        SettingsLock::Pin(pin) => {
            let pin_set = !Config::is_disable_unlock_pin() && !Config::get_unlock_pin().is_empty();
            let right = pin_set
                && PIN_CHECK
                    .lock()
                    .unwrap()
                    .check(&Config::get_unlock_pin(), &pin, Instant::now());
            if !right {
                log::warn!("Wrong unlock PIN from the process {:?}", peer.pid);
            }
            right
                && (!peer.holds_lock
                    || peer.privileged
                    || peer.pid.map_or(false, |pid| unlock(pid, Some(pid))))
        }
        SettingsLock::AskPin => {
            !Config::is_disable_unlock_pin() && !Config::get_unlock_pin().is_empty()
        }
        SettingsLock::Answer(_) => return,
    };
    allow_err!(
        stream
            .send(&Data::SettingsLock(SettingsLock::Answer(answer)))
            .await
    );
}

/// From an administrator's process: asks the server process to release the
/// block and the isolation of the device's IT. The answer is "released",
/// "none" (nothing was in force) or "refused".
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
pub async fn response_release() -> ResultType<String> {
    // The service of a Mac an organization manages owns the isolation
    #[cfg(target_os = "macos")]
    if crate::onboard::is_installed_companion() {
        let mut conn = crate::ipc::connect_service(1000).await?;
        conn.send(&Data::NdResponseRelease(None)).await?;
        return match conn.next_timeout(15000).await? {
            Some(Data::NdResponseRelease(Some(answer))) => Ok(answer),
            _ => bail!("no answer to the release"),
        };
    }
    let mut conn = connect(1000, "").await?;
    conn.send(&Data::NdResponseRelease(None)).await?;
    match conn.next_timeout(15000).await? {
        Some(Data::NdResponseRelease(Some(answer))) => Ok(answer),
        _ => bail!("no answer to the release"),
    }
}

/// The answer to `--clear-unattended-access` (ipc/command.rs): only LocalSystem or
/// root and an elevated administrator may (an unlocked process or the
/// unlock PIN don't count).
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) async fn serve_unattended_clear(stream: &mut Connection, peer: &Peer) {
    let answer = if !peer.may_override_response() {
        peer.refused("a clear of the server's unattended access decision");
        "refused"
    } else if crate::onboard::clear_unattended_access() {
        "cleared"
    } else {
        "none"
    };
    allow_err!(stream.send(&Data::NdUnattendedClear(Some(answer.to_owned()))).await);
}

/// The server process's side of [`response_release`].
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) async fn serve_response_release(stream: &mut Connection, peer: &Peer) {
    let answer = if !peer.may_override_response() {
        peer.refused("a release of the block or isolation of the device's IT");
        "refused"
    } else if crate::response::release_local("release command") {
        "released"
    } else {
        "none"
    };
    allow_err!(stream.send(&Data::NdResponseRelease(Some(answer.to_owned()))).await);
}

#[tokio::main(flavor = "current_thread")]
async fn ask(request: SettingsLock) -> ResultType<bool> {
    let mut conn = connect(1000, "").await?;
    conn.send(&Data::SettingsLock(request)).await?;
    match conn.next_timeout(3000).await? {
        Some(Data::SettingsLock(SettingsLock::Answer(answer))) => Ok(answer),
        _ => bail!("no answer to the settings lock"),
    }
}

/// From an elevated process: unlocks the window `pid` that asked for it.
pub fn unlock_process(pid: u32) -> ResultType<bool> {
    ask(SettingsLock::Unlock(pid))
}

/// Unlocks this process with the unlock PIN; false for a wrong PIN.
pub fn unlock_with_pin(pin: String) -> bool {
    ask(SettingsLock::Pin(pin)).unwrap_or(false)
}

/// Whether an unlock PIN is set.
pub fn is_unlock_pin_set() -> bool {
    ask(SettingsLock::AskPin).unwrap_or(false)
}

#[cfg(test)]
mod response_rights_tests {
    use super::Peer;

    /// The release of a block or isolation and a change of the servers
    /// while one is in force (response/mod.rs) are an administrator's: a
    /// standard user's process at a lock-holding listener can't, whatever
    /// unlocked it for the other locked settings.
    #[test]
    fn only_an_administrator_overrides_the_response_lock() {
        let peer = |holds_lock, privileged| Peer { pid: Some(4242), holds_lock, privileged, is_root: false };
        assert!(!peer(true, false).may_override_response());
        assert!(peer(true, true).may_override_response());
        // Where this process holds no lock, nothing is protected anyway
        assert!(peer(false, false).may_override_response());
    }
}
