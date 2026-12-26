use crate::ipc::{Connection, ConnectionTmpl};
#[cfg(all(windows, not(feature = "flutter")))]
use hbb_common::sha2::{Digest, Sha256};
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use hbb_common::{anyhow, bail, log, ResultType};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use hbb_common::{
    libc,
    tokio::io::{AsyncRead, AsyncWrite},
};
#[cfg(windows)]
use parity_tokio_ipc::SecurityAttributes;
#[cfg(windows)]
use std::io;
#[cfg(all(windows, not(feature = "flutter")))]
use std::io::Read;
#[cfg(target_os = "macos")]
use std::os::unix::{fs::MetadataExt, io::AsRawFd as _};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::io::RawFd;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
#[cfg(windows)]
use windows::Win32::{
    Foundation::HANDLE,
    System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
};

/// Whether processes of other accounts connect to the pipe of `postfix`: the
/// main IPC (the person's window reaches the service's server process) and
/// the service's own pipes. They get [`shared_pipe_security_attributes`].
#[cfg(windows)]
#[inline]
pub(crate) fn is_shared_pipe_on_windows(postfix: &str) -> bool {
    postfix.is_empty() || hbb_common::config::is_service_ipc_postfix(postfix)
}

/// Access a client of a shared pipe gets: FILE_GENERIC_READ and
/// FILE_WRITE_DATA. Not FILE_CREATE_PIPE_INSTANCE (FILE_APPEND_DATA), which
/// GENERIC_WRITE includes.
#[cfg(windows)]
const PIPE_CLIENT_ACCESS: u32 = 0x0012_008B;

/// The DACL of a shared pipe (L442). LocalSystem and the account that runs
/// this process (LocalSystem for the service) may do anything with it. Any
/// other signed-in account may only connect, read and write: it may not
/// create instances of the pipe's name, so once the service runs no other
/// process can answer the window in its place.
#[cfg(windows)]
pub(crate) fn shared_pipe_security_attributes() -> io::Result<SecurityAttributes> {
    let user_sid = crate::platform::windows::current_process_user_sid_string().map_err(|err| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("failed to resolve current process SID: {}", err),
        )
    })?;
    // `D:P` protected DACL; `(A;;GA;;;SY)` and `(A;;GA;;;{user_sid})`
    // GENERIC_ALL; `(A;;0x12008b;;;AU)` PIPE_CLIENT_ACCESS to Authenticated
    // Users
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})(A;;{PIPE_CLIENT_ACCESS:#x};;;AU)");
    SecurityAttributes::from_sddl(&sddl).map_err(|err| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("failed to build shared pipe security attributes from SDDL '{sddl}': {err}"),
        )
    })
}

/// Opens the client end of the pipe at `path` with [`PIPE_CLIENT_ACCESS`]
/// rather than GENERIC_READ | GENERIC_WRITE, which a shared pipe refuses to
/// other accounts (L442), and with identification-level impersonation only.
/// Waits while all instances are busy, as parity_tokio_ipc does.
#[cfg(windows)]
pub(crate) async fn connect_pipe(path: &str) -> io::Result<parity_tokio_ipc::ConnectionClient> {
    use std::os::windows::{fs::OpenOptionsExt, io::IntoRawHandle};
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_WRITE_DATA: u32 = 0x0000_0002;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const ERROR_PIPE_BUSY: i32 = 231;
    loop {
        match fs::OpenOptions::new()
            .access_mode(GENERIC_READ | FILE_WRITE_DATA)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)
        {
            Ok(file) => {
                // SAFETY: the handle is a pipe client opened for overlapped
                // I/O and owned by nothing else
                return unsafe {
                    parity_tokio_ipc::ConnectionClient::from_raw_handle(file.into_raw_handle())
                };
            }
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {}
            Err(err) => return Err(err),
        }
        hbb_common::tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(windows)]
#[inline]
pub(crate) fn portable_service_listener_security_attributes() -> io::Result<SecurityAttributes> {
    let user_sid = crate::platform::windows::current_process_user_sid_string().map_err(|err| {
        io::Error::new(
            io::ErrorKind::Other,
            format!("failed to resolve current process SID: {}", err),
        )
    })?;
    // SDDL:
    // - `D:P`                => protected DACL (no inherited ACEs)
    // - `(A;;GA;;;SY)`       => allow GENERIC_ALL to LocalSystem
    // - `(A;;GA;;;{user_sid})` => allow GENERIC_ALL to current process user SID
    // References:
    // - Security Descriptor String Format: https://learn.microsoft.com/en-us/windows/win32/secauthz/security-descriptor-string-format
    // - ACE strings in SDDL: https://learn.microsoft.com/en-us/windows/win32/secauthz/ace-strings
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;{user_sid})");
    SecurityAttributes::from_sddl(&sddl).map_err(|err| {
        io::Error::new(
            io::ErrorKind::Other,
            format!(
                "failed to build portable service listener security attributes from SDDL '{}': {}",
                sddl, err
            ),
        )
    })
}

#[cfg(target_os = "macos")]
#[inline]
fn macos_service_ipc_allows_gui_and_service_binaries(
    peer_exe: &Path,
    current_exe: &Path,
    postfix: &str,
) -> bool {
    if postfix != crate::POSTFIX_SERVICE {
        return false;
    }
    let Some(peer_dir) = peer_exe.parent() else {
        return false;
    };
    let Some(current_dir) = current_exe.parent() else {
        return false;
    };
    // The service, and the app at the login window, run from root's copy of the app, the person's
    // app from /Applications (platform/macos/service_copy.rs)
    if !executable_paths_match(peer_dir, current_dir)
        && !crate::platform::macos::service_copy::both_installed(
            peer_dir,
            current_dir,
            &crate::platform::macos::app_link::installed_bundles(&crate::get_app_name()),
        )
    {
        return false;
    }

    // On installed macOS builds, `_service` is listened by the `service` binary while the GUI
    // process connects from the app executable within the same app bundle.
    let gui_exe_name = std::ffi::OsString::from(crate::get_app_name());
    let gui_exe = gui_exe_name.as_os_str();
    let service_exe = std::ffi::OsStr::new("service");
    let allowed_exe = [Some(gui_exe), Some(service_exe)];
    let peer_name = peer_exe.file_name();
    let current_name = current_exe.file_name();
    allowed_exe
        .iter()
        .any(|name| os_str_eq_ignore_ascii_case(peer_name, *name))
        && allowed_exe
            .iter()
            .any(|name| os_str_eq_ignore_ascii_case(current_name, *name))
}

#[cfg(target_os = "windows")]
#[inline]
fn windows_portable_service_ipc_allows_logon_helper_executable(
    _peer_exe: &Path,
    postfix: &str,
) -> bool {
    if postfix != "_portable_service" {
        return false;
    }
    #[cfg(feature = "flutter")]
    {
        false
    }
    #[cfg(not(feature = "flutter"))]
    {
        let Some((_, expected)) = crate::platform::windows::portable_service_logon_helper_paths()
        else {
            return false;
        };
        let Ok(expected) = fs::canonicalize(expected) else {
            return false;
        };
        let Ok(current_exe) = current_exe_canonical_path() else {
            return false;
        };
        portable_service_helper_is_trusted(_peer_exe, &expected, &current_exe)
    }
}

#[cfg(windows)]
#[inline]
pub(crate) fn is_allowed_windows_session_scoped_peer(
    client_is_system: bool,
    client_session_id: Option<u32>,
    expected_session_id: Option<u32>,
) -> bool {
    client_is_system
        || matches!(
            (client_session_id, expected_session_id),
            (Some(client), Some(expected)) if client == expected
        )
}

/// Whether a peer in `peer_session` counts as one of the server's session
/// on the main IPC channel: the server in `server_session` shows the
/// sign-in screen while the person works in `peer_session` over Remote
/// Desktop (neodesk#821). Had the service started the server in the
/// person's session, it would trust them the same; this way their tray
/// and the connection window, which tells them about a session, reach it.
#[cfg(windows)]
fn peer_in_person_session(peer_session: Option<u32>, server_session: Option<u32>) -> bool {
    let (Some(peer), Some(server)) = (peer_session, server_session) else {
        return false;
    };
    peer != server && crate::platform::windows::person_session_beside(server) == Some(peer)
}

#[cfg(windows)]
#[inline]
fn is_allowed_windows_portable_service_peer(
    client_is_system: Option<bool>,
    _client_session_id: Option<u32>,
    _expected_session_id: Option<u32>,
) -> bool {
    // Portable-service listener DACL includes SYSTEM and current-process SID.
    // In the portable-service path, current process is expected to run as SYSTEM,
    // and the higher-layer peer policy stays SYSTEM-only.
    matches!(client_is_system, Some(true))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[inline]
pub(crate) fn is_allowed_service_peer_uid(peer_uid: u32, active_uid: Option<u32>) -> bool {
    // Root is allowed at the UID gate because the service side may run as root.
    // Callers still enforce executable matching before accepting service-scoped peers.
    peer_uid == 0 || active_uid.is_some_and(|uid| uid == peer_uid)
}

#[cfg(target_os = "macos")]
#[inline]
fn console_owner_uid() -> Option<u32> {
    fs::metadata("/dev/console")
        .ok()
        .map(|metadata| metadata.uid())
}

#[cfg(target_os = "macos")]
#[inline]
fn active_uid_strict() -> Option<u32> {
    if let Some((_, uid)) = crate::platform::macos::console_user_behind_root_owner() {
        return Some(uid);
    }
    // Prefer the filesystem metadata over parsing external command output.
    console_owner_uid()
}

#[cfg(target_os = "linux")]
#[inline]
fn active_uid_strict() -> Option<u32> {
    let reported_uid_raw = crate::platform::linux::get_active_userid();
    let trimmed = reported_uid_raw.trim();
    if let Ok(uid) = trimmed.parse::<u32>() {
        return Some(uid);
    }
    if trimmed.is_empty() {
        log::debug!("Failed to resolve active user uid on linux: active uid is empty");
    } else {
        log::warn!("Failed to parse active user uid on linux: '{}'", trimmed);
    }
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
pub(crate) fn active_uid() -> Option<u32> {
    active_uid_strict()
}

/// The active session uid read ONLY from the service-loop cache, never from a fresh (blocking) seat0
/// lookup. `None` on a cache miss. For hot, latency-sensitive, fail-closed re-auth on an async runtime
/// thread (the `_drm` per-frame re-auth), where a blocking `loginctl` per frame would stall the stream.
// Gated with the feature, not just the OS: the `_drm` per-frame re-auth is its only caller, so a
// drm-off Linux build would carry it as dead code and warn about it.
#[cfg(all(target_os = "linux", feature = "drm"))]
#[inline]
pub(crate) fn active_uid_cached() -> Option<u32> {
    crate::platform::linux::get_active_userid_cached()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
pub(crate) fn peer_uid_from_fd(fd: RawFd) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        return peer_cred_from_fd(fd).map(|cred| cred.uid as u32);
    }
    #[cfg(target_os = "macos")]
    {
        let mut uid = 0;
        let mut gid = 0;
        if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } == 0 {
            Some(uid as u32)
        } else {
            None
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
fn peer_pid_from_fd(fd: RawFd) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        return peer_cred_from_fd(fd).and_then(|cred| (cred.pid > 0).then_some(cred.pid as u32));
    }
    #[cfg(target_os = "macos")]
    {
        let mut pid = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as _;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                &mut pid as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        if rc == 0 && pid > 0 {
            Some(pid as _)
        } else {
            None
        }
    }
}

#[cfg(target_os = "linux")]
#[inline]
fn peer_cred_from_fd(fd: RawFd) -> Option<libc::ucred> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as _;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 {
        Some(cred)
    } else {
        None
    }
}

/// The installed program now at the path of `exe`, which Linux names
/// `<path> (deleted)` once a package update replaced the file: only when
/// root alone can write that path (unix_peer::only_root_writes). The path
/// is checked as the program ran from it, so it must not pass through a
/// link: the kernel names a program by its real path, and a link in a
/// folder of the person's could point anywhere.
#[cfg(target_os = "linux")]
fn replaced_installed_program(exe: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let path = PathBuf::from(exe.to_str().and_then(super::unix_peer::replaced_program_path)?);
    if fs::canonicalize(&path).ok()? != path {
        return None;
    }
    let chain = path
        .ancestors()
        .map(|p| fs::symlink_metadata(p).ok().map(|m| (m.uid(), m.mode())))
        .collect::<Option<Vec<_>>>()?;
    super::unix_peer::only_root_writes(&chain).then_some(path)
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
#[inline]
fn current_exe_canonical_path() -> ResultType<PathBuf> {
    let current = std::env::current_exe()
        .map_err(|err| anyhow::anyhow!("Failed to resolve current executable path: {}", err))?;
    // A package update replaced this program's file while it runs: compare
    // peers with the installed program now at its path
    #[cfg(target_os = "linux")]
    if let Some(path) = replaced_installed_program(&current) {
        return Ok(path);
    }
    fs::canonicalize(&current).map_err(|err| {
        anyhow::anyhow!(
            "Failed to canonicalize current executable path '{}': {}",
            current.display(),
            err
        )
        .into()
    })
}

#[cfg(target_os = "linux")]
#[inline]
fn peer_exe_canonical_path_by_pid(peer_pid: u32) -> ResultType<PathBuf> {
    let proc_exe = PathBuf::from(format!("/proc/{peer_pid}/exe"));
    let peer_exe = fs::read_link(&proc_exe).map_err(|err| {
        anyhow::anyhow!(
            "Failed to read peer executable link '{}': {}",
            proc_exe.display(),
            err
        )
    })?;
    // A window still running the program a package update replaced: the
    // installed program now at its path, as for this process
    if let Some(path) = replaced_installed_program(&peer_exe) {
        return Ok(path);
    }
    fs::canonicalize(&peer_exe).map_err(|err| {
        anyhow::anyhow!(
            "Failed to canonicalize peer executable path '{}': {}",
            peer_exe.display(),
            err
        )
        .into()
    })
}

#[cfg(target_os = "macos")]
#[inline]
fn peer_exe_canonical_path_by_pid(peer_pid: u32) -> ResultType<PathBuf> {
    const PROC_PIDPATH_BUF_SIZE: usize = libc::PROC_PIDPATHINFO_MAXSIZE as _;
    let mut buffer = vec![0u8; PROC_PIDPATH_BUF_SIZE];
    let length = unsafe {
        libc::proc_pidpath(
            peer_pid as _,
            buffer.as_mut_ptr() as _,
            PROC_PIDPATH_BUF_SIZE as _,
        )
    };
    if length <= 0 {
        bail!("Failed to query peer process path from pid {}", peer_pid);
    }
    buffer.truncate(length as _);
    let path = PathBuf::from(String::from_utf8_lossy(&buffer).to_string());
    fs::canonicalize(&path).map_err(|err| {
        anyhow::anyhow!(
            "Failed to canonicalize peer executable path '{}': {}",
            path.display(),
            err
        )
        .into()
    })
}

#[cfg(target_os = "windows")]
#[inline]
fn peer_exe_canonical_path_by_pid(peer_pid: u32) -> ResultType<PathBuf> {
    let path = crate::platform::windows::get_process_executable_path(peer_pid)?;
    fs::canonicalize(&path).map_err(|err| {
        anyhow::anyhow!(
            "Failed to canonicalize peer executable path '{}': {}",
            path.display(),
            err
        )
        .into()
    })
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
#[inline]
pub(crate) fn executable_paths_match(left: &Path, right: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        // Callers pass paths resolved through fs::canonicalize() first, so NT
        // namespace paths and 8.3 short names are expected to be resolved before
        // this check. Keep this normalization limited to remaining Win32 spelling
        // differences.
        fn normalize(path: &Path) -> String {
            let mut normalized = path.to_string_lossy().replace('/', "\\");
            if let Some(stripped) = normalized.strip_prefix(r"\\?\") {
                normalized = stripped.to_owned();
            }
            normalized.to_ascii_lowercase()
        }
        return normalize(left) == normalize(right);
    }
    #[cfg(target_os = "macos")]
    {
        return paths_refer_to_same_file(left, right);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        left == right
    }
}

#[cfg(target_os = "macos")]
#[inline]
fn paths_refer_to_same_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    let (Ok(left), Ok(right)) = (fs::metadata(left), fs::metadata(right)) else {
        return false;
    };
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(target_os = "macos")]
#[inline]
fn os_str_eq_ignore_ascii_case(
    left: Option<&std::ffi::OsStr>,
    right: Option<&std::ffi::OsStr>,
) -> bool {
    let (Some(left), Some(right)) = (left, right) else {
        return false;
    };
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

#[cfg(all(windows, not(feature = "flutter")))]
#[inline]
fn file_sha256(path: &Path) -> ResultType<[u8; 32]> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8 * 1024];
    loop {
        let read_bytes = file.read(&mut buffer)?;
        if read_bytes == 0 {
            break;
        }
        hasher.update(&buffer[..read_bytes]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(all(windows, not(feature = "flutter")))]
#[inline]
fn portable_service_helper_is_trusted(
    peer_exe: &Path,
    expected_exe: &Path,
    current_exe: &Path,
) -> bool {
    if !executable_paths_match(peer_exe, expected_exe) {
        return false;
    }
    let peer_hash = match file_sha256(peer_exe) {
        Ok(hash) => hash,
        Err(err) => {
            log::warn!(
                "Failed to hash peer portable helper executable '{}': {}",
                peer_exe.display(),
                err
            );
            return false;
        }
    };
    let current_hash = match file_sha256(current_exe) {
        Ok(hash) => hash,
        Err(err) => {
            log::warn!(
                "Failed to hash current executable '{}' for portable helper trust check: {}",
                current_exe.display(),
                err
            );
            return false;
        }
    };
    peer_hash == current_hash
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
#[inline]
pub(super) fn ensure_peer_executable_matches_current_by_pid(
    peer_pid: u32,
    postfix: &str,
) -> ResultType<()> {
    let peer_exe = peer_exe_canonical_path_by_pid(peer_pid)?;
    let current_exe = current_exe_canonical_path()?;
    if executable_paths_match(&peer_exe, &current_exe) {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if macos_service_ipc_allows_gui_and_service_binaries(&peer_exe, &current_exe, postfix) {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    if windows_portable_service_ipc_allows_logon_helper_executable(&peer_exe, postfix) {
        return Ok(());
    }
    bail!(
        "Peer executable path mismatch on ipc channel '{}': peer_pid={}, peer_exe='{}', current_exe='{}'",
        postfix,
        peer_pid,
        peer_exe.display(),
        current_exe.display()
    );
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
#[inline]
pub(crate) fn ensure_peer_executable_matches_current_by_pid_opt(
    peer_pid: Option<u32>,
    postfix: &str,
) -> ResultType<()> {
    let peer_pid = peer_pid.ok_or_else(|| {
        anyhow::anyhow!("Failed to resolve peer pid on ipc channel '{}'", postfix)
    })?;
    ensure_peer_executable_matches_current_by_pid(peer_pid, postfix)
}

#[cfg(target_os = "linux")]
#[inline]
pub(crate) fn ensure_peer_executable_matches_current_by_fd(
    fd: RawFd,
    postfix: &str,
) -> ResultType<()> {
    let peer_pid = peer_pid_from_fd(fd).ok_or_else(|| {
        anyhow::anyhow!("Failed to resolve peer pid on ipc channel '{}'", postfix)
    })?;
    ensure_peer_executable_matches_current_by_pid(peer_pid, postfix)
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
const UNAUTHORIZED_IPC_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct UnauthorizedIpcLogThrottle {
    last_log_at: Option<std::time::Instant>,
    suppressed: u64,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
impl UnauthorizedIpcLogThrottle {
    #[inline]
    fn on_reject(&mut self, now: std::time::Instant) -> Option<u64> {
        if let Some(last) = self.last_log_at {
            if now.saturating_duration_since(last) < UNAUTHORIZED_IPC_LOG_INTERVAL {
                self.suppressed += 1;
                return None;
            }
        }
        self.last_log_at = Some(now);
        Some(std::mem::take(&mut self.suppressed))
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
#[inline]
fn throttled_unauthorized_ipc_log(
    throttle_cell: &OnceLock<Mutex<UnauthorizedIpcLogThrottle>>,
    emit: impl FnOnce(u64),
) {
    let throttle = throttle_cell.get_or_init(|| Mutex::new(UnauthorizedIpcLogThrottle::default()));
    let should_log = match throttle.lock() {
        Ok(mut throttle) => throttle.on_reject(std::time::Instant::now()),
        Err(_) => Some(0),
    };
    if let Some(suppressed) = should_log {
        emit(suppressed);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
fn log_rejected_service_connection(postfix: &str, peer_uid: Option<u32>, active_uid: Option<u32>) {
    static LOG_THROTTLE: OnceLock<Mutex<UnauthorizedIpcLogThrottle>> = OnceLock::new();
    throttled_unauthorized_ipc_log(&LOG_THROTTLE, |suppressed| {
        if suppressed > 0 {
            log::warn!(
                "Rejected unauthorized connection on protected service-scoped IPC channel: postfix={}, peer_uid={:?}, active_uid={:?} (suppressed {} similar events)",
                postfix,
                peer_uid,
                active_uid,
                suppressed
            );
        } else {
            log::warn!(
                "Rejected unauthorized connection on protected service-scoped IPC channel: postfix={}, peer_uid={:?}, active_uid={:?}",
                postfix,
                peer_uid,
                active_uid
            );
        }
    });
}

#[cfg(target_os = "linux")]
#[inline]
pub(crate) fn log_rejected_uinput_connection(
    postfix: &str,
    peer_uid: Option<u32>,
    active_uid: Option<u32>,
) {
    static LOG_THROTTLE: OnceLock<Mutex<UnauthorizedIpcLogThrottle>> = OnceLock::new();
    throttled_unauthorized_ipc_log(&LOG_THROTTLE, |suppressed| {
        if suppressed > 0 {
            log::warn!(
                "Rejected unauthorized connection on uinput ipc channel: postfix={}, peer_uid={:?}, active_uid={:?} (suppressed {} similar events)",
                postfix,
                peer_uid,
                active_uid,
                suppressed
            );
        } else {
            log::warn!(
                "Rejected unauthorized connection on uinput ipc channel: postfix={}, peer_uid={:?}, active_uid={:?}",
                postfix,
                peer_uid,
                active_uid
            );
        }
    });
}

#[cfg(windows)]
#[inline]
pub(crate) fn log_rejected_windows_ipc_connection(
    postfix: &str,
    peer_pid: Option<u32>,
    peer_session_id: Option<u32>,
    expected_session_id: Option<u32>,
    peer_is_system: Option<bool>,
    peer_is_elevated: Option<bool>,
) {
    static LOG_THROTTLE: OnceLock<Mutex<UnauthorizedIpcLogThrottle>> = OnceLock::new();
    throttled_unauthorized_ipc_log(&LOG_THROTTLE, |suppressed| {
        if suppressed > 0 {
            log::warn!(
                "Rejected unauthorized connection on ipc channel: postfix={}, peer_pid={:?}, peer_session_id={:?}, expected_session_id={:?}, peer_is_system={:?}, peer_is_elevated={:?} (suppressed {} similar events)",
                postfix,
                peer_pid,
                peer_session_id,
                expected_session_id,
                peer_is_system,
                peer_is_elevated,
                suppressed
            );
        } else {
            log::warn!(
                "Rejected unauthorized connection on ipc channel: postfix={}, peer_pid={:?}, peer_session_id={:?}, expected_session_id={:?}, peer_is_system={:?}, peer_is_elevated={:?}",
                postfix,
                peer_pid,
                peer_session_id,
                expected_session_id,
                peer_is_system,
                peer_is_elevated
            );
        }
    });
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn authorize_service_scoped_ipc_connection(stream: &Connection, postfix: &str) -> bool {
    let peer_pid = stream.peer_pid();
    let (authorized, peer_uid, active_uid) = stream.service_authorization_status();
    if !authorized {
        log_rejected_service_connection(postfix, peer_uid, active_uid);
        return false;
    }
    if let Err(err) = ensure_peer_executable_matches_current_by_pid_opt(peer_pid, postfix) {
        log::warn!(
            "Rejected unauthorized connection on protected service-scoped IPC channel due to executable mismatch: postfix={}, peer_pid={:?}, err={}",
            postfix,
            peer_pid,
            err
        );
        return false;
    }
    // The path says where a program lies, and an administrator's process can
    // put another one into /Applications
    #[cfg(target_os = "macos")]
    if let Some(why) = crate::platform::macos::peer_code::peer_refusal(stream.inner.get_ref().as_raw_fd()) {
        log::warn!("Rejected a connection on the service's socket: postfix={postfix}, peer_pid={peer_pid:?}, {why}");
        return false;
    }
    true
}

/// The run of the program at the other end of a connection.
#[cfg(target_os = "macos")]
pub(super) fn peer_run(stream: &Connection) -> Option<crate::platform::macos::peer_code::Token> {
    crate::platform::macos::peer_code::peer_token(stream.inner.get_ref().as_raw_fd())
}

/// Whether a message on the service's socket is still from the program that
/// was let in: the same run of it, and still this app's.
#[cfg(target_os = "macos")]
pub(super) fn is_still_the_peer(
    stream: &Connection,
    run: Option<crate::platform::macos::peer_code::Token>,
    postfix: &str,
) -> bool {
    use crate::platform::macos::peer_code;
    let why = match peer_code::same_run(run, peer_run(stream)) {
        true => peer_code::peer_refusal(stream.inner.get_ref().as_raw_fd()),
        false => Some("it is another program by now"),
    };
    if let Some(why) = why {
        log::warn!("Dropped a connection on the service's socket: postfix={postfix}, {why}");
    }
    why.is_none()
}

/// The main IPC listener's check of a peer at accept (ipc/unix_peer.rs).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn authorize_unix_main_ipc_connection(stream: &Connection) -> bool {
    authorize_unix_main_ipc_connection_as(stream, crate::platform::is_installed())
}

/// [`authorize_unix_main_ipc_connection`] for a listener that is
/// `installed` or not.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn authorize_unix_main_ipc_connection_as(stream: &Connection, installed: bool) -> bool {
    account_listener_admits(stream, "", installed)
}

/// The check of a peer at accept on one of the account's other sockets
/// (`_cm`, `_pa`, `_url`, `_whiteboard`), by the main socket's rule. Always
/// true elsewhere: there a pipe's own access list decides.
pub(crate) fn authorize_account_ipc_connection(_stream: &Connection, _postfix: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return account_listener_admits(_stream, _postfix, crate::platform::is_installed());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    true
}

/// Whether a client of one of these sockets talks to the listener it
/// reached there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn is_account_listener<T>(stream: &ConnectionTmpl<T>, postfix: &str) -> bool
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin + std::os::unix::io::AsRawFd,
{
    super::unix_peer::talks_to_account_listener(
        stream.peer_uid(),
        unsafe { libc::geteuid() },
        crate::platform::is_installed(),
        || super::unix_peer::counts_as_this_app(peer_program(stream.peer_pid(), postfix), postfix),
    )
}

/// What can be told about the program of a peer of this account.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn peer_program(peer_pid: Option<u32>, postfix: &str) -> super::unix_peer::PeerProgram {
    use super::unix_peer::PeerProgram;
    #[cfg(target_os = "linux")]
    if let Some(pid) = peer_pid {
        if matches!(fs::read_link(format!("/proc/{pid}/exe")), Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied)
        {
            return PeerProgram::Hidden;
        }
    }
    match ensure_peer_executable_matches_current_by_pid_opt(peer_pid, postfix) {
        Ok(()) => PeerProgram::Same,
        Err(_) => PeerProgram::Other,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn account_listener_admits(stream: &Connection, postfix: &str, installed: bool) -> bool {
    let peer_uid = stream.peer_uid();
    let peer_pid = stream.peer_pid();
    let server_uid = unsafe { libc::geteuid() };
    let admitted = super::unix_peer::main_listener_admits(
        peer_uid,
        server_uid,
        installed,
        || super::unix_peer::counts_as_this_app(peer_program(peer_pid, postfix), postfix),
    );
    if !admitted {
        static LOG_THROTTLE: OnceLock<Mutex<UnauthorizedIpcLogThrottle>> = OnceLock::new();
        throttled_unauthorized_ipc_log(&LOG_THROTTLE, |suppressed| {
            log::warn!(
                "Rejected IPC connection on the account's socket '{postfix}': peer_uid={peer_uid:?}, server_uid={server_uid}, peer_pid={peer_pid:?} (suppressed {suppressed} similar events)"
            );
        });
    }
    admitted
}

/// Whether the process answering on the main socket of the account `uid`
/// is that account's server process. On macOS it has to be the installed
/// app, since root's caller can be the service binary.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn is_user_main_server(peer_uid: Option<u32>, peer_pid: Option<u32>, uid: u32) -> bool {
    #[cfg(target_os = "macos")]
    return authorize_user_server_process(peer_uid, peer_pid, uid);
    #[cfg(target_os = "linux")]
    super::unix_peer::is_user_main_server(peer_uid, uid, || {
        ensure_peer_executable_matches_current_by_pid_opt(peer_pid, "").is_ok()
    })
}

#[cfg(target_os = "macos")]
fn authorize_user_server_process(
    peer_uid: Option<u32>,
    peer_pid: Option<u32>,
    expected_uid: u32,
) -> bool {
    if peer_uid != Some(expected_uid) {
        return false;
    }
    let Some(peer_pid) = peer_pid else {
        return false;
    };
    let Ok(peer_exe) = peer_exe_canonical_path_by_pid(peer_pid) else {
        return false;
    };
    // At the login window root runs its copy of the app, and so does the
    // person on a managed Mac whose app is gone (run_copy::run_agent)
    let app = PathBuf::from(format!("/Applications/{}.app", crate::get_app_name()));
    let bundle = if expected_uid == 0 || !app.exists() {
        use crate::platform::macos::service_copy;
        service_copy::bundle(Path::new(service_copy::LIBRARY), &crate::get_app_name())
    } else {
        app
    };
    let Ok(expected_path) = fs::canonicalize(bundle.join("Contents/MacOS").join(crate::get_app_name())) else {
        return false;
    };
    paths_refer_to_same_file(&peer_exe, &expected_path)
}

#[cfg(windows)]
pub(crate) fn authorize_windows_main_ipc_connection(stream: &Connection, postfix: &str) -> bool {
    let (
        authorized,
        peer_pid,
        peer_session_id,
        server_session_id,
        peer_is_system,
        peer_is_elevated,
    ) = stream.server_authorization_status();
    if !authorized {
        log_rejected_windows_ipc_connection(
            postfix,
            peer_pid,
            peer_session_id,
            server_session_id,
            peer_is_system,
            peer_is_elevated,
        );
        return false;
    }
    if let Err(err) = ensure_peer_executable_matches_current_by_pid_opt(peer_pid, postfix) {
        log::warn!(
            "Rejected unauthorized connection on ipc channel due to executable mismatch: postfix={}, peer_pid={:?}, err={}",
            postfix,
            peer_pid,
            err
        );
        return false;
    }
    true
}

/// The portable service's peer when its process can't be opened: admitted
/// only when its pipe token says LocalSystem.
#[cfg(windows)]
pub(super) fn admit_portable_peer_by_pipe_token(
    stream: &Connection,
    postfix: &str,
    peer_pid: Option<u32>,
) -> bool {
    match stream.pipe_client_is_local_system() {
        Ok(true) => {
            log::info!(
                "Portable service ipc peer runs as LocalSystem by its pipe token (its process can't be opened from here): postfix={}, peer_pid={:?}",
                postfix,
                peer_pid
            );
            true
        }
        Ok(false) => {
            log::warn!(
                "Rejected portable service ipc peer: its pipe token isn't LocalSystem: postfix={}, peer_pid={:?}",
                postfix,
                peer_pid
            );
            false
        }
        Err(err) => {
            log::warn!(
                "Rejected portable service ipc peer: its pipe token can't be read: postfix={}, peer_pid={:?}, err={}",
                postfix,
                peer_pid,
                err
            );
            false
        }
    }
}

#[cfg(windows)]
pub(crate) fn authorize_windows_portable_service_ipc_connection(
    stream: &Connection,
    postfix: &str,
) -> bool {
    // Portable service IPC policy:
    // - only SYSTEM peers are authorized by is_allowed_windows_portable_service_peer()
    // - expected_session_id is still collected for diagnostics and identity checks
    // - final privilege boundary is enforced by named-pipe ACL + one-time token handshake
    // - when peer identity is unavailable on some hosts, executable verification remains
    //   best-effort telemetry (not fail-closed) to avoid breaking valid SYSTEM bootstrap
    //   flows that cannot be fully introspected
    let expected_session_id = crate::platform::windows::get_current_process_session_id();
    let (authorized, peer_pid, peer_session_id, peer_is_system) =
        stream.portable_service_authorization_status_for_session(expected_session_id);
    if !authorized {
        // Session lookup may succeed while SYSTEM identity lookup fails, so only the
        // SYSTEM identity result determines whether peer identity is unavailable here.
        // Don't use `peer_pid.is_some() && peer_session_id.is_none() && peer_is_system.is_none();` here.
        let identity_unavailable = peer_pid.is_some() && peer_is_system.is_none();
        if identity_unavailable {
            // A launcher that isn't elevated can't open the SYSTEM helper's
            // process. The helper's account then comes from its own token,
            // read through the pipe; anything but LocalSystem is refused.
            // The one-time token handshake still follows.
            return admit_portable_peer_by_pipe_token(stream, postfix, peer_pid);
        }
        log::warn!(
            "Rejected unauthorized connection on portable service ipc channel: postfix={}, peer_pid={:?}, peer_session_id={:?}, expected_session_id={:?}, peer_is_system={:?}",
            postfix,
            peer_pid,
            peer_session_id,
            expected_session_id,
            peer_is_system
        );
        return false;
    }
    true
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl<T> ConnectionTmpl<T>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin + std::os::unix::io::AsRawFd,
{
    pub(super) fn peer_uid(&self) -> Option<u32> {
        peer_uid_from_fd(self.inner.get_ref().as_raw_fd())
    }

    fn service_authorization_status(&self) -> (bool, Option<u32>, Option<u32>) {
        let peer_uid = self.peer_uid();
        // On Linux, `_service` can use the cached active UID from the service loop for
        // stable config sync. Uinput does a fresh active-UID lookup in its own authorizer.
        let active_uid = active_uid();
        let authorized = peer_uid.is_some_and(|uid| is_allowed_service_peer_uid(uid, active_uid));
        (authorized, peer_uid, active_uid)
    }

    pub(super) fn peer_pid(&self) -> Option<u32> {
        peer_pid_from_fd(self.inner.get_ref().as_raw_fd())
    }
}

#[cfg(windows)]
impl ConnectionTmpl<parity_tokio_ipc::Connection> {
    /// Whether the other end of this pipe runs as LocalSystem, by its token
    /// ([`crate::platform::windows::pipe_client_is_local_system`]).
    pub(super) fn pipe_client_is_local_system(&self) -> ResultType<bool> {
        let pipe_handle = self.inner.get_ref().as_raw_handle();
        if pipe_handle.is_null() {
            hbb_common::bail!("No pipe handle");
        }
        crate::platform::windows::pipe_client_is_local_system(HANDLE(pipe_handle))
    }

    /// Whether the other end of this pipe runs as LocalSystem or with the
    /// rights of an administrator, by its token
    /// ([`crate::platform::windows::pipe_client_is_privileged`]).
    pub(super) fn pipe_client_is_privileged(&self) -> ResultType<bool> {
        let pipe_handle = self.inner.get_ref().as_raw_handle();
        if pipe_handle.is_null() {
            hbb_common::bail!("No pipe handle");
        }
        crate::platform::windows::pipe_client_is_privileged(HANDLE(pipe_handle))
    }

    pub(super) fn peer_pid(&self) -> Option<u32> {
        let pipe_handle = self.inner.get_ref().as_raw_handle();
        if pipe_handle.is_null() {
            return None;
        }
        let mut pid = 0u32;
        let ok = unsafe { GetNamedPipeClientProcessId(HANDLE(pipe_handle), &mut pid as *mut u32) }
            .is_ok();
        if ok && pid != 0 {
            Some(pid)
        } else {
            None
        }
    }

    fn server_authorization_status(
        &self,
    ) -> (
        bool,
        Option<u32>,
        Option<u32>,
        Option<u32>,
        Option<bool>,
        Option<bool>,
    ) {
        let peer_pid = self.peer_pid();
        let server_session_id = crate::platform::windows::get_current_process_session_id();
        let peer_session_id =
            peer_pid.and_then(crate::platform::windows::get_session_id_of_process);
        let peer_is_system_result =
            peer_pid.map(crate::platform::windows::is_process_running_as_system);
        let peer_is_system = peer_is_system_result
            .as_ref()
            .and_then(|r| r.as_ref().ok().copied());
        let session_authorized = is_allowed_windows_session_scoped_peer(
            peer_is_system.unwrap_or(false),
            peer_session_id,
            server_session_id,
        ) || peer_in_person_session(peer_session_id, server_session_id);
        let peer_is_elevated_result = if session_authorized {
            None
        } else {
            peer_pid.map(|pid| crate::platform::windows::is_elevated(Some(pid)))
        };
        let peer_is_elevated = peer_is_elevated_result
            .as_ref()
            .and_then(|r| r.as_ref().ok().copied());
        if server_session_id.is_none()
            && !peer_is_system.unwrap_or(false)
            && !peer_is_elevated.unwrap_or(false)
        {
            // When the server session id cannot be determined, the session-id allow-path is
            // disabled and only privileged peers can be authorized.
            log::debug!(
                "IPC authorization: server session id unavailable; rejecting non-privileged peer, peer_pid={:?}, peer_session_id={:?}",
                peer_pid,
                peer_session_id
            );
        }
        // Main IPC trusts same-session peers, LocalSystem, and elevated administrators.
        // Service-scoped IPC channels keep their own stricter authorization paths.
        let authorized = session_authorized || peer_is_elevated.unwrap_or(false);
        if !authorized {
            if let (Some(pid), Some(Err(err))) = (peer_pid, peer_is_system_result.as_ref()) {
                log::debug!(
                    "Failed to determine whether peer process is SYSTEM, pid={}, err={}",
                    pid,
                    err
                );
            }
            if let (Some(pid), Some(Err(err))) = (peer_pid, peer_is_elevated_result.as_ref()) {
                log::debug!(
                    "Failed to determine whether peer process is elevated, pid={}, err={}",
                    pid,
                    err
                );
            }
        }
        (
            authorized,
            peer_pid,
            peer_session_id,
            server_session_id,
            peer_is_system,
            peer_is_elevated,
        )
    }

    pub(crate) fn service_authorization_status_for_session(
        &self,
        expected_active_session_id: Option<u32>,
    ) -> (bool, Option<u32>, Option<u32>, Option<bool>) {
        let peer_pid = self.peer_pid();
        let peer_session_id =
            peer_pid.and_then(crate::platform::windows::get_session_id_of_process);
        let peer_is_system_result =
            peer_pid.map(crate::platform::windows::is_process_running_as_system);
        let peer_is_system = peer_is_system_result
            .as_ref()
            .and_then(|r| r.as_ref().ok().copied());
        let authorized = is_allowed_windows_session_scoped_peer(
            peer_is_system.unwrap_or(false),
            peer_session_id,
            expected_active_session_id,
        );
        if !authorized {
            if let (Some(pid), Some(Err(err))) = (peer_pid, peer_is_system_result.as_ref()) {
                log::debug!(
                    "Failed to determine whether peer process is SYSTEM, pid={}, err={}",
                    pid,
                    err
                );
            }
        }
        (authorized, peer_pid, peer_session_id, peer_is_system)
    }

    pub(crate) fn portable_service_authorization_status_for_session(
        &self,
        expected_active_session_id: Option<u32>,
    ) -> (bool, Option<u32>, Option<u32>, Option<bool>) {
        // Portable-service policy:
        // only SYSTEM peers are allowed.
        let (_service_authorized, peer_pid, peer_session_id, peer_is_system) =
            self.service_authorization_status_for_session(expected_active_session_id);
        (
            is_allowed_windows_portable_service_peer(
                peer_is_system,
                peer_session_id,
                expected_active_session_id,
            ),
            peer_pid,
            peer_session_id,
            peer_is_system,
        )
    }
}

#[cfg(windows)]
impl ConnectionTmpl<parity_tokio_ipc::ConnectionClient> {
    /// Whether the process at the other end of this pipe runs as LocalSystem,
    /// as the service does. Another process can have made an instance of the
    /// service's pipe name before the service started, so a client sends the
    /// service a secret only after this. A process of the person's may not
    /// read a LocalSystem process's token; then the pipe's owner decides:
    /// the service's pipes belong to LocalSystem or Administrators, and no
    /// other account may add instances to them.
    pub(crate) fn server_is_local_system(&self) -> bool {
        let pipe_handle = self.inner.get_ref().as_raw_handle();
        if pipe_handle.is_null() {
            return false;
        }
        let mut pid = 0u32;
        let ok = unsafe { GetNamedPipeServerProcessId(HANDLE(pipe_handle), &mut pid as *mut u32) }
            .is_ok();
        if !ok || pid == 0 {
            return false;
        }
        match crate::platform::windows::is_process_running_as_system(pid) {
            Ok(is_system) => is_system,
            Err(_) => pipe_owner_is_system_or_admins(HANDLE(pipe_handle)),
        }
    }
}

/// Whether the owner of the pipe of the client handle `pipe` is LocalSystem
/// or Administrators, read through that handle.
#[cfg(windows)]
fn pipe_owner_is_system_or_admins(pipe: HANDLE) -> bool {
    use windows::Win32::Security::{
        IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    with_pipe_owner(pipe, |owner| unsafe {
        IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool()
    })
    .unwrap_or(false)
}

/// Hands the owner of the pipe of the client handle `pipe` to `read`.
#[cfg(windows)]
pub(super) fn with_pipe_owner<T>(
    pipe: HANDLE,
    read: impl FnOnce(windows::Win32::Security::PSID) -> T,
) -> ResultType<T> {
    use windows::Win32::{
        Foundation::{LocalFree, HLOCAL},
        Security::{
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        },
    };
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let result = unsafe {
        GetSecurityInfo(
            pipe,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    let owner = (result.0 == 0 && !owner.0.is_null()).then(|| read(owner));
    if !descriptor.0.is_null() {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
    }
    owner.ok_or_else(|| anyhow::anyhow!("Failed to read a pipe's owner: error {}", result.0))
}

#[cfg(test)]
mod tests {
    /// Peers that run another program, with a real socket: a Python process
    /// of this account connects. Skipped where there is no python3.
    #[cfg(target_os = "linux")]
    mod other_program {
        use super::super::*;
        use hbb_common::{futures::StreamExt, tokio};
        use parity_tokio_ipc::Endpoint;

        fn python_client(path: &str) -> Option<std::process::Child> {
            std::process::Command::new("python3")
                .args([
                    "-c",
                    "import socket,sys,time\ns=socket.socket(socket.AF_UNIX)\ns.connect(sys.argv[1])\ntime.sleep(20)",
                    path,
                ])
                .spawn()
                .ok()
        }

        /// The same, but it hides its program as the person's server process
        /// does (`ipc::protect_session_host`).
        fn hidden_client(path: &str) -> Option<std::process::Child> {
            std::process::Command::new("python3")
                .args([
                    "-c",
                    "import ctypes,socket,sys,time\nassert ctypes.CDLL(None).prctl(4,0,0,0,0)==0\ns=socket.socket(socket.AF_UNIX)\ns.connect(sys.argv[1])\ntime.sleep(20)",
                    path,
                ])
                .spawn()
                .ok()
        }

        fn listener(name: &str) -> (String, parity_tokio_ipc::Incoming) {
            let path = std::env::temp_dir()
                .join(format!("nd-{name}-{}", std::process::id()))
                .to_string_lossy()
                .into_owned();
            std::fs::remove_file(&path).ok();
            let incoming = Endpoint::new(path.clone()).incoming().unwrap();
            (path, incoming)
        }

        /// An installed client's main socket refuses a process of its own
        /// account that runs another program, and takes one that runs this
        /// program; a portable client takes both.
        #[tokio::test]
        async fn the_main_listener_refuses_a_peer_that_runs_another_program() {
            let (path, mut incoming) = listener("main-peer");
            let Some(mut child) = python_client(&path) else {
                eprintln!("skipped: no python3");
                return;
            };
            let other = Connection::new(incoming.next().await.unwrap().unwrap());
            assert!(!authorize_unix_main_ipc_connection_as(&other, true));
            assert!(authorize_unix_main_ipc_connection_as(&other, false));
            child.kill().ok();
            child.wait().ok();

            let (_client, own) = tokio::join!(Endpoint::connect(&path), incoming.next());
            let own = Connection::new(own.unwrap().unwrap());
            assert!(authorize_unix_main_ipc_connection_as(&own, true));
            std::fs::remove_file(&path).ok();
        }

        /// The connection manager's socket, and the account's other ones,
        /// follow the same rule (#1147).
        #[tokio::test]
        async fn an_accounts_other_socket_refuses_another_program() {
            let (path, mut incoming) = listener("cm-peer");
            let Some(mut child) = python_client(&path) else {
                eprintln!("skipped: no python3");
                return;
            };
            let other = Connection::new(incoming.next().await.unwrap().unwrap());
            assert!(!account_listener_admits(&other, "_cm", true));
            assert!(account_listener_admits(&other, "_cm", false));
            child.kill().ok();
            child.wait().ok();
            std::fs::remove_file(&path).ok();
        }

        /// The person's server process, which hides its program, reaches the
        /// session window; the main socket stays closed to a hidden one.
        #[tokio::test]
        async fn a_hidden_program_is_admitted_on_the_accounts_other_sockets_only() {
            if unsafe { libc::geteuid() } == 0 {
                eprintln!("skipped: nothing is hidden from root");
                return;
            }
            let (path, mut incoming) = listener("cm-hidden");
            let Some(mut child) = hidden_client(&path) else {
                eprintln!("skipped: no python3");
                return;
            };
            let hidden = Connection::new(incoming.next().await.unwrap().unwrap());
            for postfix in ["_cm", "_pa", "_whiteboard"] {
                assert!(account_listener_admits(&hidden, postfix, true), "{postfix}");
            }
            assert!(!authorize_unix_main_ipc_connection_as(&hidden, true));
            child.kill().ok();
            child.wait().ok();
            std::fs::remove_file(&path).ok();
        }

        /// Root's side: a process answering on an account's main socket that
        /// runs another program is not that account's server.
        #[tokio::test]
        async fn root_refuses_a_user_server_that_runs_another_program() {
            let (path, mut incoming) = listener("user-main");
            let Some(mut child) = python_client(&path) else {
                eprintln!("skipped: no python3");
                return;
            };
            let other = Connection::new(incoming.next().await.unwrap().unwrap());
            let uid = unsafe { libc::geteuid() };
            assert!(!is_user_main_server(other.peer_uid(), other.peer_pid(), uid));
            assert!(is_user_main_server(Some(uid), Some(std::process::id()), uid));
            assert!(!is_user_main_server(Some(uid + 1), Some(std::process::id()), uid));
            child.kill().ok();
            child.wait().ok();
            std::fs::remove_file(&path).ok();
        }

        /// A program a package update replaced counts as the one now at its
        /// path only where root alone can write that path.
        #[test]
        fn a_replaced_program_counts_only_on_a_path_only_root_writes() {
            let installed = std::path::Path::new("/usr/bin/env");
            if !installed.exists() {
                eprintln!("skipped: no /usr/bin/env");
                return;
            }
            assert_eq!(
                replaced_installed_program(std::path::Path::new("/usr/bin/env (deleted)")),
                Some(std::fs::canonicalize(installed).unwrap())
            );
            assert_eq!(replaced_installed_program(installed), None);
            let own = std::env::temp_dir().join(format!("nd-replaced-{}", std::process::id()));
            std::fs::write(&own, b"").unwrap();
            let deleted = format!("{} (deleted)", own.display());
            assert_eq!(replaced_installed_program(std::path::Path::new(&deleted)), None);
            std::fs::remove_file(&own).ok();

            // A link at the replaced path, or in a folder above it, that
            // points at an installed program stands for nothing
            let dir = std::env::temp_dir().join(format!("nd-replaced-links-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let link = dir.join("neodesk");
            std::os::unix::fs::symlink(installed, &link).unwrap();
            let folder = dir.join("bin");
            std::os::unix::fs::symlink(installed.parent().unwrap(), &folder).unwrap();
            for gone in [link.clone(), folder.join("env")] {
                let gone = format!("{} (deleted)", gone.display());
                assert_eq!(replaced_installed_program(std::path::Path::new(&gone)), None, "{gone}");
            }
            // The same for a program whose name ends in " (deleted)" while
            // its file is still there
            let named = dir.join("neodesk (deleted)");
            std::fs::write(&named, b"").unwrap();
            assert_eq!(replaced_installed_program(&named), None);
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn test_service_peer_uid_policy() {
        assert!(super::is_allowed_service_peer_uid(0, None));
        assert!(super::is_allowed_service_peer_uid(501, Some(501)));
        assert!(!super::is_allowed_service_peer_uid(502, Some(501)));
        assert!(!super::is_allowed_service_peer_uid(501, None));
    }

    #[test]
    #[cfg(windows)]
    fn test_windows_server_peer_policy() {
        assert!(super::is_allowed_windows_session_scoped_peer(
            true, None, None
        ));
        assert!(super::is_allowed_windows_session_scoped_peer(
            false,
            Some(1),
            Some(1)
        ));
        assert!(!super::is_allowed_windows_session_scoped_peer(
            false,
            Some(1),
            Some(2)
        ));
        assert!(!super::is_allowed_windows_session_scoped_peer(
            false,
            None,
            Some(1)
        ));
    }

    #[test]
    #[cfg(windows)]
    fn test_windows_portable_service_peer_policy() {
        assert!(super::is_allowed_windows_portable_service_peer(
            Some(true),
            None,
            None
        ));
        assert!(!super::is_allowed_windows_portable_service_peer(
            Some(false),
            Some(1),
            Some(1)
        ));
        assert!(!super::is_allowed_windows_portable_service_peer(
            Some(false),
            Some(1),
            Some(2)
        ));
        assert!(!super::is_allowed_windows_portable_service_peer(
            None,
            Some(1),
            Some(1)
        ));
    }

    #[test]
    #[cfg(windows)]
    fn test_shared_pipe_policy() {
        assert!(super::is_shared_pipe_on_windows(""));
        assert!(super::is_shared_pipe_on_windows("_service"));
        assert!(!super::is_shared_pipe_on_windows("_portable_service"));
    }

    #[test]
    #[cfg(windows)]
    fn test_executable_paths_match_windows_normalization() {
        let left = std::path::PathBuf::from(r"\\?\C:\Program Files\RustDesk\RustDesk.exe");
        let right = std::path::PathBuf::from(r"c:\program files\rustdesk\rustdesk.exe");
        assert!(super::executable_paths_match(&left, &right));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_os_str_eq_ignore_ascii_case_for_process_names() {
        assert!(super::os_str_eq_ignore_ascii_case(
            Some(std::ffi::OsStr::new("RustDesk")),
            Some(std::ffi::OsStr::new("rustdesk"))
        ));
        assert!(!super::os_str_eq_ignore_ascii_case(
            Some(std::ffi::OsStr::new("RustDesk")),
            Some(std::ffi::OsStr::new("service"))
        ));
    }

    #[cfg(all(windows, not(feature = "flutter")))]
    struct TempDirGuard(std::path::PathBuf);

    #[cfg(all(windows, not(feature = "flutter")))]
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[cfg(all(windows, not(feature = "flutter")))]
    fn test_portable_service_helper_trust_requires_content_match() {
        let unique = format!(
            "rustdesk-portable-helper-trust-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let base = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = TempDirGuard(base.clone());

        let current_exe = base.join("current.exe");
        let helper_exe = base.join("helper.exe");
        std::fs::write(&current_exe, b"trusted-binary").unwrap();
        std::fs::write(&helper_exe, b"tampered-binary").unwrap();

        assert!(
            !super::portable_service_helper_is_trusted(&helper_exe, &helper_exe, &current_exe),
            "helper trust check must reject path-match-only binaries with mismatched content"
        );
    }

    #[test]
    #[cfg(all(windows, not(feature = "flutter")))]
    fn test_portable_service_helper_trust_accepts_matching_content() {
        let unique = format!(
            "rustdesk-portable-helper-trust-match-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let base = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&base).unwrap();
        let _cleanup = TempDirGuard(base.clone());

        let current_exe = base.join("current.exe");
        let helper_exe = base.join("helper.exe");
        std::fs::write(&current_exe, b"trusted-binary").unwrap();
        std::fs::write(&helper_exe, b"trusted-binary").unwrap();

        assert!(super::portable_service_helper_is_trusted(
            &helper_exe,
            &helper_exe,
            &current_exe
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_console_owner_uid_matches_get_active_userid() {
        let console_uid =
            super::console_owner_uid().expect("/dev/console must have a resolvable uid");
        let raw_uid = crate::platform::macos::get_active_userid();
        let parsed_uid: u32 = raw_uid
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("failed to parse get_active_userid() output: '{raw_uid}'"));
        assert_eq!(parsed_uid, console_uid);
    }
}
