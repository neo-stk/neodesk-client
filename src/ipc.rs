#[path = "ipc/auth.rs"]
mod ipc_auth;
#[cfg(windows)]
#[path = "ipc/portable.rs"]
pub(crate) mod portable;
#[cfg(any(windows, test))]
#[path = "ipc/cm_pipe.rs"]
pub(crate) mod cm_pipe;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ipc/fs.rs"]
mod ipc_fs;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[path = "ipc/command.rs"]
pub mod command;
#[path = "ipc/lock.rs"]
mod ipc_lock;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ipc/unix_peer.rs"]
mod unix_peer;
use ipc_lock::Peer;
#[cfg(windows)]
pub use ipc_lock::remove_fleet_resources;
#[cfg(test)]
pub(crate) use ipc_lock::TEST_LOCKED_POSTFIX;
pub use ipc_lock::{is_unlock_pin_set, unlock_process, unlock_with_pin};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use ipc_lock::response_release;
// The DRM/KMS capture producer, the `_drm` channel and its SCM_RIGHTS framing live in their own
// module, declared the same way as the other pieces of this file, so the opt-in feature adds a
// bounded, self-contained surface here instead of ~1800 lines in the middle of the shared IPC.
#[cfg(all(target_os = "linux", feature = "drm"))]
#[path = "ipc/drm.rs"]
mod ipc_drm;
// Re-exported so the paths callers already use (`crate::ipc::start_drm`, `crate::ipc::connect_drm`,
// `crate::ipc::DrmDisplayInfo`) keep working, and so the `Data` variants can name the two
// payload types.
#[cfg(all(target_os = "linux", feature = "drm"))]
pub use ipc_drm::{start_drm, DmabufDesc, DrmDisplayInfo};
#[cfg(all(target_os = "linux", feature = "drm"))]
pub(crate) use ipc_drm::DrmConn;
#[cfg(all(target_os = "linux", feature = "drm"))]
pub(crate) use ipc_drm::connect_drm;

use crate::{
    common::{is_server, CheckTestNatType},
    privacy_mode,
    privacy_mode::PrivacyModeState,
    rendezvous_mediator::RendezvousMediator,
    ui_interface::{get_local_option, set_local_option},
};
use bytes::Bytes;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use clipboard::ClipboardFile;
#[cfg(target_os = "linux")]
use hbb_common::anyhow;
use hbb_common::{
    allow_err, bail, bytes,
    bytes_codec::BytesCodec,
    config::{self, keys, keys::OPTION_ALLOW_WEBSOCKET, Config, Config2},
    futures::StreamExt as _,
    futures_util::sink::SinkExt,
    log, password_security as password, timeout,
    tokio::{
        self,
        io::{AsyncRead, AsyncWrite},
    },
    tokio_util::codec::Framed,
    ResultType,
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) use ipc_auth::authorize_account_ipc_connection;
#[cfg(windows)]
pub(crate) use ipc_auth::authorize_windows_portable_service_ipc_connection;
#[cfg(windows)]
pub(crate) use ipc_auth::ensure_peer_executable_matches_current_by_pid_opt;
#[cfg(windows)]
pub(crate) use ipc_auth::log_rejected_windows_ipc_connection;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ipc_auth::{
    active_uid, authorize_service_scoped_ipc_connection, authorize_unix_main_ipc_connection,
    is_user_main_server,
};
#[cfg(windows)]
use ipc_auth::{
    authorize_windows_main_ipc_connection, portable_service_listener_security_attributes,
    connect_pipe, is_shared_pipe_on_windows, shared_pipe_security_attributes,
};
#[cfg(target_os = "linux")]
pub(crate) use ipc_auth::{
    ensure_peer_executable_matches_current_by_fd, is_allowed_service_peer_uid,
    log_rejected_uinput_connection, peer_uid_from_fd,
};
#[cfg(target_os = "linux")]
use ipc_fs::terminal_count_candidate_uids;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ipc_fs::{
    check_pid, ensure_secure_ipc_parent_dir, scrub_secure_ipc_parent_dir,
    should_scrub_parent_entries_after_check_pid, write_pid,
};
// Gated with the module that uses it, so a `drm`-less build does not carry an unused import.
#[cfg(all(target_os = "linux", feature = "drm"))]
use ipc_fs::remove_ipc_entry_via_secure_parent_fd;
pub(crate) use parity_tokio_ipc::Incoming;
use parity_tokio_ipc::{Connection as Conn, Endpoint, SecurityAttributes};
// Crate-visible so hbbs_http::data_protection can name the connection it hands
// events over (#1464).
pub(crate) use parity_tokio_ipc::ConnectionClient as ConnClient;
use serde_derive::{Deserialize, Serialize};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::cell::Cell;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};

// IPC actions here.
pub const IPC_ACTION_CLOSE: &str = "close";
#[cfg(target_os = "windows")]
const PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS: u64 = 3_000;
#[cfg(target_os = "windows")]
pub(crate) const IPC_TOKEN_LEN: usize = 64;
#[cfg(target_os = "windows")]
const IPC_TOKEN_RANDOM_BYTES: usize = IPC_TOKEN_LEN / 2;
#[cfg(target_os = "windows")]
const _: () = assert!(IPC_TOKEN_LEN % 2 == 0);
pub static EXIT_RECV_CLOSE: AtomicBool = AtomicBool::new(true);
/// How long a client waits for the main IPC listener to admit it, at least.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAIN_ADMISSION_TIMEOUT_MS: u64 = 1_000;

#[cfg(any(target_os = "linux", target_os = "macos"))]
thread_local! {
    static USE_USER_MAIN_IPC: Cell<bool> = Cell::new(false);
}

#[must_use = "bind this guard to a local variable to keep the IPC scope active"]
/// Thread-local guard for routing root main IPC to the active user on Linux/macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct UserMainIpcScope {
    previous: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl UserMainIpcScope {
    pub(crate) fn new() -> Self {
        let previous = USE_USER_MAIN_IPC.with(|use_user_main| {
            let previous = use_user_main.get();
            use_user_main.set(true);
            previous
        });
        Self { previous }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for UserMainIpcScope {
    fn drop(&mut self) {
        USE_USER_MAIN_IPC.with(|use_user_main| use_user_main.set(self.previous));
    }
}

#[inline]
pub async fn connect_service(ms_timeout: u64) -> ResultType<ConnectionTmpl<ConnClient>> {
    // `connect` checks on Linux and macOS that root answers there
    connect(ms_timeout, crate::POSTFIX_SERVICE).await
}

/// Connects to the root service's audit channel (device_audit.rs); the
/// other end must be root, as for [`connect_service`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub async fn connect_audit(ms_timeout: u64) -> ResultType<ConnectionTmpl<ConnClient>> {
    // `connect` checks that root answers there
    connect(ms_timeout, config::SERVICE_AUDIT_POSTFIX).await
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn protect_session_host() -> std::io::Result<()> {
    use hbb_common::libc;
    // The host runs as the desktop user. Protect the secrets it receives
    // from same-UID process inspection and core dumps.
    let result = unsafe {
        #[cfg(target_os = "linux")]
        {
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0)
        }
        #[cfg(target_os = "macos")]
        {
            let limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0)
        }
    };
    (result == 0)
        .then_some(())
        .ok_or_else(std::io::Error::last_os_error)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum FS {
    ReadEmptyDirs {
        dir: String,
        include_hidden: bool,
    },
    ReadDir {
        dir: String,
        include_hidden: bool,
        /// The home folder when there is no such one for the account that
        /// reads: only it may look
        #[serde(default)]
        or_home: bool,
    },
    RemoveDir {
        path: String,
        id: i32,
        recursive: bool,
    },
    RemoveFile {
        path: String,
        id: i32,
        file_num: i32,
    },
    CreateDir {
        path: String,
        id: i32,
    },
    NewWrite {
        path: String,
        id: i32,
        file_num: i32,
        files: Vec<(String, u64)>,
        overwrite_detection: bool,
        total_size: u64,
        conn_id: i32,
    },
    CancelWrite {
        id: i32,
    },
    WriteBlock {
        id: i32,
        file_num: i32,
        data: Bytes,
        compressed: bool,
    },
    WriteDone {
        id: i32,
        file_num: i32,
    },
    WriteError {
        id: i32,
        file_num: i32,
        err: String,
    },
    WriteOffset {
        id: i32,
        file_num: i32,
        offset_blk: u32,
    },
    CheckDigest {
        id: i32,
        file_num: i32,
        file_size: u64,
        last_modified: u64,
        is_upload: bool,
        is_resume: bool,
        /// The other side answers a content hash request for the file
        #[serde(default)]
        content_hash: bool,
    },
    /// The other side's answer: a serialized FileTransferHash
    ContentHash(Vec<u8>),
    /// The other side asks for a hash of a file the connection manager
    /// reads: a serialized FileTransferHashRequest
    ContentHashForRead(Vec<u8>),
    SendConfirm(Vec<u8>),
    Rename {
        id: i32,
        path: String,
        new_name: String,
    },
    // CM-side file reading operations (Windows only)
    // These enable Connection Manager to read files and stream them back to Connection
    ReadFile {
        path: String,
        id: i32,
        file_num: i32,
        include_hidden: bool,
        conn_id: i32,
        overwrite_detection: bool,
        /// Older local servers do not return FileBlockConsumed.
        #[serde(default)]
        pipelined: bool,
        #[serde(default)]
        skip_unreadable: bool,
    },
    CancelRead {
        id: i32,
        conn_id: i32,
    },
    SendConfirmForRead {
        id: i32,
        file_num: i32,
        skip: bool,
        offset_blk: u32,
        conn_id: i32,
    },
    ReadAllFiles {
        path: String,
        id: i32,
        include_hidden: bool,
        conn_id: i32,
    },
}

#[cfg(target_os = "windows")]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t")]
pub struct ClipboardNonFile {
    pub compress: bool,
    pub content: bytes::Bytes,
    pub content_len: usize,
    pub next_raw: bool,
    pub width: i32,
    pub height: i32,
    // message.proto: ClipboardFormat
    pub format: i32,
    pub special_name: String,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataKeyboard {
    Sequence(String),
    KeyDown(enigo::Key),
    KeyUp(enigo::Key),
    KeyClick(enigo::Key),
    GetKeyState(enigo::Key),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataKeyboardResponse {
    GetKeyState(bool),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataMouse {
    MoveTo(i32, i32),
    MoveRelative(i32, i32),
    Down(enigo::MouseButton),
    Up(enigo::MouseButton),
    Click(enigo::MouseButton),
    ScrollX(i32),
    ScrollY(i32),
    Refresh,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataControl {
    Resolution {
        minx: i32,
        maxx: i32,
        miny: i32,
        maxy: i32,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataPortableService {
    Ping,
    Pong,
    AuthToken(String),
    AuthResult(bool),
    ConnCount(Option<usize>),
    Mouse((Vec<u8>, i32, String, u32, bool, bool)),
    Pointer((Vec<u8>, i32)),
    Key(Vec<u8>),
    RequestStart,
    WillClose,
    CmShowElevation(bool),
    CmElevationFailed,
    ReleaseKeys(bool),
}

/// See [`Data::SealedCall`].
#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum SealedCall {
    /// The call: method, path with query on the API server, the account
    /// token header.
    Ask {
        method: String,
        path: String,
        authorization: String,
    },
    /// The answer as an HTTP answer (status_code, headers, body), or why
    /// the server process did not make the call.
    Answer(Result<String, String>),
}

impl std::fmt::Debug for SealedCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Neither the token nor the answer goes into a log line
        match self {
            Self::Ask { method, .. } => write!(f, "SealedCall::Ask({method})"),
            Self::Answer(answer) => write!(f, "SealedCall::Answer(ok: {})", answer.is_ok()),
        }
    }
}

/// See [`Data::HandOverSecrets`]. Its Debug output names no secret.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum HandOver {
    /// The secrets found in the profile.
    Secrets(Box<config::ProfileSecrets>),
    /// The answer: the public key (base64) of the process that holds the
    /// device's secrets, once it holds them. Empty while it left one that
    /// takes the rights of Unlock.
    Held(String),
    /// The ID and settings of a profile that still holds the device's key,
    /// sent by the person's server process on Linux and macOS before the
    /// secrets themselves. A root service that has no key yet takes them
    /// with the key ([`take_profile_settings`]); any other keeps its own.
    /// No answer.
    Settings(Box<(Config, Config2)>),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Serialize, Deserialize)]
pub struct ResourcePolicyToken {
    pub api: String,
    pub device_id: String,
    pub token: String,
    /// An administrator asks for a fresh proof of the security chip, which the
    /// root service gives (hbbs_http/attestation.rs)
    #[serde(default)]
    pub recheck: bool,
    /// The device registered anew with the ID server, which wants a fresh
    /// proof then as well, or the heartbeat's answer asks for one
    #[serde(default)]
    pub registered: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl std::fmt::Debug for ResourcePolicyToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResourcePolicyToken")
    }
}

/// See [`Data::SettingsLock`]. Its Debug output names no PIN.
#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum SettingsLock {
    /// From an elevated process of the client (Unlock with administrator
    /// rights): the process with this ID may change the locked settings
    /// while it runs.
    Unlock(u32),
    /// The unlock PIN: the asking process may change them once it is right.
    Pin(String),
    /// Whether an unlock PIN is set.
    AskPin,
    /// The answer to any of them.
    Answer(bool),
}

impl std::fmt::Debug for SettingsLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unlock(pid) => write!(f, "SettingsLock::Unlock({pid})"),
            Self::Pin(_) => write!(f, "SettingsLock::Pin"),
            Self::AskPin => write!(f, "SettingsLock::AskPin"),
            Self::Answer(answer) => write!(f, "SettingsLock::Answer({answer})"),
        }
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum SwitchSidesUuidAction {
    Check,
    Consume,
}

/// A caller who logged in, for the connection window. See [`Data::Login`].
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct CmLogin {
    pub id: i32,
    pub is_file_transfer: bool,
    pub is_view_camera: bool,
    pub is_terminal: bool,
    pub peer_id: String,
    pub name: String,
    pub avatar: String,
    pub authorized: bool,
    pub port_forward: String,
    pub keyboard: bool,
    pub clipboard: bool,
    pub audio: bool,
    pub file: bool,
    pub file_transfer_enabled: bool,
    pub restart: bool,
    pub recording: bool,
    pub block_input: bool,
    pub privacy_mode: bool,
    pub from_switch: bool,
    /// Quick support (A271): the server vouched that the caller is a
    /// signed-in helper of the web console, and `name` is the helper's
    /// name as the server gave it.
    #[serde(default)]
    pub vouched: bool,
    /// How the server vouched for an unattended caller on the Companion
    /// (A279): "console" for the browser viewer, "desktop" for a
    /// signed-in app; empty otherwise.
    #[serde(default)]
    pub vouched_via: String,
    /// The caller got in with the device password and the server named it
    /// afterwards (#673): "console" for the browser viewer, "desktop" for a
    /// signed-in app, and `name` is the server's name for it. Not a vouch:
    /// `vouched` stays false. Empty for every other caller.
    #[serde(default)]
    pub named_via: String,
    /// The caller got in without Allow (unattended access, A279): the
    /// company of the server's branding for the notification at the
    /// start, empty when there is none. None for every other login.
    #[serde(default)]
    pub unattended: Option<String>,
    /// The company of the server's branding as the service has it, empty
    /// when there is none: the window names it, as the notification does,
    /// whatever the person's own copy of the branding still says (#820).
    /// None from a server process that doesn't send it.
    #[serde(default)]
    pub company: Option<String>,
    /// The organization's policy asks the person for every session
    /// (ask_always on the full client): the window offers Allow
    /// whatever the approve mode.
    #[serde(default)]
    pub ask_always: bool,
    /// The window may warn about scam calls for this session
    /// (onboard/scam_guard.rs eligible); it shows the warning until the
    /// person said they understood it.
    #[serde(default)]
    pub scam_warning: bool,
    /// Not a session but a question (server/switch_sides.rs): may this
    /// computer connect to the caller's, to control it?
    #[serde(default)]
    pub switch_sides: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum Data {
    /// Boxed, so a login does not make every message as large as itself
    /// (verify_ffi_enum_data_size). On the wire it is the same map of fields.
    Login(Box<CmLogin>),
    ChatMessage {
        text: String,
    },
    SwitchPermission {
        name: String,
        enabled: bool,
    },
    SystemInfo(Option<String>),
    /// A data protection event (#1464) a session process hands to the process
    /// that owns the queue, the only one that keeps and sends them. The payload
    /// is the event's JSON (nameless). Linux/macOS: taken only on the protected
    /// `_service` channel, so an unprivileged program can't feed the root
    /// service made-up events. Windows: the app window's own calls out reach the
    /// SYSTEM `--server` on the main channel, whose program
    /// authorize_windows_main_ipc_connection has already checked, and only that
    /// process takes it (windows_event_owner).
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    DataProtectionEvent(String),
    /// The owner's answer to [`Data::DataProtectionEvent`]: whether it took it
    /// (it owns the queue and the fields were known and within the size and rate
    /// limits). The sender waits for it before dropping the event; on the main
    /// channel a `false` answer means no owner is there, so the event is kept.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    DataProtectionEventTaken(bool),
    ClickTime(i64),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    MouseMoveTime(i64),
    Authorize,
    Close,
    #[cfg(windows)]
    SAS,
    UserSid(Option<u32>),
    OnlineStatus(Option<(i64, bool)>),
    Config((String, Option<String>)),
    Options(Option<HashMap<String, String>>),
    NatType(Option<i32>),
    /// The path of a pairing request or a join (both POST), answered with
    /// the server process's public key and key proof for it
    /// (hbbs_http/pairing_proof.rs); None for any other path.
    PairingProof((String, Option<(String, Vec<(String, String)>)>)),
    /// A NeoDesk API call another process has the server process seal, send
    /// and open, for the calls of hbbs_http/sealed_calls.rs only (L500, L507).
    SealedCall(SealedCall),
    #[cfg(target_os = "macos")]
    CompanionUpdateCheck(String),
    #[cfg(target_os = "macos")]
    CompanionUpdateAnswer(Result<String, String>),
    #[cfg(target_os = "macos")]
    CompanionUpdateFailure(String),
    /// The device's secrets an older version left in the person's profile,
    /// handed to the process that holds them (L442), see
    /// [`settle_device_secrets`].
    HandOverSecrets(HandOver),
    /// Unlocks a process for the locked settings, which the service on
    /// Windows takes only from unlocked or elevated processes
    /// (settings_lock.rs).
    SettingsLock(SettingsLock),
    /// An administrator of the device releases the block and the isolation
    /// of the device's IT (response/mod.rs): None asks, the answer says
    /// "released", "none" or "refused".
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    NdResponseRelease(Option<String>),
    /// An administrator of the device clears the server's unattended
    /// access decision (onboard/unattended_off.rs, #1017): None asks, the
    /// answer says "cleared", "none" or "refused".
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    NdUnattendedClear(Option<String>),
    /// The uninstaller takes away what the console's resources set up
    /// (fleet/resources.rs, #514): None asks, the answer says "removed",
    /// "none", "refused" or what failed.
    #[cfg(windows)]
    NdFleetRemove(Option<String>),
    /// The chat window's socket and files, through the process that keeps
    /// the device token (nd_chat.rs).
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    NdChat(crate::nd_chat::NdChat),
    /// The installed Companion's window and tray ask the service's process,
    /// which runs its support sessions, as JSON (onboard/companion.rs).
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    NdSupport(String),
    RawMessage(Vec<u8>),
    Socks(Option<config::Socks5Server>),
    FS(FS),
    Test,
    SyncConfig(Option<Box<(Config, Config2)>>),
    /// The private config snapshot between root and its session host.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    SyncServiceConfig(Option<Box<(Config, Config2)>>),
    /// A permanent password the console set, passed from the root process at
    /// the login window (which writes only the file) to the service, so the
    /// service applies it and a later session host gets it: the stored hash
    /// and the salt (neo-stk/neodesk#472).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    DevicePasswordFromRoot(Box<(String, String)>),
    /// The service's answer to [`Data::DevicePasswordFromRoot`], so the root
    /// process knows the service took it and doesn't keep retrying; true when a
    /// root peer's password was applied (neo-stk/neodesk#472).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    DevicePasswordTaken(bool),
    /// The device token, for the root service to fetch its own resource policy.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ResourcePolicyToken(ResourcePolicyToken),
    /// The root service's answer to [`Data::ResourcePolicyToken`]: whether
    /// it reads the rules with that token. The sender waits for it, so the
    /// connection is still open while the service checks who sent it: macOS
    /// names the process of a closed connection's peer no more
    /// (neodeskapp/neodesk#837).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ResourcePolicyTokenTaken(bool),
    /// The session host asks the root service how its channel to the server
    /// is, and with true to ask the server for work now (root_channel.rs).
    /// It carries no work.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    RootChannelAsk(bool),
    /// The root service's answer to [`Data::RootChannelAsk`].
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    RootChannelStatus(crate::root_channel::Status),
    /// An event of the device audit file from the session host to the root
    /// service, on the audit channel of its own (device_audit.rs).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    DeviceAudit(Box<hbb_common::audit::Record>),
    /// The root service's answer to [`Data::DeviceAudit`]: whether its
    /// writer took the record.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    DeviceAuditTaken(bool),
    /// The session host's sealed audit records, which the root service keeps
    /// on the disk (server/kept_records.rs), and its answer.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    KeepAuditRecords(crate::server::kept_records::Ask),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    KeptAuditRecords(crate::server::kept_records::Answer),
    /// The connection manager's result of a write job (files the peer sent
    /// here), for the device audit file: what this side wrote.
    DeviceAuditWriteJob {
        id: i32,
        /// 0 done, 1 failed, 2 cancelled.
        result: u8,
        files: u64,
        bytes: u64,
    },
    #[cfg(target_os = "windows")]
    ClipboardFile(ClipboardFile),
    ClipboardFileEnabled(bool),
    #[cfg(target_os = "windows")]
    ClipboardNonFile(Option<(String, Vec<ClipboardNonFile>)>),
    PrivacyModeState((i32, PrivacyModeState, String)),
    TestRendezvousServer,
    Deployed,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Keyboard(DataKeyboard),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    KeyboardResponse(DataKeyboardResponse),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Mouse(DataMouse),
    Control(DataControl),
    Theme(String),
    Language(String),
    ConnectionModeChanged(Option<String>),
    Empty,
    Disconnected,
    DataPortableService(DataPortableService),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesRequest(String),
    /// The same out of a session the sides were switched in: the ID and the
    /// uuid it started with. Answered with SwitchSidesRequest, or Empty when
    /// there is no such session (server/switch_sides.rs).
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesAgain(String, String),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesUuid(String, String, SwitchSidesUuidAction, Option<bool>),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesBack,
    UrlLink(String),
    VoiceCallIncoming,
    StartVoiceCall,
    VoiceCallResponse(bool),
    CloseVoiceCall(String),
    #[cfg(windows)]
    SyncWinCpuUsage(Option<f64>),
    FileTransferLog((String, String)),
    #[cfg(windows)]
    ControlledSessionCount(usize),
    CmErr(String),
    // CM-side file reading responses (Windows only)
    // These are sent from CM back to Connection when CM handles file reading
    /// Response to ReadFile: contains initial file list or error
    ReadJobInitResult {
        id: i32,
        file_num: i32,
        include_hidden: bool,
        conn_id: i32,
        /// Serialized protobuf bytes of FileDirectory, or error string
        result: Result<Vec<u8>, String>,
    },
    /// File data block read by CM.
    ///
    /// The actual data is sent separately via `send_raw()` after this message to avoid
    /// JSON encoding overhead for large binary data. This mirrors the `WriteBlock` pattern.
    ///
    /// **Protocol:**
    /// - Sender: `send(FileBlockFromCM{...})` then `send_raw(data)`
    /// - Receiver: `next()` returns `FileBlockFromCM`, then `next_raw()` returns data bytes
    ///
    /// **Note on empty data (e.g., empty files):**
    /// Empty data is supported. The IPC connection uses `BytesCodec` with `raw=false` (default),
    /// which prefixes each frame with a length header. So `send_raw(Bytes::new())` sends a
    /// 1-byte frame (length=0), and `next_raw()` correctly returns an empty `BytesMut`.
    /// See `libs/hbb_common/src/bytes_codec.rs` test `test_codec2` for verification.
    FileBlockFromCM {
        id: i32,
        file_num: i32,
        /// Data is sent separately via `send_raw()` to avoid JSON encoding overhead.
        /// This field is skipped during serialization; sender must call `send_raw()` after sending.
        /// Receiver must call `next_raw()` and populate this field manually.
        #[serde(skip)]
        data: bytes::Bytes,
        compressed: bool,
        conn_id: i32,
    },
    /// The local connection has sent or discarded one CM block.
    FileBlockConsumed,
    /// File read completed successfully
    FileReadDone {
        id: i32,
        file_num: i32,
        conn_id: i32,
    },
    /// File read failed with error
    FileReadError {
        id: i32,
        file_num: i32,
        err: String,
        conn_id: i32,
    },
    /// A file could not be opened; the read job goes on without it
    FileReadSkipped {
        id: i32,
        file_num: i32,
        err: String,
        conn_id: i32,
    },
    /// Digest info from CM for overwrite detection
    FileDigestFromCM {
        id: i32,
        file_num: i32,
        last_modified: u64,
        file_size: u64,
        is_resume: bool,
        #[serde(default)]
        content_hash: bool,
        conn_id: i32,
    },
    /// Response to ReadAllFiles: recursive directory listing
    AllFilesResult {
        id: i32,
        conn_id: i32,
        path: String,
        /// Serialized protobuf bytes of FileDirectory, or error string
        result: Result<Vec<u8>, String>,
    },
    CheckHwcodec,
    #[cfg(feature = "flutter")]
    VideoConnCount(Option<usize>),
    // Although the key is not necessary, it is used to avoid hardcoding the key.
    WaylandScreencastRestoreToken((String, String)),
    HwCodecConfig(Option<String>),
    RemoveTrustedDevices(Vec<Bytes>),
    ClearTrustedDevices,
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    PrinterData(Vec<u8>),
    InstallOption(Option<(String, String)>),
    #[cfg(all(
        feature = "flutter",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    ControllingSessionCount(usize),
    #[cfg(target_os = "linux")]
    TerminalSessionCount(usize),
    /// How many audit records are lost when the process ends now; None asks
    #[cfg(target_os = "linux")]
    AuditRecordsAtRisk(Option<usize>),
    #[cfg(target_os = "windows")]
    PortForwardSessionCount(Option<usize>),
    SocksWs(Option<Box<(Option<config::Socks5Server>, String)>>),
    #[cfg(target_os = "macos")]
    HasNoActiveConns(Option<bool>),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Whiteboard((String, crate::whiteboard::CustomEvent)),
    ControlPermissionsRemoteModify(Option<bool>),
    #[cfg(target_os = "windows")]
    FileTransferEnabledState(Option<bool>),
    /// CM -> server: the connection manager's WINDOW went away, which is not the same event
    /// as the operator disconnecting a peer. Linux only, and deliberately: there a session
    /// logout closes every window, and the close arrives at the CM indistinguishable from a
    /// person clicking it - measured on KDE, the CM gets no signal and logind still reports the
    /// session active. So the ambiguous case ends the session WITHOUT the no-retry reason and
    /// the peer is allowed to reconnect (landing on the greeter after a logout), while the
    /// explicit Disconnect button keeps sending `Close` and kicking for good.
    #[cfg(target_os = "linux")]
    CmWindowClosed,
    // --- DRM/KMS capture (opt-in `drm` feature) over the `_drm` service-scoped channel ---
    // All of the following are `cfg(all(linux, drm))`, so the drm-off IPC wire is byte-identical
    // to upstream. `_drm` protocol: the client sends `DrmHello`, the service `DrmDisplayList`, the
    // client replies `DrmStart{display}`, then the service streams `DrmFrame` + send_raw(BGRA) and
    // `DrmCursor` + send_raw(RGBA). A frame/cursor header is ALWAYS immediately followed by exactly
    // one `send_raw()` payload (the same header-then-raw pairing as `FileBlockFromCM`). This keeps
    // the header extensible. The zero-copy `DrmFrameDmabuf(DmabufDesc)` sibling below carries only a
    // small JSON metadata descriptor; the scanout dma-buf fd rides an SCM_RIGHTS ancillary message on
    // the same `DrmConn` send (see `DrmConn::send_msg`), so it has NO trailing `send_raw()` body.
    /// Client -> service, first on `_drm`: whether the service may wake sleeping displays before
    /// it answers. The cache warm at every `--server` start says no: no peer is waiting for it.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmHello { wake: bool },
    /// Client -> service: begin streaming the chosen display.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    // `need_cpu` is set by an unprivileged consumer that could not open a render-node convert context
    // (drmtap_open_render failed, e.g. no /dev/dri/renderD* access). The service then streams the
    // CPU-converted `DrmFrame` path for this connection instead of a dma-buf fd the consumer cannot
    // detile, so a render-node-less seat still captures instead of losing the stream.
    // `accept_packet` is opt-in. An older client can read only one descriptor per frame.
    DrmStart {
        display: i32,
        need_cpu: bool,
        #[serde(default)]
        accept_packet: bool,
    },
    /// Service -> client: the enumerated DRM displays (sent once, before frames).
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmDisplayList(Vec<DrmDisplayInfo>),
    /// Service -> client: the connector topology changed mid-stream (a monitor hotplug/unplug/modeset,
    /// observed by the service's udev DRM-uevent listener). Carries the freshly-enumerated list so the
    /// consumer can swap its sticky positive availability cache off the hot path, WITHOUT re-probing
    /// `_drm` (which would trip the enumeration restart loop). Interleaved with frames on the same
    /// stream; carries no `send_raw()` body and no fd.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmDisplaysChanged(Vec<DrmDisplayInfo>),
    /// Service -> client: a frame header; the packed BGRA pixels follow via `send_raw()`.
    /// CPU-fallback path (no render node, or no transferable dma-buf): pixels cross the wire.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmFrame {
        width: u32,
        height: u32,
        /// See `DmabufDesc::plane_rotation`; absent from a producer older than this field.
        #[serde(default)]
        plane_rotation: Option<u32>,
        /// See `DmabufDesc::cursor_pos`: the cursor plane position read right after this frame,
        /// or `None` when the cursor is hidden, the read failed or the producer predates the field.
        #[serde(default)]
        cursor_pos: Option<(i32, i32)>,
    },
    /// Service -> client: a zero-copy dma-buf frame descriptor. The scanout fd is NOT a field; when
    /// `desc.has_fd` it rides an SCM_RIGHTS ancillary message on the same `DrmConn::send_msg`, and
    /// there is NO trailing `send_raw()` body. The unprivileged `--server` imports the fd and does
    /// the EGL detile/convert itself (see `DmabufDesc`).
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmFrameDmabuf(DmabufDesc),
    /// Service -> client: a hardware-cursor header; the RGBA pixels follow via `send_raw()`.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    DrmCursor {
        id: u64,
        width: u32,
        height: u32,
        hotx: i32,
        hoty: i32,
        /// Whether the hotspot came from the driver, or was inferred from the bitmap.
        ///
        /// Absent means the producer predates the field, and the default must then be TRUE, not
        /// `bool::default()`. These messages are JSON over a unix socket between two processes
        /// that are upgraded separately: an old root service can be streaming to a freshly
        /// started `--server`, and its `{"hotx": 12, "hoty": 11}` carries no provenance. Read as
        /// `false`, the new consumer would throw that hotspot away and re-infer one from the
        /// upright bitmap, moving the cursor on a rotated display for the length of the upgrade.
        /// Defaulting to true means "no provenance available, so behave as the old protocol did"
        /// -- use the point the producer sent. It is not a claim that the value was measured; a
        /// new producer that wants re-inference says `hot_measured: false` explicitly, which
        /// serializes, so new-to-new is unaffected.
        #[serde(default = "legacy_hot_measured")]
        hot_measured: bool,
    },
    /// The session is recorded (the caller records it, or this computer does
    /// for the server's rule): the connection window says so.
    Recorded(bool),
    /// The recording broke off while the rule says every session is
    /// recorded: the session ends with this reason (recording_rule).
    RecordingStopped(String),
}

/// The default for a `hot_measured` that is not on the wire at all; see the field's docs.
#[cfg(all(target_os = "linux", feature = "drm"))]
fn legacy_hot_measured() -> bool {
    true
}

#[tokio::main(flavor = "current_thread")]
pub async fn start(postfix: &str) -> ResultType<()> {
    crate::server_rights::settle_before_ipc(postfix);
    let mut incoming = new_listener(postfix).await?;
    loop {
        if let Some(result) = incoming.next().await {
            match result {
                Ok(stream) => {
                    let mut stream = Connection::new(stream);
                    let postfix = postfix.to_owned();
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if config::is_service_ipc_postfix(&postfix) {
                        if !authorize_service_scoped_ipc_connection(&stream, &postfix) {
                            continue;
                        }
                    }
                    // Root, or a process of this account running this program
                    // (an installed client); see ipc/unix_peer.rs
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if postfix.is_empty() && !authorize_unix_main_ipc_connection(&stream) {
                        continue;
                    }
                    #[cfg(windows)]
                    if postfix.is_empty() {
                        // Windows main IPC (`postfix == ""`) is authorized here.
                        // Other security-sensitive channels use dedicated authorization paths:
                        // - `_portable_service`: portable-service listener + handshake policy
                        // - service-scoped postfixes: service-specific listener/authorization
                        if !authorize_windows_main_ipc_connection(&stream, &postfix) {
                            continue;
                        }
                    }
                    // Who may change the locked settings: the service's
                    // server process on Windows holds the lock
                    let peer = Peer::of(&stream, &postfix);
                    #[cfg(target_os = "macos")]
                    let run = ipc_auth::peer_run(&stream);
                    tokio::spawn(async move {
                        loop {
                            match stream.next().await {
                                Err(err) => {
                                    log::trace!("ipc '{}' connection closed: {}", postfix, err);
                                    break;
                                }
                                Ok(Some(data)) => {
                                    // On Linux/macOS, the protected `_service` channel is used only for
                                    // syncing config between root service and the active user process,
                                    // and for root's settings commands (ipc/command.rs).
                                    //
                                    // NOTE: `is_service_ipc_postfix()` also includes `_uinput_*`, but those
                                    // channels are handled by the dedicated uinput listener/protocol in
                                    // `src/server/uinput.rs` and therefore do not share this Data enum
                                    // allowlist. The SyncConfig allowlist here is intentionally scoped to the
                                    // `_service` channel only.
                                    //
                                    // Keep this explicit branch to avoid policy drift between `_service` and
                                    // uinput IPC paths while still minimizing exposed message surface here.
                                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                                    if is_service_sync_postfix(&postfix) {
                                        #[cfg(target_os = "macos")]
                                        if !ipc_auth::is_still_the_peer(&stream, run, &postfix) {
                                            break;
                                        }
                                        if matches!(
                                            &data,
                                            Data::SyncConfig(_)
                                                | Data::SyncServiceConfig(None)
                                                | Data::HandOverSecrets(
                                                    HandOver::Secrets(_) | HandOver::Settings(_)
                                                )
                                                | Data::ResourcePolicyToken(_)
                                                | Data::DataProtectionEvent(_)
                                                | Data::KeepAuditRecords(_)
                                                | Data::RootChannelAsk(_)
                                                | Data::NdResponseRelease(None)
                                                | Data::DevicePasswordFromRoot(_)
                                        ) {
                                            handle_service_sync(data, &mut stream, &peer).await;
                                        } else if command::is_command(&data, stream.peer_uid()) {
                                            command::serve(data, &mut stream, &peer).await;
                                        } else {
                                            log::warn!(
                                                "Rejected non-sync data on protected _service IPC channel: postfix={}, data_kind={:?}, peer_uid={:?}",
                                                postfix,
                                                std::mem::discriminant(&data),
                                                stream.peer_uid()
                                            );
                                            // Close the connection to avoid keeping a protected channel
                                            // alive while repeatedly receiving invalid traffic.
                                            break;
                                        }
                                        continue;
                                    }
                                    handle(data, &mut stream, &peer, postfix.is_empty()).await;
                                }
                                Ok(None) => {
                                    // `Ok(None)` means a complete frame arrived but did not
                                    // deserialize into `Data`. Peer close/reset is returned as
                                    // `Err` by `ConnectionTmpl::next()`. Keep the historical
                                    // ignore behavior except on the protected `_service` channel.
                                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                                    {
                                        if is_service_sync_postfix(&postfix) {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                Err(err) => {
                    log::error!("Couldn't get client: {:?}", err);
                }
            }
        }
    }
}

/// Config name under which a client that joined or paired with a server
/// hands the device token to the server process, which keeps it.
pub const IPC_JOINED_DEVICE_TOKEN: &str = "neodesk-joined-device-token";
/// The server process's public key (base64), for a join in another
/// process (onboard/device_key.rs).
pub const IPC_PUBLIC_KEY: &str = "public-key";
/// Whether 2FA is on ("Y" or "N"). The 2FA secret itself stays in the
/// process that holds the device's secrets (L442).
pub const IPC_2FA_SET: &str = "2fa-set";
/// The Companion's tickets with something unread (nd_tickets.rs), which the
/// tray asks the process with the device token for.
pub const IPC_TICKETS_UNREAD: &str = "nd-tickets-unread";
/// Whether this device is offline because its proxy can't be used, Y or N.
pub const IPC_PROXY_UNUSABLE: &str = "proxy-unusable";
/// What the service's last device register came to, so a `neodesk --enroll`
/// in another process can report the service's outcome (#1565).
pub const IPC_ENROLLMENT_OUTCOME: &str = "nd-enrollment-outcome";
/// The service's own log folder, which `--enroll` points at when the service
/// has not registered yet. The service answers because on Windows its folder
/// (%ProgramData%) is not the admin command's (%APPDATA%) (#1565).
pub const IPC_SERVICE_LOG_DIR: &str = "nd-service-log-dir";

fn bool_to_yn(value: bool) -> String {
    if value { "Y" } else { "N" }.to_owned()
}

/// The pipe `postfix` of the portable service's launcher, from its helper:
/// named as the launcher names it, also when the launcher is a quick support
/// process and the helper isn't (portable_service::QUICK_SUPPORT_ARG).
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) fn launcher_ipc_path(postfix: &str, quick_support: bool) -> String {
    if quick_support {
        quick_support_ipc_path(postfix)
    } else {
        own_ipc_names(Config::ipc_path(postfix))
    }
}

/// The IPC path of `postfix` in a quick support process. It is quick support
/// from every package, the Companion's too (onboard::is_companion_package),
/// so the Companion's own names have no part in it.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn quick_support_ipc_path(postfix: &str) -> String {
    crate::onboard::namespaced_ipc_path(&package_ipc_names(Config::ipc_path(postfix), false))
}

/// The IPC path of `postfix` for this process. A quick support process uses
/// names of its own, so it never reaches an installed client's server,
/// connection manager or service. The pipes of an installed client's
/// service on Windows have protected names.
pub(crate) fn ipc_path(postfix: &str) -> String {
    // The connection window can have a name of its own
    #[cfg(windows)]
    let cm_name = cm_pipe::name();
    #[cfg(windows)]
    let postfix = match postfix {
        cm_pipe::COMMON_NAME => cm_name.as_str(),
        _ => postfix,
    };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::onboard::is_quick_support() {
        return quick_support_ipc_path(postfix);
    }
    let path = own_ipc_names(Config::ipc_path(postfix));
    #[cfg(windows)]
    if is_shared_pipe_on_windows(postfix) && is_installed_once() {
        return protected_pipe_path(&path);
    }
    path
}

/// `path` as this build names it. The Companion's pipes on Windows are
/// `neodesk-companion` instead of `neodesk`, so NeoDesk Desktop and the
/// Companion installed on one computer each reach their own service
/// (neodeskapp/neodesk#616). The crate's tests use names of their own
/// (`neodesk-test` instead of `neodesk`), so a NeoDesk that is installed and
/// running on the computer that runs them never answers their IPC calls.
#[inline]
fn own_ipc_names(path: String) -> String {
    // On a Mac the Companion keeps Desktop's sockets until it moved off the
    // jobs it shared with Desktop (platform/macos/job_names.rs, neodesk#812)
    #[cfg(target_os = "macos")]
    let own = crate::platform::macos::uses_own_jobs();
    #[cfg(any(windows, target_os = "linux"))]
    let own = crate::onboard::is_companion_package();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let own = false;
    package_ipc_names(path, own)
}

/// `path` with the Companion's name in it (`companion`) or Desktop's.
fn package_ipc_names(path: String, companion: bool) -> String {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let path = if companion {
        crate::onboard::companion_id::companion_ipc_path(&path, hbb_common::config::EXE_NAME)
    } else {
        path
    };
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let _ = companion;
    #[cfg(test)]
    return path.replacen(
        hbb_common::config::EXE_NAME,
        &format!("{}-test", hbb_common::config::EXE_NAME),
        1,
    );
    #[cfg(not(test))]
    path
}

/// The pipe path `path` under the prefix whose names only elevated
/// administrators and LocalSystem may create (L485). Any account may make
/// any other pipe name while the service is stopped and so keep the service
/// from serving; this name it can't take.
#[cfg(any(windows, test))]
fn protected_pipe_path(path: &str) -> String {
    const PIPES: &str = r"\\.\pipe\";
    match path.strip_prefix(PIPES) {
        Some(name) => format!(r"{PIPES}ProtectedPrefix\Administrators\{name}"),
        None => path.to_owned(),
    }
}

/// Whether the client is installed, read once per process: every process
/// of an installed client, the service and the person's, must agree on the
/// names of the service's pipes.
#[cfg(windows)]
fn is_installed_once() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(crate::platform::is_installed)
}

pub async fn new_listener(postfix: &str) -> ResultType<Incoming> {
    let path = ipc_path(postfix);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let should_scrub_parent_entries = ensure_secure_ipc_parent_dir(&path, postfix)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let existing_listener_alive = check_pid(postfix).await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if should_scrub_parent_entries_after_check_pid(
        should_scrub_parent_entries,
        existing_listener_alive,
    ) {
        scrub_secure_ipc_parent_dir(&path, postfix)?;
    }
    let mut endpoint = Endpoint::new(path.clone());
    let security_attrs = {
        #[cfg(windows)]
        {
            if postfix == "_portable_service" {
                portable_service_listener_security_attributes()
            } else if is_shared_pipe_on_windows(postfix) {
                shared_pipe_security_attributes()
            } else {
                Ok(SecurityAttributes::empty())
            }
        }
        #[cfg(not(windows))]
        {
            SecurityAttributes::allow_everyone_create()
        }
    };
    match security_attrs {
        Ok(attr) => endpoint.set_security_attributes(attr),
        Err(err) => {
            log::error!("Failed to set ipc{} security: {}", postfix, err);
            #[cfg(windows)]
            if postfix == "_portable_service" {
                // Fail closed for `_portable_service` when SDDL construction fails.
                // This endpoint is security-critical and must not start with default ACLs.
                return Err(err.into());
            }
        }
    };
    match endpoint.incoming() {
        Ok(incoming) => {
            if postfix == crate::POSTFIX_SERVICE {
                log::info!("Started protected ipc service server: postfix={}", postfix);
            } else {
                log::info!("Started ipc{} server at path: {}", postfix, &path);
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                // NOTE: On Linux/macOS, some IPC sockets are intentionally world-connectable
                // (0666) so the active (non-root) user process can connect. Authorization is
                // enforced at accept-time for these channels, and the protected `_service`
                // channel is further restricted by an explicit message allowlist (SyncConfig
                // only).
                let socket_mode = if config::is_service_ipc_postfix(postfix) {
                    0o0666
                } else {
                    0o0600
                };
                if let Err(err) =
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(socket_mode))
                {
                    log::error!(
                        "Failed to set permissions on ipc{} socket at path {}: {}",
                        postfix,
                        &path,
                        err
                    );
                    std::fs::remove_file(&path).ok();
                    return Err(err.into());
                }
                write_pid(postfix);
            }
            Ok(incoming)
        }
        Err(err) => {
            log::error!(
                "Failed to start ipc{} server at path {}: {}",
                postfix,
                path,
                err
            );
            Err(err.into())
        }
    }
}

pub struct CheckIfRestart {
    stop_service: String,
    rendezvous_servers: Vec<String>,
    audio_input: String,
    voice_call_input: String,
    ws: String,
    disable_udp: String,
    allow_insecure_tls_fallback: String,
    api_server: String,
}

impl CheckIfRestart {
    pub fn new() -> CheckIfRestart {
        CheckIfRestart {
            stop_service: Config::get_option("stop-service"),
            rendezvous_servers: Config::get_rendezvous_servers(),
            audio_input: Config::get_option("audio-input"),
            voice_call_input: Config::get_option("voice-call-input"),
            ws: Config::get_option(OPTION_ALLOW_WEBSOCKET),
            disable_udp: Config::get_option(config::keys::OPTION_DISABLE_UDP),
            allow_insecure_tls_fallback: Config::get_option(
                config::keys::OPTION_ALLOW_INSECURE_TLS_FALLBACK,
            ),
            api_server: Config::get_option("api-server"),
        }
    }
}
impl Drop for CheckIfRestart {
    fn drop(&mut self) {
        // If https proxy is used, we need to restart rendezvous mediator.
        // No need to check if https proxy is used, because this option does not change frequently
        // and restarting mediator is safe even https proxy is not used.
        let allow_insecure_tls_fallback_changed = self.allow_insecure_tls_fallback
            != Config::get_option(config::keys::OPTION_ALLOW_INSECURE_TLS_FALLBACK);
        if allow_insecure_tls_fallback_changed
            || self.stop_service != Config::get_option("stop-service")
            || self.rendezvous_servers != Config::get_rendezvous_servers()
            || self.ws != Config::get_option(OPTION_ALLOW_WEBSOCKET)
            || self.disable_udp != Config::get_option(config::keys::OPTION_DISABLE_UDP)
            || self.api_server != Config::get_option("api-server")
        {
            if allow_insecure_tls_fallback_changed {
                hbb_common::tls::reset_tls_cache();
            }
            RendezvousMediator::restart();
        }
        if self.audio_input != Config::get_option("audio-input") {
            crate::audio_service::restart();
        }
        if self.voice_call_input != Config::get_option("voice-call-input") {
            crate::audio_service::set_voice_call_input_device(
                Some(Config::get_option("voice-call-input")),
                true,
            )
        }
    }
}

async fn handle(data: Data, stream: &mut Connection, peer: &Peer, on_main_channel: bool) {
    // Only the Windows data protection arm reads the channel.
    #[cfg(not(windows))]
    let _ = on_main_channel;
    match data {
        // Windows: the app window hands a caller-side data protection event over
        // on the main channel (its own calls out). authorize_windows_main_ipc_connection
        // already checked the program; this --server takes it only when it owns
        // the queue (installed, elevated/SYSTEM, the fetch loop). The receiver
        // stamps side:caller. A refused event is still dealt with (true → the
        // sender drops it); when this process isn't the owner, false tells the
        // sender nobody is here, so it keeps the event for a later try (#1464).
        #[cfg(windows)]
        Data::DataProtectionEvent(event)
            if on_main_channel && crate::hbbs_http::data_protection::windows_event_owner() =>
        {
            let _ = crate::hbbs_http::data_protection::take_service_event(&event);
            allow_err!(stream.send(&Data::DataProtectionEventTaken(true)).await);
        }
        #[cfg(windows)]
        Data::DataProtectionEvent(_) if on_main_channel => {
            allow_err!(stream.send(&Data::DataProtectionEventTaken(false)).await);
        }
        Data::SystemInfo(_) => {
            let info = format!(
                "log_path: {}, config: {}, username: {}",
                Config::log_path().to_str().unwrap_or(""),
                Config::file().to_str().unwrap_or(""),
                crate::username(),
            );
            allow_err!(stream.send(&Data::SystemInfo(Some(info))).await);
        }
        Data::ClickTime(_) => {
            // Now while remote input is being typed
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            let t = crate::server::remote_click_time();
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let t = crate::server::CLICK_TIME.load(Ordering::SeqCst);
            allow_err!(stream.send(&Data::ClickTime(t)).await);
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::MouseMoveTime(_) => {
            let t = crate::server::MOUSE_MOVE_TIME.load(Ordering::SeqCst);
            allow_err!(stream.send(&Data::MouseMoveTime(t)).await);
        }
        Data::Close => {
            log::info!("Receive close message");
            if EXIT_RECV_CLOSE.load(Ordering::SeqCst) {
                #[cfg(not(any(target_os = "android", target_os = "linux")))]
                crate::server::input_service::fix_key_down_timeout_at_exit();
                // Off this task: the uinput keyboard blocks on its own runtime to send the key-ups.
                #[cfg(target_os = "linux")]
                std::thread::spawn(crate::server::input_service::fix_key_down_timeout_at_exit)
                    .join()
                    .ok();
                if is_server() {
                    // Its turn-off also drains the displays given back
                    let _ = privacy_mode::turn_off_privacy(0, Some(PrivacyModeState::OffByPeer));
                    privacy_mode::drain_pending_displays();
                    crate::server::audit_outbox::log_lost();
                }
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                if crate::is_main() {
                    // below part is for main windows can be reopen during rustdesk installation and installing service from UI
                    // this make new ipc server (domain socket) can be created.
                    std::fs::remove_file(&ipc_path("")).ok();
                    #[cfg(target_os = "linux")]
                    {
                        hbb_common::sleep((crate::platform::SERVICE_INTERVAL * 2) as f32 / 1000.0)
                            .await;
                        // https://github.com/rustdesk/rustdesk/discussions/9254
                        crate::run_me::<&str>(vec!["--no-server"]).ok();
                    }
                    #[cfg(target_os = "macos")]
                    {
                        // our launchagent interval is 1 second
                        hbb_common::sleep(1.5).await;
                        std::process::Command::new("open")
                            .arg("-n")
                            .arg(&format!("/Applications/{}.app", crate::get_app_name()))
                            .spawn()
                            .ok();
                    }
                    // leave above open a little time
                    hbb_common::sleep(0.3).await;
                    // in case below exit failed
                    crate::platform::quit_gui();
                }
                std::process::exit(-1); // to make sure --server luauchagent process can restart because SuccessfulExit used
            }
        }
        Data::OnlineStatus(_) => {
            let x = config::get_online_state();
            let confirmed = Config::get_key_confirmed();
            allow_err!(stream.send(&Data::OnlineStatus(Some((x, confirmed)))).await);
        }
        Data::PairingProof((path, None)) => {
            let proof = crate::hbbs_http::enrollment::proof_for_others(
                crate::hbbs_http::pairing_proof::METHOD,
                &path,
            );
            allow_err!(stream.send(&Data::PairingProof((path, proof))).await);
        }
        #[cfg(not(target_os = "ios"))]
        Data::SealedCall(SealedCall::Ask {
            method,
            path,
            authorization,
        }) => {
            let answer =
                crate::common::sealed_call_for_other_process(&method, &path, &authorization).await;
            if let Err(err) = &answer {
                hbb_common::throttled_log!(
                    std::time::Duration::from_secs(60),
                    warn,
                    "Sealed call {method} for another process not made: {err}"
                );
            }
            allow_err!(
                stream
                    .send(&Data::SealedCall(SealedCall::Answer(answer)))
                    .await
            );
        }
        #[cfg(target_os = "macos")]
        Data::CompanionUpdateCheck(key) if stream.peer_uid() == Some(0) => {
            let answer = crate::updater::companion::answer_root_update_check(&key)
                .await
                .map_err(|err| err.to_string());
            allow_err!(stream.send(&Data::CompanionUpdateAnswer(answer)).await);
        }
        #[cfg(target_os = "macos")]
        Data::CompanionUpdateFailure(digest) if stream.peer_uid() == Some(0) => {
            crate::updater::companion::note_update_failure(digest);
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::NdChat(request) => crate::nd_chat::serve(request, stream).await,
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::NdSupport(request) => {
            // The session's requests run blocking calls of their own
            let answer = tokio::task::spawn_blocking(move || {
                crate::onboard::companion::service_request(&request)
            })
            .await
            .unwrap_or_default();
            allow_err!(stream.send(&Data::NdSupport(answer)).await);
        }
        Data::HandOverSecrets(HandOver::Secrets(mut secrets)) => {
            let left = !peer.may_change_locked() && leave_locked_secrets(&mut secrets);
            if left {
                peer.refused("the password, 2FA secret or unlock PIN of an older profile");
            }
            if let Some(mut public_key) = take_handed_over_secrets(*secrets) {
                // Without the key the copies stay in the profile
                if left {
                    public_key.clear();
                }
                allow_err!(
                    stream
                        .send(&Data::HandOverSecrets(HandOver::Held(public_key)))
                        .await
                );
            }
        }
        Data::Socks(s) => match s {
            None => {
                allow_err!(stream.send(&Data::Socks(Config::get_socks())).await);
            }
            Some(data) => {
                if !peer.may_change_locked() {
                    peer.refused("a change to the proxy");
                    return;
                }
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                if crate::response::servers_locked() && !peer.may_override_response() {
                    peer.refused("a change to the proxy while the device's IT blocks or isolates it");
                    return;
                }
                let _nat = CheckTestNatType::new();
                if data.proxy.is_empty() {
                    Config::set_socks(None);
                } else {
                    Config::set_socks(Some(data));
                }
                RendezvousMediator::restart();
                log::info!("socks updated");
            }
        },
        Data::SocksWs(s) => match s {
            None => {
                allow_err!(
                    stream
                        .send(&Data::SocksWs(Some(Box::new((
                            Config::get_socks(),
                            Config::get_option(OPTION_ALLOW_WEBSOCKET)
                        )))))
                        .await
                );
            }
            _ => {}
        },
        #[cfg(feature = "flutter")]
        Data::VideoConnCount(None) => {
            let n = crate::server::AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|x| x.conn_type == crate::server::AuthConnType::Remote)
                .count();
            allow_err!(stream.send(&Data::VideoConnCount(Some(n))).await);
        }
        Data::Config((name, value)) => match value {
            #[cfg(any(windows, test))]
            None if crate::onboard::companion_move::is_ipc(&name) => {
                let value = Some(crate::onboard::companion_move::told(&name));
                allow_err!(stream.send(&Data::Config((name, value))).await);
            }
            None => {
                let value;
                if name == "id" {
                    value = Some(Config::get_id());
                } else if name == "temporary-password" {
                    value = Some(password::temporary_password());
                } else if name == IPC_2FA_SET {
                    // Whether 2FA is on, never the secret (L442)
                    value = Some(bool_to_yn(crate::auth_2fa::get_2fa(None).is_some()));
                } else if name == "permanent-password-set" {
                    value = Some(if Config::has_permanent_password() {
                        "Y".to_owned()
                    } else {
                        "N".to_owned()
                    });
                } else if name == "permanent-password-is-preset" {
                    value = Some(if Config::is_using_preset_password() {
                        "Y".to_owned()
                    } else {
                        "N".to_owned()
                    });
                } else if name == "salt" {
                    value = Some(Config::get_salt());
                } else if name == "rendezvous_server" {
                    value = Some(format!(
                        "{},{}",
                        Config::get_rendezvous_server(),
                        Config::get_rendezvous_servers().join(",")
                    ));
                } else if name == "rendezvous_servers" {
                    value = Some(Config::get_rendezvous_servers().join(","));
                } else if name == IPC_PUBLIC_KEY {
                    // A join in another process sends the console this
                    // process's key, the one it signs with (L438)
                    value = crate::hbbs_http::enrollment::public_key_b64();
                } else if name == "fingerprint" {
                    value = if Config::get_key_confirmed() {
                        Some(crate::common::pk_to_fingerprint(Config::get_key_pair().1))
                    } else {
                        None
                    };
                } else if name == "hide_cm" {
                    value = if crate::hbbs_http::sync::is_pro() || crate::common::is_custom_client()
                    {
                        Some(hbb_common::password_security::hide_cm().to_string())
                    } else {
                        None
                    };
                } else if name == "voice-call-input" {
                    value = crate::audio_service::get_voice_call_input_device();
                } else if name == "trusted-devices" {
                    value = Some(Config::get_trusted_devices_json());
                } else if name == IPC_PROXY_UNUSABLE {
                    value = Some(bool_to_yn(
                        crate::rendezvous_mediator::PROXY_UNUSABLE.load(Ordering::SeqCst),
                    ));
                } else if name == IPC_ENROLLMENT_OUTCOME {
                    // The service answers `--enroll` with its last register's
                    // outcome; empty until it has registered this run (#1565)
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        value = crate::hbbs_http::neodesk::last_enroll_outcome_ipc();
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    {
                        value = None;
                    }
                } else if name == IPC_SERVICE_LOG_DIR {
                    // The service's own log folder (where `init_log` writes the
                    // "service" process), computed here so it is the service's
                    // folder, not the asking command's (#1565).
                    value = Some(
                        Config::log_path()
                            .join("service")
                            .to_string_lossy()
                            .into_owned(),
                    );
                } else if name == IPC_TICKETS_UNREAD {
                    // The Companion's tray: tickets with something unread
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        value = crate::nd_tickets::unread().map(|n| n.to_string());
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    {
                        value = None;
                    }
                } else {
                    value = None;
                }
                allow_err!(stream.send(&Data::Config((name, value))).await);
            }
            #[cfg(any(windows, test))]
            Some(value) if crate::onboard::companion_move::is_ipc(&name) => {
                crate::onboard::companion_move::take(&name, value, peer.may_override_response());
            }
            // The server an administrator was shown and allowed, or the OPEN
            // value to take that word back (--leave-server). Only an
            // administrator (may_override_response) may do either.
            Some(shown) if name == crate::server_rights::OPTION => {
                let taken = peer.may_override_response()
                    && if shown == crate::server_rights::OPEN {
                        crate::server_rights::withdraw();
                        true
                    } else {
                        crate::server_rights::allow(&shown)
                    };
                if !taken {
                    peer.refused("to change the server's rights");
                }
                allow_err!(stream.send(&Data::Config((name, Some(bool_to_yn(taken))))).await);
            }
            Some(value) => {
                if crate::settings_lock::is_locked_config(&name) && !peer.may_change_locked() {
                    peer.refused(&format!("a change to {name}"));
                    // The writes that wait for an answer hear the refusal
                    if name == "permanent-password" || name == keys::OPTION_2FA {
                        allow_err!(
                            stream
                                .send(&Data::Config((name.clone(), Some(bool_to_yn(false)))))
                                .await
                        );
                    }
                    return;
                }
                if crate::settings_lock::is_locked_config(&name) {
                    note_held_secrets();
                }
                let mut updated = true;
                if name == "id" {
                    // An empty id would wipe the local id and unconfirm the key (cf. #15626).
                    if value.is_empty() {
                        log::warn!("Ignoring empty id write over IPC");
                        updated = false;
                    } else {
                        Config::set_key_confirmed(false);
                        Config::set_id(&value);
                    }
                } else if name == "temporary-password" {
                    password::update_temporary_password();
                } else if name == "permanent-password" {
                    if Config::is_disable_change_permanent_password() {
                        log::warn!("Changing permanent password is disabled");
                        updated = false;
                    } else {
                        // The dialog asks for the minimum length; the command
                        // line and older scripts may still set a shorter one
                        if !hbb_common::config::is_permanent_password_long_enough(&value) {
                            log::warn!(
                                "The new permanent password is shorter than {} characters",
                                hbb_common::config::PERMANENT_PASSWORD_MIN_LEN
                            );
                        }
                        updated = Config::set_permanent_password(&value);
                    }
                    // Explicitly ACK/NACK permanent-password writes. This allows UIs/FFI to
                    // distinguish "accepted by daemon" vs "IPC send succeeded" without
                    // reading back any secret.
                    let ack = if updated { "Y" } else { "N" }.to_owned();
                    allow_err!(stream.send(&Data::Config((name.clone(), Some(ack)))).await);
                } else if name == keys::OPTION_2FA {
                    // Turns 2FA on with a secret the window made, or off with
                    // an empty value, and answers whether it took it (L442)
                    updated = value.is_empty()
                        || crate::auth_2fa::get_2fa(Some(value.clone())).is_some();
                    if updated {
                        Config::set_option(keys::OPTION_2FA.to_owned(), value);
                    }
                    allow_err!(
                        stream
                            .send(&Data::Config((name.clone(), Some(bool_to_yn(updated)))))
                            .await
                    );
                } else if name == "salt" {
                    Config::set_salt(&value);
                } else if name == "voice-call-input" {
                    crate::audio_service::set_voice_call_input_device(Some(value), true);
                } else if name == "unlock-pin" {
                    Config::set_unlock_pin(&value);
                } else if name == IPC_JOINED_DEVICE_TOKEN {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    crate::onboard::store_device_token(&value);
                } else {
                    return;
                }
                if updated {
                    log::info!("{} updated", name);
                }
            }
        },
        Data::ConnectionModeChanged(None) => {
            allow_err!(
                stream
                    .send(&Data::ConnectionModeChanged(Some(
                        config::connection_mode().to_owned(),
                    )))
                    .await
            );
        }
        Data::ConnectionModeChanged(Some(_)) => {}
        Data::Options(value) => match value {
            // The secret options (the 2FA secret) never travel this
            // channel (L442)
            None => {
                let v = Config::get_options_for_other_process();
                allow_err!(stream.send(&Data::Options(Some(v))).await);
            }
            Some(mut value) => {
                if !peer.may_change_locked() {
                    let kept = crate::settings_lock::keep_locked_options(
                        &mut value,
                        &Config::get_options(),
                    );
                    if !kept.is_empty() {
                        peer.refused(&format!(
                            "a change to the locked options {}",
                            kept.join(", ")
                        ));
                    }
                }
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                keep_response_lock(&mut value, &Config::get_options(), peer);
                let _chk = CheckIfRestart::new();
                let _nat = CheckTestNatType::new();
                if let Some(v) = value.get("privacy-mode-impl-key") {
                    crate::privacy_mode::switch(v);
                }
                #[cfg(all(target_os = "linux", feature = "drm"))]
                let drm_capture_was_on = crate::platform::linux::drm_login_screen_allowed();
                // What the server's strategy manages stays the server's (A267)
                crate::hbbs_http::sync::keep_server_managed(&mut value, &Config::get_options());
                // What only the service writes stays the service's
                let set_key = crate::server_rights::take_set_key(&mut value);
                keep_service_owned(&mut value, &Config::get_options());
                let allowed = peer.may_override_response() && crate::server_rights::allow_set(&mut value, set_key);
                #[cfg(any(windows, test))]
                crate::onboard::companion_move::move_server(&value, allowed);
                Config::set_options_from_other_process(value);
                if allowed {
                    crate::server_rights::note_allowed();
                }
                // Before the window hears that its join went through
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                crate::onboard::companion::follow_server();
                allow_err!(stream.send(&Data::Options(None)).await);
                // Not from a UI that hosts this IPC itself: its copy of the config can be older
                // than the service's, and the sync sends all of it.
                #[cfg(all(target_os = "linux", feature = "drm"))]
                if crate::is_server() {
                    crate::platform::linux::sync_drm_capture_to_service(drm_capture_was_on).await;
                }
            }
        },
        Data::NatType(_) => {
            let t = Config::get_nat_type();
            allow_err!(stream.send(&Data::NatType(Some(t))).await);
        }
        // The device's secrets (key pair, stored permanent password, 2FA
        // secret) never travel this channel (L442)
        Data::SyncConfig(Some(configs)) => {
            // The whole config, the locked settings with it
            if !peer.may_change_locked() {
                peer.refused("a change to the whole config");
                allow_err!(stream.send(&Data::SyncConfig(None)).await);
                return;
            }
            let (config, mut config2) = *configs;
            // The whole config, but not what only the service writes: the
            // server's sealed decisions (#1017)
            keep_service_owned(&mut config2.options, &Config::get_options());
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            {
                keep_response_lock(&mut config2.options, &Config2::get().options, peer);
                if crate::response::servers_locked() && !peer.may_override_response() {
                    keep_proxy(&mut config2);
                }
            }
            let _chk = CheckIfRestart::new();
            Config::set_from_other_process(config);
            Config2::set_from_other_process(config2);
            allow_err!(stream.send(&Data::SyncConfig(None)).await);
        }
        Data::SettingsLock(request) => ipc_lock::serve(request, stream, peer).await,
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        Data::NdResponseRelease(None) => ipc_lock::serve_response_release(stream, peer).await,
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        Data::NdUnattendedClear(None) => ipc_lock::serve_unattended_clear(stream, peer).await,
        #[cfg(windows)]
        Data::NdFleetRemove(None) => ipc_lock::serve_fleet_remove(stream, peer).await,
        Data::SyncConfig(None) => {
            allow_err!(
                stream
                    .send(&Data::SyncConfig(Some(
                        (
                            Config::get_for_other_process(),
                            Config2::get_for_other_process()
                        )
                            .into()
                    )))
                    .await
            );
        }
        #[cfg(windows)]
        Data::SyncWinCpuUsage(None) => {
            allow_err!(
                stream
                    .send(&Data::SyncWinCpuUsage(
                        hbb_common::platform::windows::cpu_uage_one_minute()
                    ))
                    .await
            );
        }
        Data::TestRendezvousServer => {
            crate::test_rendezvous_server();
        }
        Data::Deployed => {
            crate::rendezvous_mediator::NEEDS_DEPLOY.store(false, Ordering::SeqCst);
            crate::rendezvous_mediator::RendezvousMediator::restart();
        }
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::SwitchSidesRequest(id) => {
            let uuid = crate::server::switch_sides::new_uuid();
            crate::server::insert_switch_sides_uuid(id, uuid.clone(), Vec::new());
            allow_err!(
                stream
                    .send(&Data::SwitchSidesRequest(uuid.to_string()))
                    .await
            );
        }
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::SwitchSidesAgain(id, switched) => {
            let answer = switched
                .parse()
                .ok()
                .and_then(|switched| crate::server::switch_back_uuid(id, &switched))
                .map_or(Data::Empty, |uuid| Data::SwitchSidesRequest(uuid.to_string()));
            allow_err!(stream.send(&answer).await);
        }
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::SwitchSidesUuid(uuid, id, action, None) => {
            let allowed = uuid
                .parse::<uuid::Uuid>()
                .map(|uuid| match action {
                    SwitchSidesUuidAction::Check => {
                        crate::server::has_pending_switch_sides_uuid(&id, &uuid)
                    }
                    SwitchSidesUuidAction::Consume => {
                        crate::server::claim_pending_switch_sides_uuid(&id, &uuid)
                    }
                })
                .unwrap_or(false);
            allow_err!(
                stream
                    .send(&Data::SwitchSidesUuid(uuid, id, action, Some(allowed)))
                    .await
            );
        }
        #[cfg(windows)]
        Data::ControlledSessionCount(_) => {
            allow_err!(
                stream
                    .send(&Data::ControlledSessionCount(
                        crate::Connection::alive_conns().len()
                    ))
                    .await
            );
        }
        #[cfg(target_os = "macos")]
        Data::HasNoActiveConns(None) => {
            allow_err!(
                stream
                    .send(&Data::HasNoActiveConns(Some(
                        crate::updater::has_no_active_conns()
                    )))
                    .await
            );
        }
        #[cfg(all(
            feature = "flutter",
            not(any(target_os = "android", target_os = "ios"))
        ))]
        Data::ControllingSessionCount(count) => {
            crate::updater::update_controlling_session_count(count);
        }
        #[cfg(target_os = "linux")]
        Data::TerminalSessionCount(_) => {
            let count = crate::terminal_service::get_terminal_session_count(true);
            allow_err!(stream.send(&Data::TerminalSessionCount(count)).await);
        }
        #[cfg(target_os = "linux")]
        Data::AuditRecordsAtRisk(None) => {
            let count = crate::server::audit_outbox::at_risk();
            allow_err!(stream.send(&Data::AuditRecordsAtRisk(Some(count))).await);
        }
        #[cfg(feature = "hwcodec")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::CheckHwcodec => {
            scrap::hwcodec::start_check_process();
        }
        #[cfg(feature = "hwcodec")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::HwCodecConfig(c) => {
            match c {
                None => {
                    let v = match scrap::hwcodec::HwCodecConfig::get_set_value() {
                        Some(v) => Some(serde_json::to_string(&v).unwrap_or_default()),
                        None => None,
                    };
                    allow_err!(stream.send(&Data::HwCodecConfig(v)).await);
                }
                Some(v) => {
                    // --server and portable
                    scrap::hwcodec::HwCodecConfig::set(v);
                }
            }
        }
        Data::WaylandScreencastRestoreToken((key, value)) => {
            let v = if value == "get" {
                let opt = get_local_option(key.clone());
                #[cfg(not(target_os = "linux"))]
                {
                    Some(opt)
                }
                #[cfg(target_os = "linux")]
                {
                    let v = if opt.is_empty() {
                        if scrap::wayland::pipewire::is_rdp_session_hold() {
                            "fake token".to_string()
                        } else {
                            "".to_owned()
                        }
                    } else {
                        opt
                    };
                    Some(v)
                }
            } else if value == "clear" {
                set_local_option(key.clone(), "".to_owned());
                #[cfg(target_os = "linux")]
                scrap::wayland::pipewire::close_session();
                Some("".to_owned())
            } else {
                None
            };
            if let Some(v) = v {
                allow_err!(
                    stream
                        .send(&Data::WaylandScreencastRestoreToken((key, v)))
                        .await
                );
            }
        }
        Data::RemoveTrustedDevices(v) => {
            Config::remove_trusted_devices(&v);
        }
        Data::ClearTrustedDevices => {
            Config::clear_trusted_devices();
        }
        Data::InstallOption(opt) => match opt {
            Some((_k, _v)) => {
                #[cfg(target_os = "windows")]
                if let Err(e) = crate::platform::windows::update_install_option(&_k, &_v) {
                    log::error!(
                        "Failed to update install option \"{}\" to \"{}\", error: {}",
                        &_k,
                        &_v,
                        e
                    );
                }
            }
            None => {
                // `None` is usually used to get values.
                // This branch is left blank for unification and further use.
            }
        },
        #[cfg(target_os = "windows")]
        Data::PortForwardSessionCount(c) => match c {
            None => {
                let count = crate::server::AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c.conn_type == crate::server::AuthConnType::PortForward)
                    .count();
                allow_err!(
                    stream
                        .send(&Data::PortForwardSessionCount(Some(count)))
                        .await
                );
            }
            _ => {
                // Port forward session count is only a get value.
            }
        },
        Data::ControlPermissionsRemoteModify(_) => {
            use hbb_common::rendezvous_proto::control_permissions::Permission;
            let state =
                crate::server::get_control_permission_state(Permission::remote_modify, true);
            allow_err!(
                stream
                    .send(&Data::ControlPermissionsRemoteModify(state))
                    .await
            );
        }
        #[cfg(target_os = "windows")]
        Data::FileTransferEnabledState(_) => {
            use hbb_common::rendezvous_proto::control_permissions::Permission;
            let state = crate::server::get_control_permission_state(Permission::file, false);
            let enabled = state.unwrap_or_else(|| {
                crate::server::Connection::is_permission_enabled_locally(
                    config::keys::OPTION_ENABLE_FILE_TRANSFER,
                )
            }) && crate::onboard::org_policy_allows(config::keys::OPTION_ENABLE_FILE_TRANSFER);
            allow_err!(
                stream
                    .send(&Data::FileTransferEnabledState(Some(enabled)))
                    .await
            );
        }
        _ => {}
    };
}

#[cfg(target_os = "windows")]
pub(crate) fn generate_one_time_ipc_token() -> ResultType<String> {
    use hbb_common::rand::{rngs::OsRng, RngCore as _};
    use std::fmt::Write as _;

    let mut random_bytes = [0u8; IPC_TOKEN_RANDOM_BYTES];
    let mut rng = OsRng;
    rng.try_fill_bytes(&mut random_bytes).map_err(|err| {
        hbb_common::anyhow::anyhow!(
            "failed to generate portable service ipc token from OsRng: {}",
            err
        )
    })?;

    let mut token = String::with_capacity(IPC_TOKEN_LEN);
    for byte in random_bytes {
        let _ = write!(token, "{:02x}", byte);
    }
    Ok(token)
}

#[cfg(target_os = "windows")]
pub(crate) fn constant_time_ipc_token_eq(expected: &str, candidate: &str) -> bool {
    if expected.len() != IPC_TOKEN_LEN || candidate.len() != IPC_TOKEN_LEN {
        return false;
    }
    expected
        .as_bytes()
        .iter()
        .zip(candidate.as_bytes().iter())
        .fold(0u8, |diff, (left, right)| diff | (*left ^ *right))
        == 0
}

#[cfg(target_os = "windows")]
pub(crate) async fn portable_service_ipc_handshake_as_client<T>(
    stream: &mut ConnectionTmpl<T>,
    token: &str,
) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    stream
        .send(&Data::DataPortableService(DataPortableService::AuthToken(
            token.to_owned(),
        )))
        .await?;
    match stream
        .next_timeout(PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS)
        .await?
    {
        Some(Data::DataPortableService(DataPortableService::AuthResult(true))) => Ok(()),
        Some(Data::DataPortableService(DataPortableService::AuthResult(false))) => {
            bail!("portable service ipc handshake was rejected by server")
        }
        Some(_) | None => bail!("portable service ipc handshake returned an unexpected response"),
    }
}

#[cfg(target_os = "windows")]
pub(crate) async fn portable_service_ipc_handshake_as_server<T, F>(
    stream: &mut ConnectionTmpl<T>,
    pending_launch: bool,
    mut validate_token: F,
) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
    // Token validators must use `constant_time_ipc_token_eq` or an equivalent
    // fixed-length comparison; this handshake is part of the privilege boundary.
    F: FnMut(&str) -> bool,
{
    // A launching helper opens its shared memory after verifying this pipe.
    let token_timeout_ms = if pending_launch {
        crate::portable_service::PORTABLE_SERVICE_STARTUP_TIMEOUT.as_millis() as u64
    } else {
        PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS
    };
    let authorized = match stream.next_timeout(token_timeout_ms).await? {
        Some(Data::DataPortableService(DataPortableService::AuthToken(token))) => {
            validate_token(&token)
        }
        Some(_) | None => false,
    };
    stream
        .send(&Data::DataPortableService(DataPortableService::AuthResult(
            authorized,
        )))
        .await?;
    if !authorized {
        bail!("portable service ipc handshake failed")
    }
    Ok(())
}

#[inline]
/// Connects to the pipe `postfix` by its plain name, also from a quick
/// support process, whose own names are namespaced: a quick support app
/// hands its link to the installed Companion this way (onboard/companion.rs).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) async fn connect_unnamespaced(
    ms_timeout: u64,
    postfix: &str,
) -> ResultType<ConnectionTmpl<ConnClient>> {
    connect_with_path(ms_timeout, &own_ipc_names(Config::ipc_path(postfix))).await
}

/// The path `connect_unnamespaced` connects to, for diagnostics in callers'
/// logs when a connection fails.
pub(crate) fn unnamespaced_ipc_path(postfix: &str) -> String {
    own_ipc_names(Config::ipc_path(postfix))
}

async fn connect_with_path(ms_timeout: u64, path: &str) -> ResultType<ConnectionTmpl<ConnClient>> {
    #[cfg(windows)]
    let client = timeout(ms_timeout, connect_pipe(path)).await??;
    #[cfg(not(windows))]
    let client = timeout(ms_timeout, Endpoint::connect(path)).await??;
    Ok(ConnectionTmpl::new(client))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
fn select_server_uid_for_user_main_ipc(
    server_uids: &[u32],
    active_uid: Option<u32>,
    prefer_root: bool,
) -> ResultType<u32> {
    let mut server_uids = server_uids.to_vec();
    server_uids.sort_unstable();
    server_uids.dedup();

    match server_uids.as_slice() {
        [] => {
            if let Some(uid) = active_uid {
                // If no `--server` processes are found but the active user is identifiable,
                // try the active user anyway because the main process may also listen on "" IPC.
                return Ok(uid);
            } else {
                bail!("No --server process found for user main IPC")
            }
        }
        [uid] => return Ok(*uid),
        _ => {}
    }

    if prefer_root && server_uids.contains(&0) {
        return Ok(0);
    }
    if let Some(active_uid) = active_uid.filter(|uid| server_uids.contains(uid)) {
        return Ok(active_uid);
    }
    bail!("Multiple --server processes found for user main IPC");
}

/// Whether two programs are the same one of the installed app. On macOS that
/// is there twice: in /Applications, and as the copy that runs as root.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn is_same_installed_program(one: &std::path::Path, other: &std::path::Path) -> bool {
    #[cfg(target_os = "macos")]
    if let (Some(one_dir), Some(other_dir)) = (one.parent(), other.parent()) {
        if one.file_name() == other.file_name()
            && crate::platform::macos::service_copy::both_installed(
                one_dir,
                other_dir,
                &crate::platform::macos::app_link::installed_bundles(&crate::get_app_name()),
            )
        {
            return true;
        }
    }
    one == other
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn running_server_uids_for_current_exe() -> ResultType<Vec<u32>> {
    let current_exe = std::env::current_exe()?;
    let current_exe_path = std::fs::canonicalize(&current_exe)?;
    let current_pid = hbb_common::sysinfo::Pid::from_u32(std::process::id());
    let mut sys = hbb_common::sysinfo::System::new();
    sys.refresh_processes();
    let mut server_uids = Vec::new();
    for process in sys.processes().values() {
        if process.pid() == current_pid {
            continue;
        }
        if process.cmd().get(1).map_or(true, |arg| arg != "--server") {
            continue;
        }
        let Ok(process_path) = std::fs::canonicalize(process.exe()) else {
            continue;
        };
        if !is_same_installed_program(&process_path, &current_exe_path) {
            continue;
        }
        let Some(uid) = process.user_id().map(|uid| **uid as u32) else {
            // Root CLI management commands need a stable matching `--server` target.
            // If this key process races during enumeration, failing the command is clearer
            // than silently skipping it; `--server` is not expected to exit frequently.
            bail!("Failed to read --server process uid");
        };
        server_uids.push(uid);
    }
    Ok(server_uids)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn user_main_ipc_server_uid() -> ResultType<u32> {
    let server_uids = running_server_uids_for_current_exe()?;
    #[cfg(target_os = "linux")]
    let prefer_root = crate::platform::linux::is_login_screen_wayland();
    #[cfg(target_os = "macos")]
    let prefer_root = false;
    select_server_uid_for_user_main_ipc(&server_uids, active_uid(), prefer_root)
}

pub async fn connect(ms_timeout: u64, postfix: &str) -> ResultType<ConnectionTmpl<ConnClient>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let use_user_main_ipc = USE_USER_MAIN_IPC.with(|use_user_main| use_user_main.get());
        let is_root_main_ipc =
            unsafe { hbb_common::libc::geteuid() == 0 } && postfix.is_empty() && use_user_main_ipc;
        if is_root_main_ipc {
            let uid = user_main_ipc_server_uid()?;
            return connect_user_main(ms_timeout, uid).await;
        }
        let path = ipc_path(postfix);
        let mut conn = connect_with_path(ms_timeout, &path).await?;
        // The root service's sockets: only root may answer there
        if config::is_service_ipc_postfix(postfix) && !unix_peer::is_root_service(conn.peer_uid())
        {
            bail!("The IPC peer of {postfix} is not root");
        }
        if postfix.is_empty()
            && unix_peer::waits_for_admission(
                unsafe { hbb_common::libc::geteuid() },
                crate::platform::is_installed(),
            )
        {
            conn.wait_for_main_admission(ms_timeout).await?;
        }
        if unix_peer::is_account_channel(postfix) && !ipc_auth::is_account_listener(&conn, postfix)
        {
            bail!("Another program answers on this account's IPC socket {postfix}");
        }
        return Ok(conn);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let path = ipc_path(postfix);
        let conn = connect_with_path(ms_timeout, &path).await?;
        #[cfg(windows)]
        if refuses_main_ipc_server(postfix, Config::holds_secrets(), conn.server_is_local_system())
        {
            bail!("the main IPC server is not the service");
        }
        #[cfg(windows)]
        if postfix == cm_pipe::COMMON_NAME {
            cm_pipe::check(&conn)?;
        }
        Ok(conn)
    }
}

/// Whether a process refuses the IPC server it reached under `postfix`.
/// The window of an installed client (it does not hold the device's
/// secrets) talks on the main pipe to the service only, not to a process
/// that made an instance of its pipe name before the service started: what
/// it sends there can be a secret, a new permanent password, a 2FA secret
/// or a device token (L442), and what it takes from there includes the key
/// proof of a pairing or a join ([`pairing_proof`], L483).
#[cfg(any(windows, test))]
fn refuses_main_ipc_server(postfix: &str, holds_secrets: bool, server_is_service: bool) -> bool {
    postfix.is_empty() && !holds_secrets && !server_is_service
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub async fn connect_for_uid(
    ms_timeout: u64,
    uid: u32,
    postfix: &str,
) -> ResultType<ConnectionTmpl<ConnClient>> {
    if postfix.is_empty() {
        return connect_user_main(ms_timeout, uid).await;
    }
    let path = own_ipc_names(Config::ipc_path_for_uid(uid, postfix));
    connect_with_path(ms_timeout, &path).await
}

/// Root's connection to the main socket of the account `uid`: refused
/// unless that account's server process answers. The account owns the
/// socket's folder, so any of its processes could listen there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn connect_user_main(ms_timeout: u64, uid: u32) -> ResultType<ConnectionTmpl<ConnClient>> {
    let path = own_ipc_names(Config::ipc_path_for_uid(uid, ""));
    let conn = connect_with_path(ms_timeout, &path).await?;
    if !is_user_main_server(conn.peer_uid(), conn.peer_pid(), uid) {
        bail!("Rejected user IPC peer for uid {}", uid);
    }
    Ok(conn)
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub async fn start_pa() {
    use crate::audio_service::AUDIO_DATA_SIZE_U8;

    match new_listener("_pa").await {
        Ok(mut incoming) => {
            loop {
                if let Some(result) = incoming.next().await {
                    match result {
                        Ok(stream) => {
                            let mut stream = Connection::new(stream);
                            if !authorize_account_ipc_connection(&stream, "_pa") {
                                continue;
                            }
                            let mut device: String = "".to_owned();
                            if let Some(Ok(Some(Data::Config((_, Some(x)))))) =
                                stream.next_timeout2(1000).await
                            {
                                device = x;
                            }
                            if !device.is_empty() {
                                device = crate::platform::linux::get_pa_source_name(&device);
                            }
                            if device.is_empty() {
                                device = crate::platform::linux::get_pa_monitor();
                            }
                            if device.is_empty() {
                                continue;
                            }
                            let spec = pulse::sample::Spec {
                                format: pulse::sample::Format::F32le,
                                channels: 2,
                                rate: crate::platform::PA_SAMPLE_RATE,
                            };
                            log::info!("pa monitor: {:?}", device);
                            // systemctl --user status pulseaudio.service
                            let mut buf: Vec<u8> = vec![0; AUDIO_DATA_SIZE_U8];
                            match psimple::Simple::new(
                                None,                             // Use the default server
                                &crate::get_app_name(),           // Our application’s name
                                pulse::stream::Direction::Record, // We want a record stream
                                Some(&device),                    // Use the default device
                                "record",                         // Description of our stream
                                &spec,                            // Our sample format
                                None,                             // Use default channel map
                                None, // Use default buffering attributes
                            ) {
                                Ok(s) => loop {
                                    if let Ok(_) = s.read(&mut buf) {
                                        let out =
                                            if buf.iter().filter(|x| **x != 0).next().is_none() {
                                                vec![]
                                            } else {
                                                buf.clone()
                                            };
                                        if let Err(err) = stream.send_raw(out.into()).await {
                                            log::error!("Failed to send audio data:{}", err);
                                            break;
                                        }
                                    }
                                },
                                Err(err) => {
                                    log::error!("Could not create simple pulse: {}", err);
                                }
                            }
                        }
                        Err(err) => {
                            log::error!("Couldn't get pa client: {:?}", err);
                        }
                    }
                }
            }
        }
        Err(err) => {
            log::error!("Failed to start pa ipc server: {}", err);
        }
    }
}

pub struct ConnectionTmpl<T> {
    inner: Framed<T, BytesCodec>,
}

pub type Connection = ConnectionTmpl<Conn>;

impl<T> ConnectionTmpl<T>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    pub fn new(conn: T) -> Self {
        Self {
            inner: Framed::new(conn, BytesCodec::new()),
        }
    }

    /// Refuses frames over `n` bytes at their header, before anything of
    /// them is read or allocated.
    pub fn limit_frames(&mut self, n: usize) {
        self.inner.codec_mut().set_max_packet_length(n);
    }

    pub async fn send(&mut self, data: &Data) -> ResultType<()> {
        let v = serde_json::to_vec(data)?;
        self.inner.send(bytes::Bytes::from(v)).await?;
        Ok(())
    }

    async fn send_config(&mut self, name: &str, value: String) -> ResultType<()> {
        self.send(&Data::Config((name.to_owned(), Some(value))))
            .await
    }

    /// Waits until the main IPC listener admitted this process: it checks
    /// the peer's program when it accepts, which needs this process still
    /// running (see ipc/unix_peer.rs). Any answer comes only after that.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn wait_for_main_admission(&mut self, ms_timeout: u64) -> ResultType<()> {
        self.send(&Data::OnlineStatus(None)).await?;
        match self.next_timeout(ms_timeout.max(MAIN_ADMISSION_TIMEOUT_MS)).await? {
            Some(Data::OnlineStatus(Some(_))) => Ok(()),
            _ => bail!("The main IPC listener did not admit this process"),
        }
    }

    pub async fn next_timeout(&mut self, ms_timeout: u64) -> ResultType<Option<Data>> {
        Ok(timeout(ms_timeout, self.next()).await??)
    }

    pub async fn next_timeout2(&mut self, ms_timeout: u64) -> Option<ResultType<Option<Data>>> {
        if let Ok(x) = timeout(ms_timeout, self.next()).await {
            Some(x)
        } else {
            None
        }
    }

    pub async fn next(&mut self) -> ResultType<Option<Data>> {
        match self.inner.next().await {
            Some(res) => {
                let bytes = res?;
                if let Ok(s) = std::str::from_utf8(&bytes) {
                    if let Ok(data) = serde_json::from_str::<Data>(s) {
                        return Ok(Some(data));
                    }
                }
                return Ok(None);
            }
            _ => {
                bail!("reset by the peer");
            }
        }
    }

    pub async fn send_raw(&mut self, data: Bytes) -> ResultType<()> {
        self.inner.send(data).await?;
        Ok(())
    }

    pub async fn next_raw(&mut self) -> ResultType<bytes::BytesMut> {
        match self.inner.next().await {
            Some(Ok(res)) => Ok(res),
            _ => {
                bail!("reset by the peer");
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_config(name: &str) -> ResultType<Option<String>> {
    get_config_async(name, 1_000).await
}

/// The server process's public key and key proof for the pairing request
/// or the join at `path`, None when no server process answers or it
/// refuses (an older one signs no join). In the window of an installed
/// client on Windows, [`connect`] refuses a main pipe whose server is not
/// the service ([`refuses_main_ipc_server`]), so a proof from any other
/// process is never used: the request then goes out without one.
pub async fn pairing_proof(path: &str) -> Option<(String, Vec<(String, String)>)> {
    let mut c = connect(1_000, "").await.ok()?;
    c.send(&Data::PairingProof((path.to_owned(), None)))
        .await
        .ok()?;
    match c.next_timeout(1_000).await {
        Ok(Some(Data::PairingProof((answered, Some(proof))))) if answered == path => Some(proof),
        _ => None,
    }
}

/// How long the window waits for the server process to make a sealed call:
/// the call may try plain TLS, native TLS and the TCP proxy, 12 s each.
const SEALED_CALL_TIMEOUT_MS: u64 = 60_000;

/// Has the server process make the sealed NeoDesk API call `method` `path`
/// with the account token `authorization` (common.rs
/// call_through_server_process). None when no server process answers; in
/// the window of an installed client on Windows that includes a main pipe
/// whose server is not the service ([`refuses_main_ipc_server`]).
pub async fn sealed_call(
    method: &str,
    path: &str,
    authorization: &str,
) -> Option<Result<String, String>> {
    let mut c = connect(1_000, "").await.ok()?;
    c.send(&Data::SealedCall(SealedCall::Ask {
        method: method.to_owned(),
        path: path.to_owned(),
        authorization: authorization.to_owned(),
    }))
    .await
    .ok()?;
    match c.next_timeout(SEALED_CALL_TIMEOUT_MS).await {
        Ok(Some(Data::SealedCall(SealedCall::Answer(answer)))) => Some(answer),
        _ => None,
    }
}

/// Whether `postfix` is the `_service` channel of the root service on
/// Linux and macOS (or the tests' stand-in for it).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_service_sync_postfix(postfix: &str) -> bool {
    #[cfg(test)]
    if postfix == ipc_lock::TEST_SERVICE_POSTFIX
        || postfix == ipc_lock::TEST_SESSION_HOST_POSTFIX
        || postfix == ipc_lock::TEST_ADMIN_SESSION_HOST_POSTFIX
        || postfix == ipc_lock::TEST_ROOT_POSTFIX
    {
        return true;
    }
    postfix == crate::POSTFIX_SERVICE
}

/// The root service's IPC. The session host receives a private snapshot
/// after it proves it was started by the service or LaunchAgent. Other
/// clients get the same redacted snapshot they get on the main channel.
/// The process at the other end of a connection to the audit channel,
/// when it is the session host this root service started (or root): its
/// process id. Checked at accept by peer credentials, as for `_service`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn audit_channel_peer(stream: &Connection) -> Option<u32> {
    if !authorize_service_scoped_ipc_connection(stream, crate::POSTFIX_SERVICE) {
        return None;
    }
    if !Peer::of(stream, crate::POSTFIX_SERVICE).is_service_peer() {
        return None;
    }
    stream.peer_pid()
}

/// Keeps the options only the service writes, as the service has them, in
/// options or a whole config another process hands it (the window's
/// settings, a session's config sync): the server's minimum key exchange
/// version and the decisions the device keeps for the organization
/// (onboard keep_service_options), among them the server's unattended
/// access (#1017).
pub(crate) fn keep_service_owned(
    incoming: &mut HashMap<String, String>,
    current: &HashMap<String, String>,
) {
    crate::kx_minimum::keep(incoming, current);
    crate::server_rights::keep(incoming, current);
    crate::idle_time::keep(incoming, current);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    crate::onboard::keep_service_options(incoming, current);
}

/// While the device's IT blocks or isolates it, its servers change only
/// through an administrator of the device, and such a change releases both
/// first (response/mod.rs). Nobody else pauses it either. Both hold for
/// options and for a whole config.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn keep_response_lock(
    sent: &mut HashMap<String, String>,
    current: &HashMap<String, String>,
    peer: &Peer,
) {
    use crate::response::{keep_unpaused, server_change, servers_locked, ServerChange};
    let by_admin = peer.may_override_response();
    match server_change(sent, current, servers_locked(), by_admin) {
        ServerChange::Release => {
            crate::response::release_local("server change");
        }
        ServerChange::Refused => {
            peer.refused("a change of the servers while the device's IT blocks or isolates it");
        }
        ServerChange::Free => {}
    }
    if keep_unpaused(sent, current, servers_locked(), by_admin) {
        peer.refused("Pause while the device's IT blocks or isolates it");
    }
}

/// The proxy in `sent` stays this process's own: the way to the server is
/// under the same rule as the server while the device's IT blocks or isolates
/// it. Of the whole config only, the options have none.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn keep_proxy(sent: &mut Config2) {
    let kept = serde_json::to_value(&*sent).and_then(|mut value| {
        value["socks"] = serde_json::to_value(Config2::get())?["socks"].take();
        serde_json::from_value(value)
    });
    match kept {
        Ok(kept) => *sent = kept,
        Err(err) => {
            log::error!("The config that was sent can't be read, this one stays: {err}");
            *sent = Config2::get();
        }
    }
}

/// The address of the proxy in `config`, empty without one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn proxy_in(config: &Config2) -> String {
    serde_json::to_value(config)
        .ok()
        .and_then(|config| config["socks"]["proxy"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn handle_service_sync(data: Data, stream: &mut Connection, peer: &Peer) {
    let public_config = || {
        Box::new((
            Config::get_for_other_process(),
            Config2::get_for_other_process(),
        ))
    };
    let response = match data {
        Data::SyncConfig(Some(configs)) => {
            let (mut config, mut config2) = *configs;
            let _chk = CheckIfRestart::new();
            if peer.is_service_peer() {
                // The person's process never says whom an administrator allowed
                crate::server_rights::keep(&mut config2.options, &Config::get_options());
                // The session host is where the strategy runs (sync.rs
                // store_strategy_options), so the notes of which options the
                // server manages come FROM it here — they must not be dropped,
                // or a later hand-back can't give the device its own value back.
                // Nor where an isolated computer may still connect to
                if crate::response::servers_locked() && stream.peer_uid() != Some(0) {
                    crate::settings_lock::keep_servers(&mut config2.options, &Config::get_options());
                    crate::response::keep_unpaused(&mut config2.options, &Config2::get().options, true, false);
                    keep_proxy(&mut config2);
                }
                // The service keeps its own trusted devices, like every process;
                // only the floor crosses, and the service raises it itself for an
                // older app that changed the password without raising it (#1298).
                Config::set_from_user_server_at_service(config, config2);
                Data::SyncConfig(None)
            } else {
                let mut kept = crate::settings_lock::keep_locked_options(
                    &mut config2.options,
                    &Config::get_options(),
                );
                if Config::keep_locked_fields(&mut config, &mut config2) {
                    kept.push("the ID, password, unlock PIN or proxy".to_owned());
                }
                // What only the service writes (the server's sealed
                // decisions, #1017) stays the service's
                keep_service_owned(&mut config2.options, &Config::get_options());
                keep_response_lock(&mut config2.options, &Config2::get().options, peer);
                // The notes of which options the server manages are the
                // service's; a config from any other process keeps them.
                crate::hbbs_http::sync::keep_server_managed(&mut config2.options, &Config::get_options());
                if !kept.is_empty() {
                    peer.refused(&format!("a change to {}", kept.join(", ")));
                }
                Config::set_from_other_process(config);
                Config2::set_from_other_process(config2);
                Data::SyncConfig((!kept.is_empty()).then(public_config))
            }
        }
        Data::SyncConfig(None) => Data::SyncConfig(Some(public_config())),
        Data::SyncServiceConfig(None) if peer.is_service_peer() => {
            let config =
                Config::get_service_config().map(|config| Box::new((config, Config2::get())));
            Data::SyncServiceConfig(config)
        }
        Data::HandOverSecrets(HandOver::Secrets(mut secrets)) if peer.is_service_peer() => {
            // A service without a key takes over a whole profile, after a new
            // install an administrator's only. The key is looked at again after
            // the wait for the groups
            let whole = takes_a_profile() && comes_whole(peer).await && takes_a_profile();
            if !whole {
                leave_held_secrets(&mut secrets);
                let two_factor = secrets.options.contains_key(keys::OPTION_2FA);
                if leave_locked_secrets(&mut secrets) {
                    log::warn!("Left the password, 2FA secret or unlock PIN of an older profile: only an administrator sets them");
                    if crate::platform::settings_import::is_new_install() {
                        note_locks_left(two_factor);
                    }
                }
            }
            let Some(public_key) = take_handed_over_secrets(*secrets) else {
                return;
            };
            Data::HandOverSecrets(HandOver::Held(public_key))
        }
        Data::HandOverSecrets(HandOver::Settings(configs)) if peer.is_service_peer() => {
            let (config, config2) = *configs;
            let _chk = CheckIfRestart::new();
            if takes_a_profile() {
                let whole = comes_whole(peer).await;
                take_profile_settings(config, config2, whole);
            }
            return;
        }
        Data::ResourcePolicyToken(token) if peer.is_service_peer() => {
            Data::ResourcePolicyTokenTaken(crate::hbbs_http::resource_policy::take_service_token(
                token,
            ))
        }
        Data::DataProtectionEvent(event) if peer.is_service_peer() => {
            Data::DataProtectionEventTaken(crate::hbbs_http::data_protection::take_service_event(
                &event,
            ))
        }
        Data::KeepAuditRecords(ask) if peer.is_service_peer() => {
            Data::KeptAuditRecords(crate::server::kept_records::answer(ask))
        }
        // An administrator's process alone, never the person's app: the
        // service of a Mac owns the isolation
        Data::NdResponseRelease(None)
            if stream.peer_uid() == Some(0) && crate::response::in_service() =>
        {
            let released = crate::response::release_local("release command");
            Data::NdResponseRelease(Some(if released { "released" } else { "none" }.to_owned()))
        }
        Data::RootChannelAsk(work) if peer.is_service_peer() => {
            Data::RootChannelStatus(crate::root_channel::status_for_app(work))
        }
        Data::DevicePasswordFromRoot(boxed) => {
            // Only root itself, by the socket's peer credentials, may set the
            // device password this way: the login-window process writes only
            // the file, so it passes the change here. A person's process must
            // not get a new way to set the password (#472).
            let taken = if peer.is_root() {
                let _chk = CheckIfRestart::new();
                let (storage, salt) = *boxed;
                let _ = Config::set_permanent_password_storage_for_sync(&storage, &salt);
                true
            } else {
                peer.refused("a device password set at the login window");
                false
            };
            Data::DevicePasswordTaken(taken)
        }
        _ => return,
    };
    allow_err!(stream.send(&response).await);
}

/// Set by a root service that left the password or other locked settings of a
/// profile behind, see [`locks_left`]. The home page says so until somebody
/// closes the notice (locks_left_notice.dart).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const OPTION_LOCKS_LEFT: &str = "nd-locks-left";

/// The value of [`OPTION_LOCKS_LEFT`]: whether two-factor authentication is
/// among what stayed behind.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn locks_left(two_factor: bool) -> &'static str {
    if two_factor {
        "2fa"
    } else {
        "Y"
    }
}

/// Set by a root service that was newly installed for a person with a proxy, see
/// [`proxy_note`]. The same notice says it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const OPTION_PROXY_NOTE: &str = "nd-install-proxy";

/// The value of [`OPTION_PROXY_NOTE`]: "left" for a proxy that stayed behind, the
/// host and port of one that came over.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn proxy_note(proxy: &crate::settings_lock::ProfileProxy) -> Option<&str> {
    use crate::settings_lock::ProfileProxy;
    match proxy {
        ProfileProxy::Unset => None,
        ProfileProxy::Stays => Some("left"),
        ProfileProxy::Comes(place) => Some(place),
    }
}

/// Sets [`OPTION_LOCKS_LEFT`]. A value that names two-factor authentication
/// stays.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn note_locks_left(two_factor: bool) {
    if two_factor || Config::get_option(OPTION_LOCKS_LEFT).is_empty() {
        Config::set_option(OPTION_LOCKS_LEFT.to_owned(), locks_left(two_factor).to_owned());
    }
}

/// Whether the root service without a key takes the profile of `peer` whole: any
/// profile where no new install was noted (settings_import.rs), else that of an
/// administrator.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn comes_whole(peer: &Peer) -> bool {
    !crate::platform::settings_import::is_new_install() || peer.is_administrator().await
}

/// Whether this is a root service that has no key itself.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn takes_a_profile() -> bool {
    Config::holds_secrets() && !Config::secrets_in_memory() && Config::get_existing_key_pair().is_none()
}

/// The root service's side of [`HandOver::Settings`] on Linux and macOS:
/// takes the ID and settings of the profile that hands over its key, only
/// while this service has no key itself. That is a root service without a
/// config of its own: on a Mac that comes from 1.5.0, whose root service
/// never started, or one whose config was removed. Its server process takes
/// the root service's whole config, so without this it would take an empty
/// one over its own and the computer would lose its server
/// (neodeskapp/neodesk#642). What this service has set itself stays: its
/// options, proxy, unlock PIN and stored password. No secret comes this
/// way; the key pair, the stored password and the secret options are
/// handed over as [`HandOver::Secrets`]. Unless the profile comes `whole`
/// ([`comes_whole`]), its locked options, the Telegram bot among them, stay
/// behind, apart from what only narrows (settings_lock.rs leave_locked), and its
/// proxy by the rule of settings_lock.rs profile_proxy. The trusted devices never
/// come this way.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn take_profile_settings(config: Config, mut config2: Config2, whole: bool) -> bool {
    if !takes_a_profile() {
        return false;
    }
    if !config.id.is_empty() {
        Config::set_id(&config.id);
    }
    let own_socks = Config::get_socks();
    let own_options = Config2::get().options;
    if !whole {
        use crate::settings_lock::{leave_locked, profile_proxy, ProfileProxy};
        let mut left = leave_locked(&mut config2.options, &own_options);
        config2.options.remove(OPTION_LOCKS_LEFT);
        config2.options.remove(OPTION_PROXY_NOTE);
        let mut proxy = ProfileProxy::Unset;
        if own_socks.is_none() {
            let mut options = config2.options.clone();
            options.extend(own_options);
            proxy = profile_proxy(&proxy_in(&config2), &options);
        }
        if !matches!(proxy, ProfileProxy::Comes(_)) {
            keep_proxy(&mut config2);
        }
        if let Some(note) = proxy_note(&proxy) {
            Config::set_option(OPTION_PROXY_NOTE.to_owned(), note.to_owned());
        }
        if proxy == ProfileProxy::Stays {
            left = true;
            crate::platform::settings_import::say_proxy_stays();
        }
        if left {
            log::info!("Left the proxy or locked settings of the profile: only an administrator sets them");
            note_locks_left(false);
        }
    }
    config2.options.extend(Config2::get().options);
    // Keeps this service's secret options and unlock PIN
    Config2::set_from_other_process(config2);
    if own_socks.is_some() {
        Config::set_socks(own_socks);
    }
    log::info!(
        "Took the ID and settings of the profile that hands over the device key: this service had no config of its own"
    );
    true
}

/// The status that names the kinds of secrets this computer's service once
/// had, as [`crate::settings_lock::LOCKED_CONFIG`] names them.
const HELD_SECRETS: &str = "held-secrets";

/// Notes which of the permanent password, the 2FA secret and the unlock PIN
/// this process has, before a change of them, and answers all it ever had.
/// One of these that was removed stays removed: an older profile's copy
/// doesn't take its place.
pub(crate) fn note_held_secrets() -> Vec<String> {
    let has: &[(&str, bool)] = if Config::holds_secrets() && !Config::secrets_in_memory() {
        &[
            ("permanent-password", Config::has_local_permanent_password()),
            (keys::OPTION_2FA, !Config::get_option(keys::OPTION_2FA).is_empty()),
            ("unlock-pin", !Config::get_unlock_pin().is_empty()),
        ]
    } else {
        &[]
    };
    note_held(has)
}

/// Adds the kinds of `now` that are there to [`HELD_SECRETS`] and answers all.
fn note_held(now: &[(&str, bool)]) -> Vec<String> {
    let noted = config::Status::get(HELD_SECRETS);
    let mut held: Vec<String> = noted.split(',').filter(|kind| !kind.is_empty()).map(str::to_owned).collect();
    for (kind, has) in now {
        if *has && !held.iter().any(|noted| noted == kind) {
            held.push((*kind).to_owned());
        }
    }
    config::Status::set(HELD_SECRETS, held.join(","));
    held
}

/// An install took over the settings of a person who is no administrator:
/// takes their unlock PIN out of this process's settings file, and their
/// window doesn't bring it later either.
pub(crate) fn leave_imported_pin() -> ResultType<()> {
    let file = Config2::file();
    let mut settings = serde_json::to_value(config::load_path::<Config2>(file.clone()))?;
    if settings["unlock_pin"] == "" {
        return Ok(());
    }
    settings["unlock_pin"] = "".into();
    config::store_path(file, serde_json::from_value::<Config2>(settings)?)?;
    note_held(&[("unlock-pin", true)]);
    log::info!("The unlock PIN of the profile was not taken over: only an administrator sets it");
    Ok(())
}

/// Takes out of `secrets` the kinds this process has or once had.
fn leave_held_secrets(secrets: &mut config::ProfileSecrets) {
    for kind in note_held_secrets() {
        match kind.as_str() {
            "permanent-password" => secrets.permanent_password = None,
            "unlock-pin" => secrets.unlock_pin = None,
            option => drop(secrets.options.remove(option)),
        }
    }
}

/// Takes out of `secrets` what only the rights of Unlock may set: the
/// permanent password, the secret options and the unlock PIN. Whether one of
/// them is not held anywhere but in the profile.
fn leave_locked_secrets(secrets: &mut config::ProfileSecrets) -> bool {
    leave_held_secrets(secrets);
    let password = secrets.permanent_password.take().is_some()
        && !Config::is_disable_change_permanent_password()
        && !Config::has_permanent_password();
    let options = !std::mem::take(&mut secrets.options).is_empty();
    let pin = secrets.unlock_pin.take().is_some() && !Config::is_disable_unlock_pin();
    password || options || pin
}

/// The holder's side of [`Data::HandOverSecrets`]: takes each secret only
/// when this process holds the device's secrets and never had one of that
/// kind, and answers with its public key (base64). None in a process that
/// does not hold the secrets.
fn take_handed_over_secrets(mut secrets: config::ProfileSecrets) -> Option<String> {
    if !Config::holds_secrets() || Config::secrets_in_memory() {
        return None;
    }
    leave_held_secrets(&mut secrets);
    if let Some(key_pair) = secrets.key_pair {
        if Config::adopt_key_pair_if_none(key_pair) {
            log::info!("Took the device key that a profile of an older version held");
        }
    }
    if let Some((storage, salt)) = secrets.permanent_password {
        if Config::adopt_permanent_password_if_none(&storage, &salt) {
            log::info!("Took the permanent password that a profile of an older version held");
        }
    }
    for (key, value) in secrets.options {
        let valid = key != keys::OPTION_2FA
            || crate::auth_2fa::get_2fa(Some(value.clone())).is_some();
        if valid && Config::adopt_secret_option_if_none(&key, &value) {
            log::info!("Took the {key} setting that a profile of an older version held");
        }
    }
    // A Mac from 1.5.0 kept the PIN only there (neodeskapp/neodesk#680)
    if let Some(pin) = secrets.unlock_pin {
        if Config::adopt_unlock_pin_if_none(&pin) {
            log::info!("Took the unlock PIN that a profile of an older version held");
        }
    }
    let (_, public_key) = Config::get_key_pair();
    (public_key.len() == hbb_common::sodiumoxide::crypto::sign::PUBLICKEYBYTES)
        .then(|| crate::encode64(public_key))
}

/// For a process that does not hold the device's secrets (the window of an
/// installed client on Windows), once `conn` reaches the service (L442).
/// The secrets an older version left in this profile (the key pair, the
/// stored permanent password, the 2FA secret) go to the service, which takes
/// each only when it has none of that kind yet, so an install keeps the
/// identity the server knows; the copies leave the profile once the service
/// answers that it holds the secrets. Without such copies this process only
/// learns the service's public key. Without an answer (an older service), or
/// with one without a key (it takes a password, a 2FA secret or an unlock PIN
/// only from an administrator's window), the copies stay until a later start.
pub async fn settle_device_secrets(conn: &mut ConnectionTmpl<ConnClient>) {
    if Config::holds_secrets() {
        return;
    }
    // Secrets go only to the service itself, and only its public key is
    // taken, not one from a process that made an instance of the same pipe
    // name before the service started
    #[cfg(windows)]
    if !conn.server_is_local_system() {
        log::warn!("The IPC server is not the service; this profile keeps its copies of the device's secrets for now");
        return;
    }
    let Some(secrets) = Config::secrets_in_files() else {
        learn_public_key(conn).await;
        return;
    };
    log::info!("This profile holds copies of the device's secrets: {secrets:?}");
    let mut held = None;
    if conn
        .send(&Data::HandOverSecrets(HandOver::Secrets(Box::new(secrets))))
        .await
        .is_ok()
    {
        if let Ok(Some(Data::HandOverSecrets(HandOver::Held(public_key)))) =
            conn.next_timeout(2_000).await
        {
            held = Some(public_key);
        }
    }
    if !after_hand_over(held) {
        learn_public_key(conn).await;
    }
}

/// Asks the service for the device's public key and keeps it for this
/// process.
async fn learn_public_key(conn: &mut ConnectionTmpl<ConnClient>) {
    if conn
        .send(&Data::Config((IPC_PUBLIC_KEY.to_owned(), None)))
        .await
        .is_ok()
    {
        if let Ok(Some(Data::Config((name, Some(public_key))))) = conn.next_timeout(1_000).await {
            if name == IPC_PUBLIC_KEY {
                if let Ok(public_key) = crate::decode64(public_key) {
                    Config::set_holder_public_key(public_key);
                }
            }
        }
    }
}

/// Takes the secrets out of this profile once the holder answered with its
/// public key, and keeps that public key for this process. False, with the
/// profile as it was, without an answer.
pub(crate) fn after_hand_over(held: Option<String>) -> bool {
    let public_key = held
        .and_then(|public_key| crate::decode64(public_key).ok())
        .filter(|public_key| {
            public_key.len() == hbb_common::sodiumoxide::crypto::sign::PUBLICKEYBYTES
        });
    let Some(public_key) = public_key else {
        log::warn!("The service did not take this profile's copies of the device's secrets yet");
        return false;
    };
    if Config::remove_secrets_from_files() {
        log::info!("The service holds the device's secrets; this profile's copies are removed");
    }
    Config::set_holder_public_key(public_key);
    true
}

/// The device's public key: this process's own when it holds the key, else
/// the holder's, asked over IPC when this process has not learned it yet.
/// Empty when no holder answers.
pub fn device_public_key() -> Vec<u8> {
    if Config::holds_secrets() {
        return Config::get_key_pair().1;
    }
    if let Some(public_key) = Config::get_cached_pk().filter(|key| !key.is_empty()) {
        return public_key;
    }
    let public_key = get_config(IPC_PUBLIC_KEY)
        .ok()
        .flatten()
        .and_then(|public_key| crate::decode64(public_key).ok())
        .unwrap_or_default();
    Config::set_holder_public_key(public_key.clone());
    public_key
}

pub async fn get_config_async(name: &str, ms_timeout: u64) -> ResultType<Option<String>> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::Config((name.to_owned(), None))).await?;
    if let Some(Data::Config((name2, value))) = c.next_timeout(ms_timeout).await? {
        if name == name2 {
            return Ok(value);
        }
    }
    return Ok(None);
}

pub async fn set_config_async(name: &str, value: String) -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send_config(name, value).await?;
    Ok(())
}

/// Saves the device's new ID in what runs. For root's commands that is the
/// service first (ipc/command.rs).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn save_id_async(id: String) -> ResultType<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if USE_USER_MAIN_IPC.with(|use_user_main| use_user_main.get()) {
        return command::hand_over_async(&command::Change::Id(id)).await.map(|_| ());
    }
    set_config_async("id", id).await
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::main(flavor = "current_thread")]
pub async fn save_id(id: String) -> ResultType<()> {
    save_id_async(id).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_data(data: &Data) -> ResultType<()> {
    set_data_async(data).await
}

async fn set_data_async(data: &Data) -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send(data).await?;
    Ok(())
}

/// Passes a device password the console set to the root service, from the
/// root process at the login window, so the service applies it to its own
/// config and a later session host gets it (neo-stk/neodesk#472).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
pub async fn send_device_password_to_service(storage: String, salt: String) -> ResultType<()> {
    let mut conn = connect_service(1000).await?;
    conn.send(&Data::DevicePasswordFromRoot(Box::new((storage, salt))))
        .await?;
    // A send succeeds once the bytes are in the socket, even if the service
    // ends before reading, so wait for its answer to count the try as done.
    match conn.next_timeout(2000).await? {
        Some(Data::DevicePasswordTaken(_)) => Ok(()),
        _ => bail!("the service did not answer the device password"),
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_config(name: &str, value: String) -> ResultType<()> {
    set_config_async(name, value).await
}

pub fn update_temporary_password() -> ResultType<()> {
    set_config("temporary-password", "".to_owned())
}

pub fn is_permanent_password_set() -> bool {
    match get_config("permanent-password-set") {
        Ok(Some(v)) => {
            let v = v.trim();
            return v == "Y";
        }
        Ok(None) => {
            // No response/value (timeout).
        }
        Err(_) => {
            // Connection error.
        }
    }
    log::warn!("Failed to query permanent password state from daemon");
    false
}

pub fn is_permanent_password_preset() -> bool {
    if let Ok(Some(v)) = get_config("permanent-password-is-preset") {
        let v = v.trim();
        return v == "Y";
    }
    false
}

/// Whether 2FA is on, asked from the process that holds the 2FA secret.
/// None without an answer.
pub fn is_2fa_set() -> Option<bool> {
    match get_config(IPC_2FA_SET) {
        Ok(Some(v)) => Some(v.trim() == "Y"),
        _ => None,
    }
}

/// Turns 2FA on with `value` (the secret, as auth_2fa stores it) or off
/// with an empty value, in the process that holds the device's secrets
/// (L442). True once that process took it.
#[tokio::main(flavor = "current_thread")]
pub async fn set_2fa(value: String) -> ResultType<bool> {
    let ms_timeout = 1_000;
    let mut c = connect(ms_timeout, "").await?;
    c.send_config(keys::OPTION_2FA, value).await?;
    if let Some(Data::Config((name, Some(v)))) = c.next_timeout(ms_timeout).await? {
        if name == keys::OPTION_2FA {
            return Ok(v.trim() == "Y");
        }
    }
    Ok(false)
}

pub fn get_fingerprint() -> String {
    get_config("fingerprint")
        .unwrap_or_default()
        .unwrap_or_default()
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_permanent_password_with_ack(v: String) -> ResultType<bool> {
    set_permanent_password_with_ack_async(v).await
}

async fn set_permanent_password_with_ack_async(v: String) -> ResultType<bool> {
    // The daemon ACK/NACK is expected quickly since it applies the config in-process.
    let ms_timeout = 1_000;
    let mut c = connect(ms_timeout, "").await?;
    c.send_config("permanent-password", v).await?;
    if let Some(Data::Config((name2, Some(v)))) = c.next_timeout(ms_timeout).await? {
        if name2 == "permanent-password" {
            // The stored password stays in the daemon (L442)
            return Ok(v.trim() == "Y");
        }
    }
    Ok(false)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn set_unlock_pin(v: String, translate: bool) -> ResultType<()> {
    let v = checked_unlock_pin(v, translate)?;
    Config::set_unlock_pin(&v);
    set_config("unlock-pin", v)
}

/// The unlock PIN as it is stored, or why it can't be one.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn checked_unlock_pin(v: String, translate: bool) -> ResultType<String> {
    let v = v.trim().to_owned();
    let min_len = 4;
    let max_len = crate::ui_interface::max_encrypt_len();
    let len = v.chars().count();
    if !v.is_empty() {
        if len < min_len {
            let err = if translate {
                crate::lang::translate(
                    "Requires at least {".to_string() + &format!("{min_len}") + "} characters",
                )
            } else {
                // Sometimes, translated can't show normally in command line
                format!("Requires at least {} characters", min_len)
            };
            bail!(err);
        }
        if len > max_len {
            let err = if translate {
                crate::lang::translate(
                    "No more than {".to_string() + &format!("{max_len}") + "} characters",
                )
            } else {
                format!("No more than {} characters", max_len)
            };
            bail!(err);
        }
    }
    Ok(v)
}

/// The marker get_trusted_devices returns when the server process can't be
/// asked, so the window shows "couldn't reach the service" instead of an empty
/// list. On an installed system the service owns the trusts and runs as another
/// user, so the window's own config is not the answer (#1298).
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub const TRUSTED_DEVICES_UNREACHABLE: &str = "{\"error\":\"unreachable\"}";

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_trusted_devices() -> String {
    match get_config("trusted-devices") {
        Ok(Some(v)) => v,
        // The server process didn't answer. When installed it runs as another
        // user and owns the trusts, so the window's own config would be a
        // misleading empty list: tell the window it couldn't ask instead. When
        // not installed the window shares the config, so its own list stands.
        _ => {
            if crate::platform::is_installed() {
                TRUSTED_DEVICES_UNREACHABLE.to_string()
            } else {
                Config::get_trusted_devices_json()
            }
        }
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn remove_trusted_devices(hwids: Vec<Bytes>) {
    Config::remove_trusted_devices(&hwids);
    allow_err!(set_data(&Data::RemoveTrustedDevices(hwids)));
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn clear_trusted_devices() {
    Config::clear_trusted_devices();
    allow_err!(set_data(&Data::ClearTrustedDevices));
}

pub fn get_id() -> String {
    // An empty id may come from a process that took over the main IPC with a
    // config scope that has no id yet (e.g. a user GUI that became the server
    // while the installed service was restarting). Treat it as no answer,
    // otherwise the empty id is adopted below and wipes the local one.
    if let Ok(Some(v)) = get_config("id") {
        if !v.is_empty() {
            // update salt also, so that next time reinstallation not causing first-time auto-login failure
            if let Ok(Some(v2)) = get_config("salt") {
                Config::set_salt(&v2);
            }
            if v != Config::get_id() {
                Config::set_key_confirmed(false);
                Config::set_id(&v);
            }
            return v;
        }
    }
    Config::get_id()
}

pub async fn get_rendezvous_server(ms_timeout: u64) -> (String, Vec<String>) {
    if let Ok(Some(v)) = get_config_async("rendezvous_server", ms_timeout).await {
        let mut urls = v.split(",");
        let a = urls.next().unwrap_or_default().to_owned();
        let b: Vec<String> = urls.map(|x| x.to_owned()).collect();
        (a, b)
    } else {
        (
            Config::get_rendezvous_server(),
            Config::get_rendezvous_servers(),
        )
    }
}

async fn get_options_(ms_timeout: u64) -> ResultType<HashMap<String, String>> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::Options(None)).await?;
    if let Some(Data::Options(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_options_from_other_process(value.clone());
        Ok(value)
    } else {
        Ok(Config::get_options())
    }
}

pub async fn get_options_async() -> HashMap<String, String> {
    get_options_(1000).await.unwrap_or(Config::get_options())
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_options() -> HashMap<String, String> {
    get_options_async().await
}

pub async fn get_option_async(key: &str) -> String {
    if let Some(v) = get_options_async().await.get(key) {
        v.clone()
    } else {
        "".to_owned()
    }
}

pub fn set_option(key: &str, value: &str) {
    let mut options = get_options();
    if value.is_empty() {
        options.remove(key);
    } else {
        options.insert(key.to_owned(), value.to_owned());
    }
    set_options(options).ok();
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_options(value: HashMap<String, String>) -> ResultType<()> {
    let _nat = CheckTestNatType::new();
    if let Ok(mut c) = connect(1000, "").await {
        c.send(&Data::Options(Some(value.clone()))).await?;
        // do not put below before connect, because we need to check should_exit
        c.next_timeout(1000).await.ok();
    }
    let mut value = value;
    crate::server_rights::take_set_key(&mut value);
    Config::set_options_from_other_process(value);
    Ok(())
}

#[inline]
async fn get_nat_type_(ms_timeout: u64) -> ResultType<i32> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::NatType(None)).await?;
    if let Some(Data::NatType(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_nat_type(value);
        Ok(value)
    } else {
        Ok(Config::get_nat_type())
    }
}

pub async fn get_nat_type(ms_timeout: u64) -> i32 {
    get_nat_type_(ms_timeout)
        .await
        .unwrap_or(Config::get_nat_type())
}

pub async fn get_rendezvous_servers(ms_timeout: u64) -> Vec<String> {
    if let Ok(Some(v)) = get_config_async("rendezvous_servers", ms_timeout).await {
        return v.split(',').map(|x| x.to_owned()).collect();
    }
    return Config::get_rendezvous_servers();
}

#[inline]
async fn get_socks_(ms_timeout: u64) -> ResultType<Option<config::Socks5Server>> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::Socks(None)).await?;
    if let Some(Data::Socks(value)) = c.next_timeout(ms_timeout).await? {
        Config::set_socks(value.clone());
        Ok(value)
    } else {
        Ok(Config::get_socks())
    }
}

pub async fn get_socks_async(ms_timeout: u64) -> Option<config::Socks5Server> {
    get_socks_(ms_timeout).await.unwrap_or(Config::get_socks())
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_socks() -> Option<config::Socks5Server> {
    get_socks_async(1_000).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_socks(value: config::Socks5Server) -> ResultType<()> {
    let _nat = CheckTestNatType::new();
    Config::set_socks(if value.proxy.is_empty() {
        None
    } else {
        Some(value.clone())
    });
    connect(1_000, "")
        .await?
        .send(&Data::Socks(Some(value)))
        .await?;
    Ok(())
}

async fn get_socks_ws_(ms_timeout: u64) -> ResultType<(Option<config::Socks5Server>, String)> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::SocksWs(None)).await?;
    if let Some(Data::SocksWs(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_socks(value.0.clone());
        Config::set_option(OPTION_ALLOW_WEBSOCKET.to_string(), value.1.clone());
        Ok(*value)
    } else {
        Ok((
            Config::get_socks(),
            Config::get_option(OPTION_ALLOW_WEBSOCKET),
        ))
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_socks_ws() -> (Option<config::Socks5Server>, String) {
    get_socks_ws_(1_000).await.unwrap_or((
        Config::get_socks(),
        Config::get_option(OPTION_ALLOW_WEBSOCKET),
    ))
}

pub fn get_proxy_status() -> bool {
    Config::get_socks().is_some()
}
#[tokio::main(flavor = "current_thread")]
pub async fn test_rendezvous_server() -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send(&Data::TestRendezvousServer).await?;
    Ok(())
}

/// The server's click time for a check of a local click in a window of
/// this app (the quick support Allow): when a remote key or click last
/// reached this computer, or now while one is typed.
#[tokio::main(flavor = "current_thread")]
pub async fn get_remote_click_time() -> ResultType<i64> {
    let mut c = connect(1000, "").await?;
    c.send(&Data::ClickTime(0)).await?;
    match c.next_timeout(1000).await? {
        Some(Data::ClickTime(t)) => Ok(t),
        _ => bail!("the server did not say its click time"),
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn notify_deployed() -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send(&Data::Deployed).await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn send_url_scheme(url: String) -> ResultType<()> {
    let mut conn = connect(1_000, "_url").await?;
    conn.send(&Data::UrlLink(url)).await?;
    // The listener looks at this process when it accepts, so it has to run
    // until then; a listener that refuses it closes without an answer
    match conn.next_timeout(1_000).await? {
        Some(Data::UrlLink(_)) => Ok(()),
        _ => bail!("The running app didn't take the link"),
    }
}

// Emit `close` events to ipc.
pub fn close_all_instances() -> ResultType<bool> {
    match crate::ipc::send_url_scheme(IPC_ACTION_CLOSE.to_owned()) {
        Ok(_) => Ok(true),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
pub async fn connect_to_user_session(usid: Option<u32>) -> ResultType<()> {
    let mut stream = crate::ipc::connect_service(1000).await?;
    timeout(1000, stream.send(&crate::ipc::Data::UserSid(usid))).await??;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn notify_server_to_check_hwcodec() -> ResultType<()> {
    connect(1_000, "").await?.send(&&Data::CheckHwcodec).await?;
    Ok(())
}

#[cfg(target_os = "windows")]
pub async fn get_port_forward_session_count(ms_timeout: u64) -> ResultType<usize> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::PortForwardSessionCount(None)).await?;
    if let Some(Data::PortForwardSessionCount(Some(count))) = c.next_timeout(ms_timeout).await? {
        return Ok(count);
    }
    bail!("Failed to get port forward session count");
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::main(flavor = "current_thread")]
pub async fn get_hwcodec_config_from_server() -> ResultType<()> {
    if !scrap::codec::enable_hwcodec_option() || scrap::hwcodec::HwCodecConfig::already_set() {
        return Ok(());
    }
    let mut c = connect(50, "").await?;
    c.send(&Data::HwCodecConfig(None)).await?;
    if let Some(Data::HwCodecConfig(v)) = c.next_timeout(50).await? {
        match v {
            Some(v) => {
                scrap::hwcodec::HwCodecConfig::set(v);
                return Ok(());
            }
            None => {
                bail!("hwcodec config is none");
            }
        }
    }
    bail!("failed to get hwcodec config");
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn client_get_hwcodec_config_thread(wait_sec: u64) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !crate::platform::is_installed()
        || !scrap::codec::enable_hwcodec_option()
        || scrap::hwcodec::HwCodecConfig::already_set()
    {
        return;
    }
    ONCE.call_once(move || {
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let mut intervals: Vec<u64> = vec![wait_sec, 3, 3, 6, 9];
            for i in intervals.drain(..) {
                if i > 0 {
                    std::thread::sleep(std::time::Duration::from_secs(i));
                }
                if get_hwcodec_config_from_server().is_ok() {
                    break;
                }
            }
        });
    });
}

#[cfg(feature = "hwcodec")]
#[tokio::main(flavor = "current_thread")]
pub async fn hwcodec_process() {
    let s = scrap::hwcodec::check_available_hwcodec();
    for _ in 0..5 {
        match crate::ipc::connect(1000, "").await {
            Ok(mut conn) => {
                match conn
                    .send(&crate::ipc::Data::HwCodecConfig(Some(s.clone())))
                    .await
                {
                    Ok(()) => {
                        log::info!("send ok");
                        break;
                    }
                    Err(e) => {
                        log::error!("send failed: {e:?}");
                    }
                }
            }
            Err(e) => {
                log::error!("connect failed: {e:?}");
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_wayland_screencast_restore_token(key: String) -> ResultType<String> {
    let v = handle_wayland_screencast_restore_token(key, "get".to_owned()).await?;
    Ok(v.unwrap_or_default())
}

#[tokio::main(flavor = "current_thread")]
pub async fn clear_wayland_screencast_restore_token(key: String) -> ResultType<bool> {
    if let Some(v) = handle_wayland_screencast_restore_token(key, "clear".to_owned()).await? {
        return Ok(v.is_empty());
    }
    return Ok(false);
}

#[cfg(all(
    feature = "flutter",
    not(any(target_os = "android", target_os = "ios"))
))]
#[tokio::main(flavor = "current_thread")]
pub async fn update_controlling_session_count(count: usize) -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send(&Data::ControllingSessionCount(count)).await?;
    Ok(())
}

/// The session host asks the root service about its kept audit records.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::main(flavor = "current_thread")]
pub async fn ask_for_kept_audit_records(
    ask: crate::server::kept_records::Ask,
) -> ResultType<crate::server::kept_records::Answer> {
    let mut service = connect_service(1_000).await?;
    service.send(&Data::KeepAuditRecords(ask)).await?;
    match service.next_timeout(5_000).await? {
        Some(Data::KeptAuditRecords(answer)) => Ok(answer),
        _ => bail!("the service did not answer"),
    }
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub async fn get_terminal_session_count() -> ResultType<usize> {
    ask_server_process("terminal session count", &Data::TerminalSessionCount(0), |answer| {
        match answer {
            Data::TerminalSessionCount(count) => Some(*count),
            _ => None,
        }
    })
    .await
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub async fn get_audit_records_at_risk() -> ResultType<usize> {
    ask_server_process(
        "audit records at risk",
        &Data::AuditRecordsAtRisk(None),
        |answer| match answer {
            Data::AuditRecordsAtRisk(count) => *count,
            _ => None,
        },
    )
    .await
}

/// The root service asks its `--server` for a number, `what` for the errors.
#[cfg(target_os = "linux")]
async fn ask_server_process(
    what: &str,
    request: &Data,
    count: impl Fn(&Data) -> Option<usize>,
) -> ResultType<usize> {
    let timeout_ms = 1_000;
    let effective_uid = unsafe { hbb_common::libc::geteuid() as u32 };
    let candidate_uids = terminal_count_candidate_uids(effective_uid);
    let mut last_err: Option<anyhow::Error> = None;
    for candidate_uid in candidate_uids {
        let socket_path = own_ipc_names(Config::ipc_path_for_uid(candidate_uid, ""));
        let connect_result = timeout(timeout_ms, Endpoint::connect(&socket_path))
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "Timeout connecting to its ipc at {}: {}",
                    socket_path,
                    err
                )
            });
        let connection = match connect_result {
            Ok(Ok(connection)) => connection,
            Ok(Err(err)) => {
                last_err = Some(anyhow::anyhow!(
                    "Failed to connect to its ipc at {}: {}",
                    socket_path,
                    err
                ));
                continue;
            }
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        let mut ipc_conn = ConnectionTmpl::new(connection);
        if let Err(err) = ipc_conn.send(request).await {
            last_err = Some(anyhow::anyhow!(
                "Failed to request {what} via ipc at {}: {}",
                socket_path,
                err
            ));
            continue;
        }
        match ipc_conn.next_timeout(timeout_ms).await {
            Ok(Some(answer)) if count(&answer).is_some() => {
                return Ok(count(&answer).unwrap_or_default());
            }
            Ok(None) => {
                last_err = Some(anyhow::anyhow!(
                    "Invalid response when requesting {what} via ipc at {}",
                    socket_path
                ));
            }
            Ok(other) => {
                last_err = Some(anyhow::anyhow!(
                    "Unexpected response when requesting {what} via ipc at {}: {:?}",
                    socket_path,
                    other.map(|v| std::mem::discriminant(&v))
                ));
            }
            Err(err) => {
                last_err = Some(anyhow::anyhow!(
                    "Failed to read {what} via ipc at {}: {}",
                    socket_path,
                    err
                ));
            }
        }
    }
    if let Some(err) = last_err {
        Err(err.into())
    } else {
        Ok(0)
    }
}

async fn handle_wayland_screencast_restore_token(
    key: String,
    value: String,
) -> ResultType<Option<String>> {
    let ms_timeout = 1_000;
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::WaylandScreencastRestoreToken((key, value)))
        .await?;
    if let Some(Data::WaylandScreencastRestoreToken((_key, v))) = c.next_timeout(ms_timeout).await?
    {
        return Ok(Some(v));
    }
    return Ok(None);
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_install_option(k: String, v: String) -> ResultType<()> {
    if let Ok(mut c) = connect(1000, "").await {
        c.send(&&Data::InstallOption(Some((k, v)))).await?;
        // do not put below before connect, because we need to check should_exit
        c.next_timeout(1000).await.ok();
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    /// A client of an installed main socket sends nothing until the
    /// listener answered, which it does only after admitting the client.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn main_clients_wait_until_the_listener_admits_them() {
        let (client, listener) = tokio::net::UnixStream::pair().unwrap();
        let mut listener = ConnectionTmpl::new(listener);
        let client = tokio::spawn(async move {
            let mut client = ConnectionTmpl::new(client);
            client.wait_for_main_admission(1_000).await?;
            client.send(&Data::Close).await
        });
        assert!(matches!(
            listener.next_timeout(1_000).await.unwrap(),
            Some(Data::OnlineStatus(None))
        ));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!client.is_finished(), "the client went on without an answer");
        listener
            .send(&Data::OnlineStatus(Some((0, false))))
            .await
            .unwrap();
        assert!(matches!(
            listener.next_timeout(1_000).await.unwrap(),
            Some(Data::Close)
        ));
        client.await.unwrap().unwrap();
    }

    /// A listener that refuses the client closes the connection: the client
    /// hears an error instead of sending into nothing.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_refused_main_client_hears_an_error() {
        let (client, listener) = tokio::net::UnixStream::pair().unwrap();
        drop(listener);
        let mut client = ConnectionTmpl::new(client);
        assert!(client.wait_for_main_admission(1_000).await.is_err());
    }

    /// The root service's sockets (here a uinput one): a process that is not
    /// root listening at their name gets nothing from the person's server.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn service_sockets_refuse_a_listener_that_is_not_root() {
        if unsafe { hbb_common::libc::geteuid() } == 0 {
            // As root the listener is root: nothing to refuse
            return;
        }
        let postfix = format!("_uinput_nd_test_{}", std::process::id());
        assert!(config::is_service_ipc_postfix(&postfix));
        let path = ipc_path(&postfix);
        if let Some(dir) = std::path::Path::new(&path).parent() {
            std::fs::create_dir_all(dir).ok();
        }
        std::fs::remove_file(&path).ok();
        let Ok(_listener) = Endpoint::new(path.clone()).incoming() else {
            // Another account owns the folder of the service's sockets here
            eprintln!("skipped: no listener at {path}");
            return;
        };
        let refused = connect(1_000, &postfix).await;
        std::fs::remove_file(&path).ok();
        assert!(
            refused.is_err(),
            "connected to a listener that is not root at {path}"
        );
    }

    /// neodeskapp/neodesk#1017: a session's config sync, the window's
    /// options and the whole config of an unlocked process can neither
    /// change, drop nor add the server's unattended access decision.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_config_sync_cannot_write_the_servers_unattended_decision() {
        let key = crate::onboard::unattended_off::OPTION.to_owned();
        let current: HashMap<String, String> = [(key.clone(), "off".to_owned())].into();
        let mut opened: HashMap<String, String> =
            [(key.clone(), "on".to_owned()), ("other".to_owned(), "x".to_owned())].into();
        keep_service_owned(&mut opened, &current);
        assert_eq!(opened.get(&key).map(String::as_str), Some("off"));
        assert_eq!(opened.get("other").map(String::as_str), Some("x"));
        let mut dropped: HashMap<String, String> = HashMap::new();
        keep_service_owned(&mut dropped, &current);
        assert_eq!(dropped.get(&key).map(String::as_str), Some("off"));
        let mut added: HashMap<String, String> = [(key.clone(), "off".to_owned())].into();
        keep_service_owned(&mut added, &HashMap::new());
        assert_eq!(added.get(&key), None);
        // The minimum key exchange version the same way
        let kx: HashMap<String, String> = [(crate::kx_minimum::OPTION.to_owned(), "1".to_owned())].into();
        let mut lowered: HashMap<String, String> = [(crate::kx_minimum::OPTION.to_owned(), "0".to_owned())].into();
        keep_service_owned(&mut lowered, &kx);
        assert_eq!(lowered.get(crate::kx_minimum::OPTION).map(String::as_str), Some("1"));
    }

    #[test]
    fn the_service_pipes_of_an_installed_client_get_protected_names() {
        assert_eq!(
            protected_pipe_path(r"\\.\pipe\neodesk\query"),
            r"\\.\pipe\ProtectedPrefix\Administrators\neodesk\query"
        );
        assert_eq!(
            protected_pipe_path(r"\\.\pipe\neodesk\query_service"),
            r"\\.\pipe\ProtectedPrefix\Administrators\neodesk\query_service"
        );
    }

    /// A NeoDesk installed and running on the computer that runs the tests
    /// listens on the real names; the tests' IPC calls don't reach it
    /// (neodeskapp/neodesk#440).
    #[tokio::test]
    async fn the_tests_do_not_reach_a_running_neodesk() {
        let postfix = format!("_nd_test_{}", std::process::id());
        let installed = Config::ipc_path(&postfix);
        #[cfg(not(windows))]
        if let Some(dir) = std::path::Path::new(&installed).parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let listener = Endpoint::new(installed.clone())
            .incoming()
            .expect("a listener on the installed name");
        // The listener answers a call on its name.
        assert!(connect_with_path(1000, &installed).await.is_ok());
        assert_ne!(ipc_path(&postfix), installed);
        assert!(
            connect(1000, &postfix).await.is_err(),
            "a test reached the NeoDesk listening on {installed}"
        );
        drop(listener);
        #[cfg(not(windows))]
        std::fs::remove_file(&installed).ok();
    }

    #[test]
    fn verify_ffi_enum_data_size() {
        println!("{}", std::mem::size_of::<Data>());
        assert!(std::mem::size_of::<Data>() <= 120);
    }

    #[test]
    fn a_boxed_login_keeps_its_wire_form() {
        // What a process from before the box sends: the fields as one map
        let old = r#"{"t":"Login","c":{"id":7,"is_file_transfer":false,"is_view_camera":false,"is_terminal":false,"peer_id":"123456789","name":"Ana","avatar":"","authorized":true,"port_forward":"","keyboard":true,"clipboard":true,"audio":true,"file":true,"file_transfer_enabled":true,"restart":true,"recording":false,"block_input":false,"privacy_mode":false,"from_switch":false}}"#;
        let Data::Login(login) = serde_json::from_str::<Data>(old).unwrap() else {
            panic!("not a login");
        };
        assert_eq!((login.id, login.name.as_str(), login.vouched), (7, "Ana", false));
        let sent: serde_json::Value = serde_json::to_value(Data::Login(login)).unwrap();
        assert_eq!(sent["t"], "Login");
        assert_eq!(sent["c"]["peer_id"], "123456789");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_service_ipc_path_is_shared_across_uids() {
        assert_eq!(
            Config::ipc_path_for_uid(0, crate::POSTFIX_SERVICE),
            Config::ipc_path_for_uid(501, crate::POSTFIX_SERVICE)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_ipc_path_differs_by_uid_for_cm() {
        let effective_uid = unsafe { hbb_common::libc::geteuid() as u32 };
        let other_uid = effective_uid.saturating_add(1);
        let postfix = "_cm";

        // Default connect path targets the current effective uid.
        assert_eq!(
            Config::ipc_path(postfix),
            Config::ipc_path_for_uid(effective_uid, postfix)
        );
        // A different uid yields a different socket path - this is the root cause of the
        // cross-user regression when root spawns a user process but still connects as uid 0.
        assert_ne!(
            Config::ipc_path(postfix),
            Config::ipc_path_for_uid(other_uid, postfix)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_uses_active_uid_when_no_server_found() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[], Some(501), false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_uses_single_server_uid() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[501], None, false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_prefers_active_uid_with_multiple_servers() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[0, 501], Some(501), false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_prefers_root_on_wayland_login_screen() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[0, 501], Some(501), true).unwrap(),
            0
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_fails_when_multiple_servers_are_ambiguous() {
        assert!(select_server_uid_for_user_main_ipc(&[501, 502], None, false).is_err());
    }

    /// The upgrade window: an old root service is still streaming when a new `--server` starts,
    /// and its DrmCursor carries no `hot_measured` at all. Read as `false` the consumer would
    /// discard a hotspot the producer did measure and re-infer one from the bitmap, which moves
    /// the cursor on a rotated display until the old process is replaced. `bool::default()` is
    /// the wrong default here; the right one preserves what the old protocol meant.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    #[test]
    fn a_drm_cursor_without_provenance_keeps_the_hotspot_the_producer_sent() {
        // `Data` is adjacently tagged (`tag = "t", content = "c"`), so this is the real shape on
        // the socket, not a simplified one.
        let legacy =
            r#"{"t":"DrmCursor","c":{"id":7,"width":24,"height":24,"hotx":12,"hoty":11}}"#;
        let msg: Data = serde_json::from_str(legacy).expect("legacy DrmCursor must deserialize");
        match msg {
            Data::DrmCursor {
                hotx,
                hoty,
                hot_measured,
                ..
            } => {
                assert_eq!((hotx, hoty), (12, 11));
                assert!(
                    hot_measured,
                    "a message with no provenance field must be treated as the old protocol did, \
                     i.e. use the hotspot as sent, not re-infer it"
                );
            }
            other => panic!("expected DrmCursor, got {other:?}"),
        }

        // And a NEW producer that really wants re-inference says so, which serializes: the
        // default must not swallow an explicit false.
        let modern = r#"{"t":"DrmCursor","c":{"id":7,"width":24,"height":24,"hotx":0,"hoty":0,"hot_measured":false}}"#;
        match serde_json::from_str::<Data>(modern).expect("modern DrmCursor must deserialize") {
            Data::DrmCursor { hot_measured, .. } => assert!(!hot_measured),
            other => panic!("expected DrmCursor, got {other:?}"),
        }
    }

    /// A frame from a producer that predates the plane rotation reads as `None`, in the cpu frame
    /// header and in the dma-buf descriptor: the root service and the `--server` are upgraded
    /// separately, and `None` keeps the previous rule.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    #[test]
    fn a_frame_without_a_plane_rotation_reads_as_none() {
        let legacy = r#"{"t":"DrmFrame","c":{"width":8,"height":8}}"#;
        match serde_json::from_str::<Data>(legacy).expect("legacy DrmFrame must deserialize") {
            Data::DrmFrame { plane_rotation, .. } => assert_eq!(plane_rotation, None),
            other => panic!("expected DrmFrame, got {other:?}"),
        }
        let modern = r#"{"t":"DrmFrame","c":{"width":8,"height":8,"plane_rotation":4}}"#;
        match serde_json::from_str::<Data>(modern).expect("modern DrmFrame must deserialize") {
            Data::DrmFrame { plane_rotation, .. } => assert_eq!(plane_rotation, Some(4)),
            other => panic!("expected DrmFrame, got {other:?}"),
        }
        let desc = DmabufDesc {
            buffer_id: 0,
            width: 4,
            height: 4,
            format: 0,
            modifier: 0,
            fb_id: 0,
            num_planes: 1,
            offsets: [0; 4],
            pitches: [16, 0, 0, 0],
            hdr_eotf: 0,
            hdr_max_nits: 0,
            has_fd: false,
            plane_rotation: Some(4),
            cursor_pos: None,
            packet: Box::default(),
        };
        let mut value = serde_json::to_value(&desc).unwrap();
        assert!(value.as_object_mut().unwrap().remove("plane_rotation").is_some());
        let legacy: DmabufDesc =
            serde_json::from_value(value).expect("legacy DmabufDesc must deserialize");
        assert_eq!(legacy.plane_rotation, None);
        assert!(legacy.packet.is_empty());
    }

    /// A frame header from a producer that predates the cursor plane position reads as `None`;
    /// a producer that sends one is read back exactly. A pin, not a gate: the consumer only ever
    /// measures against `Some`.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    #[test]
    fn a_drm_frame_without_a_cursor_position_reads_as_none() {
        let legacy = r#"{"t":"DrmFrame","c":{"width":8,"height":8}}"#;
        match serde_json::from_str::<Data>(legacy).expect("legacy DrmFrame must deserialize") {
            Data::DrmFrame {
                width,
                height,
                cursor_pos,
                ..
            } => {
                assert_eq!((width, height), (8, 8));
                assert_eq!(cursor_pos, None);
            }
            other => panic!("expected DrmFrame, got {other:?}"),
        }
        let modern = r#"{"t":"DrmFrame","c":{"width":8,"height":8,"cursor_pos":[3,4]}}"#;
        match serde_json::from_str::<Data>(modern).expect("modern DrmFrame must deserialize") {
            Data::DrmFrame { cursor_pos, .. } => assert_eq!(cursor_pos, Some((3, 4))),
            other => panic!("expected DrmFrame, got {other:?}"),
        }
    }
}

/// Tests of how the device's secrets (the key pair, the stored permanent
/// password, the 2FA secret) stay in the process that holds them (L442).
/// They change this process's config and key state, so they take
/// [`DEVICE_KEY_TEST_LOCK`]. No test prints a secret.
#[cfg(test)]
pub(crate) mod device_key_tests {
    use super::*;
    use std::time::Duration;

    pub(crate) static DEVICE_KEY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Puts this process's config files and config back as they were.
    pub(crate) struct ConfigFilesGuard {
        files: Vec<(std::path::PathBuf, Option<Vec<u8>>)>,
        config: Config,
        config2: Config2,
    }

    impl ConfigFilesGuard {
        pub(crate) fn new() -> Self {
            config::Status::set(HELD_SECRETS, String::new());
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            crate::platform::settings_import::test_new_install(false);
            Self {
                files: [Config::file(), Config2::file()]
                    .into_iter()
                    .map(|path| {
                        let content = std::fs::read(&path).ok();
                        (path, content)
                    })
                    .collect(),
                config: Config::get(),
                config2: Config2::get(),
            }
        }
    }

    impl Drop for ConfigFilesGuard {
        fn drop(&mut self) {
            Config::set(self.config.clone());
            Config2::set(self.config2.clone());
            for (path, content) in &self.files {
                match content {
                    Some(content) => {
                        std::fs::write(path, content).ok();
                    }
                    None => {
                        std::fs::remove_file(path).ok();
                    }
                }
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            crate::platform::settings_import::test_new_install(false);
            // The on-disk fixture was restored and may carry another key.
            Config::set_holds_secrets(true);
            config::Status::set(HELD_SECRETS, String::new());
        }
    }

    /// The forms a secret could take in an IPC answer: serde writes bytes as
    /// a list of numbers; base64 and hex for good measure. The seed half of
    /// a key alone counts too.
    pub(crate) fn reveals(text: &[u8], secret: &[u8]) -> bool {
        let text = String::from_utf8_lossy(text);
        [secret, &secret[..secret.len().min(32)]]
            .iter()
            .any(|part| {
                let numbers = part
                    .iter()
                    .map(|b| b.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                text.contains(&numbers)
                    || text.contains(&crate::encode64(part))
                    || text.contains(&hex::encode(part))
            })
    }

    /// Whether `text` carries the stored permanent password or the 2FA
    /// secret, stored or plain.
    pub(crate) fn reveals_any(text: &[u8], secrets: &TestSecrets) -> bool {
        reveals(text, &secrets.key_pair.0)
            || String::from_utf8_lossy(text).contains(&secrets.password.0)
            || reveals(text, &secrets.two_fa_plain)
            || reveals(text, &stored_2fa_secret(&secrets.two_fa))
    }

    /// The secret bytes inside a 2FA value as auth_2fa stores it (encrypted).
    fn stored_2fa_secret(two_fa: &str) -> Vec<u8> {
        serde_json::from_str::<crate::auth_2fa::TOTPInfo>(two_fa)
            .map(|info| info.secret)
            .unwrap_or_default()
    }

    /// Runs this process's IPC server under `postfix` on a thread of its own.
    pub(crate) fn start_test_listener(postfix: &'static str) {
        std::thread::spawn(move || {
            let _ = start(postfix);
        });
        for _ in 0..50 {
            if ask(postfix, &[]).is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the test IPC server did not start");
    }

    /// Sends each request as raw bytes and collects what came back. A request
    /// the server leaves unanswered is followed by one it always answers, so
    /// silence shows with that answer; the five seconds are for a busy
    /// computer. None when the server cannot be reached.
    #[tokio::main(flavor = "current_thread")]
    pub(crate) async fn ask(postfix: &str, requests: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
        let mut c = connect(5000, postfix).await.ok()?;
        let mut answers = Vec::new();
        for request in requests {
            c.send_raw(request.clone().into()).await.ok()?;
            let always_answered = matches!(answer_of(Some(request)), Some(Data::SyncConfig(_)));
            if !always_answered {
                // Fails when the server closed the connection over the request
                let _ = c.send_raw(self::request(&Data::SyncConfig(None)).into()).await;
            }
            let Ok(Ok(answer)) = timeout(5000, c.next_raw()).await else {
                continue;
            };
            let answer = answer.to_vec();
            if !always_answered {
                if matches!(answer_of(Some(&answer)), Some(Data::SyncConfig(Some(_)))) {
                    continue;
                }
                let _ = timeout(5000, c.next_raw()).await;
            }
            answers.push(answer);
        }
        Some(answers)
    }

    fn request(data: &Data) -> Vec<u8> {
        serde_json::to_vec(data).unwrap()
    }

    fn answer_of(answer: Option<&Vec<u8>>) -> Option<Data> {
        answer.and_then(|answer| serde_json::from_slice::<Data>(answer).ok())
    }

    /// This process's key pair as the holder makes or loads it, once it is
    /// stored.
    pub(crate) fn own_key_pair() -> (Vec<u8>, Vec<u8>) {
        let key_pair = Config::get_key_pair();
        // A key made now is stored by a thread of its own
        for _ in 0..200 {
            if reveals(&key_pair_of_file(), &key_pair.0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        key_pair
    }

    /// A key pair made for the test.
    pub(crate) fn test_key_pair() -> (Vec<u8>, Vec<u8>) {
        let (pk, sk) = hbb_common::sodiumoxide::crypto::sign::gen_keypair();
        (sk.0.to_vec(), pk.0.to_vec())
    }

    /// A 2FA value as auth_2fa stores it, and its secret in plain.
    pub(crate) fn test_2fa() -> (String, Vec<u8>) {
        let secret = hbb_common::sodiumoxide::randombytes::randombytes(20);
        let info = crate::auth_2fa::TOTPInfo {
            name: "123456789".to_owned(),
            secret: secret.clone(),
            digits: 6,
            created_at: 0,
        };
        (info.into_string().unwrap(), secret)
    }

    /// A stored permanent password and its salt as the holder makes them;
    /// this process's own password stays as it was.
    pub(crate) fn test_permanent_password(password: &str) -> (String, String) {
        let own = Config::get_local_permanent_password_storage_and_salt();
        assert!(Config::set_permanent_password(password));
        let made = Config::get_local_permanent_password_storage_and_salt();
        if own.0.is_empty() {
            Config::set_permanent_password("");
        } else {
            Config::set_permanent_password_storage_for_sync(&own.0, &own.1).unwrap();
        }
        made
    }

    /// The secrets of one device for a test.
    pub(crate) struct TestSecrets {
        pub(crate) key_pair: (Vec<u8>, Vec<u8>),
        pub(crate) password: (String, String),
        pub(crate) two_fa: String,
        pub(crate) two_fa_plain: Vec<u8>,
    }

    impl TestSecrets {
        pub(crate) fn new(password: &str) -> Self {
            let (two_fa, two_fa_plain) = test_2fa();
            Self {
                key_pair: test_key_pair(),
                password: test_permanent_password(password),
                two_fa,
                two_fa_plain,
            }
        }

        /// Makes these the secrets this process (the service in a test)
        /// holds, all but the key pair, which stays [`own_key_pair`].
        pub(crate) fn hold(mut self) -> Self {
            self.key_pair = own_key_pair();
            Config::set_permanent_password("");
            Config::set_permanent_password_storage_for_sync(&self.password.0, &self.password.1)
                .unwrap();
            Config::set_option(keys::OPTION_2FA.to_owned(), self.two_fa.clone());
            self
        }

        pub(crate) fn handed(&self) -> config::ProfileSecrets {
            let mut options = HashMap::new();
            options.insert(keys::OPTION_2FA.to_owned(), self.two_fa.clone());
            config::ProfileSecrets {
                key_pair: Some(self.key_pair.clone()),
                permanent_password: Some(self.password.clone()),
                options,
                unlock_pin: None,
            }
        }
    }

    /// Writes `key_pair` into this process's config file, the way an older
    /// version left it in the person's profile.
    pub(crate) fn write_key_pair_to_file(key_pair: &(Vec<u8>, Vec<u8>)) {
        let config = hbb_common::config::load_path::<Config>(Config::file());
        let mut value = serde_json::to_value(config).unwrap();
        value["key_pair"] = serde_json::json!([key_pair.0, key_pair.1]);
        let config: Config = serde_json::from_value(value).unwrap();
        hbb_common::config::store_path(Config::file(), config).unwrap();
    }

    /// Writes all of `secrets` into this process's config files, the way an
    /// older version left them in the person's profile.
    pub(crate) fn write_secrets_to_files(secrets: &TestSecrets) {
        let config = hbb_common::config::load_path::<Config>(Config::file());
        let mut value = serde_json::to_value(config).unwrap();
        value["key_pair"] = serde_json::json!([secrets.key_pair.0, secrets.key_pair.1]);
        value["password"] = serde_json::json!(secrets.password.0);
        value["salt"] = serde_json::json!(secrets.password.1);
        let config: Config = serde_json::from_value(value).unwrap();
        hbb_common::config::store_path(Config::file(), config).unwrap();
        // Another test that is storing its options right now can have read the
        // file before this and write it after. From then on a store keeps the
        // secret, so write until it stays.
        for _ in 0..20 {
            let mut config2 = hbb_common::config::load_path::<Config2>(Config2::file());
            config2
                .options
                .insert(keys::OPTION_2FA.to_owned(), secrets.two_fa.clone());
            hbb_common::config::store_path(Config2::file(), config2).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            let stored = hbb_common::config::load_path::<Config2>(Config2::file());
            if stored.options.get(keys::OPTION_2FA) == Some(&secrets.two_fa) {
                break;
            }
        }
    }

    /// The key pair in this process's config file, as JSON.
    pub(crate) fn key_pair_of_file() -> Vec<u8> {
        let config = hbb_common::config::load_path::<Config>(Config::file());
        serde_json::to_vec(&serde_json::to_value(config).unwrap()["key_pair"]).unwrap()
    }

    /// This process's config files, as JSON.
    fn files() -> Vec<u8> {
        let config = hbb_common::config::load_path::<Config>(Config::file());
        let config2 = hbb_common::config::load_path::<Config2>(Config2::file());
        serde_json::to_vec(&(config, config2)).unwrap()
    }

    /// Makes this test process one that does not hold the device's secrets,
    /// the way the window of an installed client runs on Windows, and the
    /// holder again afterwards.
    pub(crate) struct NotSecretsHolder;

    impl NotSecretsHolder {
        pub(crate) fn new() -> Self {
            Config::set_holds_secrets(false);
            Self
        }
    }

    impl Drop for NotSecretsHolder {
        fn drop(&mut self) {
            Config::set_holds_secrets(true);
        }
    }

    /// For every test that reads or changes the device key.
    pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
        DEVICE_KEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// The session host hands the root service its device token and waits
    /// for the answer, so the connection is still open while the service
    /// checks who sent it. A Mac names the process of a closed connection's
    /// peer no more, and the service turned every token away
    /// (neodeskapp/neodesk#837).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_root_service_answers_the_device_token_it_takes() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let postfix = ipc_lock::TEST_SESSION_HOST_POSTFIX;
        let api = "https://desk.example.com:21443";
        Config::set_option("api-server".to_owned(), api.to_owned());
        Config::set_id("123456789");
        crate::hbbs_http::enrollment::clear_token();
        start_test_listener(postfix);
        let offer = |device_id: &str, registered: bool| {
            request(&Data::ResourcePolicyToken(ResourcePolicyToken {
                api: api.to_owned(),
                device_id: device_id.to_owned(),
                token: "device-token".to_owned(),
                recheck: false,
                registered,
            }))
        };

        let answers =
            ask(postfix, &[offer("123456789", false)]).expect("the test IPC server answers");
        assert!(
            matches!(
                answer_of(answers.first()),
                Some(Data::ResourcePolicyTokenTaken(true))
            ),
            "the root service didn't answer the token it takes"
        );
        assert_eq!(
            crate::hbbs_http::enrollment::StoredToken::load().usable_for("123456789", api),
            Some("device-token")
        );
        // A token of another ID: the service says it doesn't take it
        crate::hbbs_http::attestation::forget_registration();
        let answers =
            ask(postfix, &[offer("987654321", true)]).expect("the test IPC server answers");
        assert!(matches!(
            answer_of(answers.first()),
            Some(Data::ResourcePolicyTokenTaken(false))
        ));
        assert!(!crate::hbbs_http::attestation::polls_soon());
        // With the right one it hears of a new registration
        let answers =
            ask(postfix, &[offer("123456789", true)]).expect("the test IPC server answers");
        assert!(matches!(
            answer_of(answers.first()),
            Some(Data::ResourcePolicyTokenTaken(true))
        ));
        assert!(crate::hbbs_http::attestation::polls_soon());
        crate::hbbs_http::enrollment::clear_token();
    }

    // A console password the login-window root process applied reaches the
    // service through the real handler, and only from a root peer, so a later
    // session host gets it and a person's process can't set it (#472).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_takes_a_device_password_only_from_a_root_peer() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        // A key pair, so the service has a config to hand to a session host.
        let _ = Config::get_key_pair();
        let password = |pw: &str| {
            assert!(Config::set_permanent_password(pw));
            Config::get_local_permanent_password_storage_and_salt()
        };
        let msg = |p: &(String, String)| {
            request(&Data::DevicePasswordFromRoot(Box::new((p.0.clone(), p.1.clone()))))
        };

        // The console's new password, and the one the service holds now. The
        // stored form is encrypted with a nonce, so compare against the current
        // value, not a re-made one.
        let new = password("console-new-password");
        let before = password("service-old-password");
        assert_ne!(before, new);

        // From a person's process (a session host), the service refuses it and
        // answers so, and the password it holds doesn't change.
        start_test_listener(ipc_lock::TEST_SESSION_HOST_POSTFIX);
        let refused = ask(ipc_lock::TEST_SESSION_HOST_POSTFIX, &[msg(&new)])
            .expect("the test IPC server answers");
        assert!(matches!(
            answer_of(refused.first()),
            Some(Data::DevicePasswordTaken(false))
        ));
        assert_eq!(
            Config::get_local_permanent_password_storage_and_salt(),
            before,
            "a person's process can't set the device password"
        );

        // From the root process the service takes it, answers so, and hands it
        // to the next session host through SyncServiceConfig.
        start_test_listener(ipc_lock::TEST_ROOT_POSTFIX);
        let taken =
            ask(ipc_lock::TEST_ROOT_POSTFIX, &[msg(&new)]).expect("the test IPC server answers");
        assert!(matches!(
            answer_of(taken.first()),
            Some(Data::DevicePasswordTaken(true))
        ));
        assert_eq!(
            Config::get_local_permanent_password_storage_and_salt(),
            new,
            "the service applied the root process's password"
        );
        let answers = ask(
            ipc_lock::TEST_SESSION_HOST_POSTFIX,
            &[request(&Data::SyncServiceConfig(None))],
        )
        .expect("the test IPC server answers");
        assert!(
            matches!(answer_of(answers.first()), Some(Data::SyncServiceConfig(Some(_)))),
            "the service hands the password to a session host"
        );
    }

    // The four trusted-device cases through the real service handler
    // (handle_service_sync as a session host), where the first version failed
    // with green unit tests (neo-stk/neodesk#1298).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_handler_keeps_its_own_trusts_and_the_floor_follows_a_password() {
        use hbb_common::config::TrustedDevice;
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let postfix = ipc_lock::TEST_SESSION_HOST_POSTFIX;
        start_test_listener(postfix);
        let dev = |k: u8, id: &str, time: i64| TrustedDevice {
            key: hbb_common::bytes::Bytes::from(vec![k; 32]),
            time,
            id: id.into(),
            name: "x".into(),
            platform: "linux".into(),
        };
        let key = |k: u8| hbb_common::bytes::Bytes::from(vec![k; 32]);
        let present = |k: u8, id: &str| Config::trusted_device_key_match(id, &[k; 32]).is_some();
        let sync = |config: Config, config2: Config2| -> Option<Data> {
            let answers = ask(
                postfix,
                &[request(&Data::SyncConfig(Some(Box::new((config, config2)))))],
            )
            .expect("the test IPC server answers");
            answer_of(answers.first())
        };
        let now = hbb_common::get_time();

        // Cases 1 and 2: the service keeps its own trust A when a session's
        // sync carries a different list B, and never takes B. Its answer carries
        // no config, so the person's own list is not overwritten either.
        Config2::set(Config2::default());
        Config::add_trusted_device(dev(2, "b", now));
        let session_with_b = Config2::get();
        Config::remove_trusted_devices(&vec![key(2)]);
        Config::add_trusted_device(dev(1, "a", now));
        assert!(present(1, "a") && !present(2, "b"));
        let answer = sync(Config::get(), session_with_b);
        assert!(present(1, "a"), "the service keeps its own trust");
        assert!(!present(2, "b"), "the service never takes the session's list");
        assert!(
            matches!(answer, Some(Data::SyncConfig(None))),
            "the service sends no config back, so the person's own list stands"
        );

        // Case 3: a password from an app without a floor (floor 0) ends the
        // older trust, because the service raises the floor itself.
        Config2::set(Config2::default());
        Config::set_permanent_password("service-password-0");
        std::thread::sleep(Duration::from_millis(6));
        Config::add_trusted_device(dev(1, "a", hbb_common::get_time()));
        let saved = (Config::get(), Config2::get());
        Config::set_permanent_password("older-app-password");
        let older_config = Config::get();
        Config::set(saved.0);
        Config2::set(saved.1);
        assert!(present(1, "a"));
        sync(older_config, Config2::default());
        assert!(
            !present(1, "a"),
            "an older app's password change ends the older trust"
        );

        // Case 4: a password from a newer app brings its own later floor, so a
        // trust given after the change (A, dated after that floor) survives.
        Config2::set(Config2::default());
        Config::set_permanent_password("service-password-1");
        let service = (Config::get(), Config2::get());
        std::thread::sleep(Duration::from_millis(6));
        Config::set_permanent_password("newer-app-password");
        let newer_config = Config::get();
        let newer_config2 = Config2::get();
        std::thread::sleep(Duration::from_millis(6));
        Config::set(service.0);
        Config2::set(service.1);
        Config::add_trusted_device(dev(1, "a", hbb_common::get_time()));
        assert!(present(1, "a"));
        sync(newer_config, newer_config2);
        assert!(
            present(1, "a"),
            "a trust given after a newer app's password change survives"
        );
    }

    // (a) Another process on the service channel (not the session host) can't
    // change the notes of which options the server manages, through the real
    // handler. Fails without the keep on that branch.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_handler_keeps_the_managed_notes_from_another_process() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        // The service manages one option; the device had no own value.
        let mut opts = Config::get_options();
        opts.insert("nd-server-managed".to_owned(), "allow-auto-update".to_owned());
        opts.insert(
            "nd-server-managed-own".to_owned(),
            r#"{"allow-auto-update":""}"#.to_owned(),
        );
        opts.insert("allow-auto-update".to_owned(), "N".to_owned());
        Config::set_options(opts);

        start_test_listener(ipc_lock::TEST_SERVICE_POSTFIX);
        // A process that isn't the session host forges the notes, to hand a
        // locked setting back later as the device's own value.
        let mut config2 = Config2::get();
        config2
            .options
            .insert("nd-server-managed".to_owned(), String::new());
        config2.options.insert(
            "nd-server-managed-own".to_owned(),
            r#"{"allow-auto-update":"Y","allow-headless-auto-update":"Y"}"#.to_owned(),
        );
        ask(
            ipc_lock::TEST_SERVICE_POSTFIX,
            &[request(&Data::SyncConfig(Some(Box::new((Config::get(), config2)))))],
        )
        .expect("the test IPC server answers");

        let after = Config::get_options();
        assert_eq!(
            after.get("nd-server-managed").map(String::as_str),
            Some("allow-auto-update"),
            "the service kept which options it manages"
        );
        assert_eq!(
            after.get("nd-server-managed-own").map(String::as_str),
            Some(r#"{"allow-auto-update":""}"#),
            "the service kept the device's own values"
        );
    }

    // (b) The session host runs the strategy (sync.rs store_strategy_options),
    // so the notes come FROM it; the service must keep what it sends, or a
    // later hand-back can't restore the device's own value (the hand-back
    // itself is covered by sync.rs's tests). Fails if the session-host branch
    // drops the notes.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_takes_the_managed_notes_from_its_session_host() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        // The service starts with no notes and the person's own value.
        let mut opts = Config::get_options();
        opts.remove("nd-server-managed");
        opts.remove("nd-server-managed-own");
        opts.insert("allow-auto-update".to_owned(), "Y".to_owned());
        Config::set_options(opts);

        start_test_listener(ipc_lock::TEST_SESSION_HOST_POSTFIX);
        // The session host synced its config after a strategy began managing
        // the option: the managed value and the notes it wrote, including the
        // device's own value from before.
        let mut config2 = Config2::get();
        config2.options.insert("allow-auto-update".to_owned(), "N".to_owned());
        config2
            .options
            .insert("nd-server-managed".to_owned(), "allow-auto-update".to_owned());
        config2.options.insert(
            "nd-server-managed-own".to_owned(),
            r#"{"allow-auto-update":"Y"}"#.to_owned(),
        );
        ask(
            ipc_lock::TEST_SESSION_HOST_POSTFIX,
            &[request(&Data::SyncConfig(Some(Box::new((Config::get(), config2)))))],
        )
        .expect("the test IPC server answers");

        let after = Config::get_options();
        assert_eq!(
            after.get("nd-server-managed").map(String::as_str),
            Some("allow-auto-update"),
            "the service kept which options the server manages"
        );
        assert_eq!(
            after.get("nd-server-managed-own").map(String::as_str),
            Some(r#"{"allow-auto-update":"Y"}"#),
            "the service kept the device's own value, so a hand-back can restore it"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_keeps_its_secrets_and_answers_a_hand_over_with_its_public_key() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let handed = TestSecrets::new("handed-password");
        let own = TestSecrets::new("own-password").hold();
        start_test_listener("_l442_handover");

        let answers = ask(
            "_l442_handover",
            &[request(&Data::HandOverSecrets(HandOver::Secrets(Box::new(
                handed.handed(),
            ))))],
        )
        .expect("the test IPC server answers");
        let held = match answer_of(answers.first()) {
            Some(Data::HandOverSecrets(HandOver::Held(key))) => key,
            _ => String::new(),
        };
        assert_eq!(
            held,
            crate::encode64(&own.key_pair.1),
            "the service did not answer with its public key"
        );
        assert!(
            Config::get_key_pair().0 == own.key_pair.0,
            "the service took a handed-over key while it had one"
        );
        assert!(
            Config::get_local_permanent_password_storage_and_salt() == own.password,
            "the service took a handed-over password while it had one"
        );
        assert!(
            Config::get_option(keys::OPTION_2FA) == own.two_fa,
            "the service took a handed-over 2FA secret while it had one"
        );
        assert!(reveals(&key_pair_of_file(), &own.key_pair.0));
        for answer in &answers {
            assert!(!reveals_any(answer, &own) && !reveals_any(answer, &handed));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_takes_handed_over_secrets_it_does_not_have() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let own_key = own_key_pair();
        Config::set_permanent_password("");
        Config::set_option(keys::OPTION_2FA.to_owned(), "".to_owned());
        let handed = TestSecrets::new("handed-password");
        start_test_listener("_l442_take");

        let mut broken = handed.handed();
        broken
            .options
            .insert(keys::OPTION_2FA.to_owned(), "not a 2FA secret".to_owned());
        broken.permanent_password = None;
        ask(
            "_l442_take",
            &[request(&Data::HandOverSecrets(HandOver::Secrets(Box::new(broken))))],
        )
        .expect("the test IPC server answers");
        assert!(
            Config::get_option(keys::OPTION_2FA).is_empty(),
            "the service took a 2FA value that is no 2FA secret"
        );

        let answers = ask(
            "_l442_take",
            &[request(&Data::HandOverSecrets(HandOver::Secrets(Box::new(
                handed.handed(),
            ))))],
        )
        .expect("the test IPC server answers");
        assert!(matches!(
            answer_of(answers.first()),
            Some(Data::HandOverSecrets(HandOver::Held(_)))
        ));
        assert!(
            Config::get_local_permanent_password_storage_and_salt() == handed.password,
            "the service did not take the handed-over password"
        );
        assert!(
            Config::get_option(keys::OPTION_2FA) == handed.two_fa,
            "the service did not take the handed-over 2FA secret"
        );
        assert!(
            Config::get_key_pair().0 == own_key.0,
            "the service took a handed-over key while it had one"
        );
    }

    /// What an older profile holds is no administrator's word: the service
    /// that holds the lock takes the password, the 2FA secret and the PIN of
    /// one only from a process with the rights of Unlock, and the copies stay
    /// until then. The root service asks the same once it has a key, and notes
    /// for the home page that some were left where it was newly installed.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_profile_sets_no_locked_secret_without_the_rights_of_unlock() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let own_key = own_key_pair();
        ipc_lock::forget_unlocked();
        Config::set_permanent_password("");
        Config::set_option(keys::OPTION_2FA.to_owned(), "".to_owned());
        Config::set_unlock_pin("");
        let handed = || {
            let mut secrets = TestSecrets::new("handed-password").handed();
            secrets.unlock_pin = Some("2468".to_owned());
            request(&Data::HandOverSecrets(HandOver::Secrets(Box::new(secrets))))
        };
        let held = |postfix: &'static str| {
            start_test_listener(postfix);
            let answers = ask(postfix, &[handed()]).expect("the test IPC server answers");
            match answer_of(answers.first()) {
                Some(Data::HandOverSecrets(HandOver::Held(key))) => key,
                other => panic!("the service answered {other:?}"),
            }
        };
        let public_key = crate::encode64(&own_key.1);
        for (postfix, answer, new, note) in [
            (ipc_lock::TEST_LOCKED_POSTFIX, "", false, ""),
            (ipc_lock::TEST_SESSION_HOST_POSTFIX, public_key.as_str(), false, ""),
            (ipc_lock::TEST_SESSION_HOST_POSTFIX, public_key.as_str(), true, "2fa"),
            (ipc_lock::TEST_ADMIN_SESSION_HOST_POSTFIX, public_key.as_str(), true, "2fa"),
        ] {
            crate::platform::settings_import::test_new_install(new);
            Config::set_option(OPTION_LOCKS_LEFT.to_owned(), "".to_owned());
            assert_eq!(held(postfix), answer, "{postfix}");
            assert_eq!(Config::get_option(OPTION_LOCKS_LEFT), note, "{postfix}: the notice");
            assert!(!Config::has_permanent_password(), "{postfix}: the password");
            assert!(Config::get_option(keys::OPTION_2FA).is_empty(), "{postfix}: the 2FA secret");
            assert!(Config::get_unlock_pin().is_empty(), "{postfix}: the unlock PIN");
        }
        assert!(!after_hand_over(Some(String::new())), "the copies left the profile");

        // The service has its own: the copies are of no use any more
        Config::set_permanent_password("own-password");
        Config::set_option(keys::OPTION_2FA.to_owned(), test_2fa().0);
        Config::set_unlock_pin("1357");
        assert_eq!(held(ipc_lock::TEST_LOCKED_POSTFIX), public_key);
        assert_eq!(Config::get_unlock_pin(), "1357");
        Config::set_unlock_pin("");
    }

    /// A password, a 2FA secret and a PIN that were removed at the service
    /// stay removed: the copy in an older profile doesn't bring them back,
    /// also from an administrator's window, and leaves the profile.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_removed_secret_does_not_come_back_from_a_profile() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let mut handed = TestSecrets::new("handed-password").handed();
        handed.unlock_pin = Some("2468".to_owned());
        let own = TestSecrets::new("own-password").hold();
        Config::set_unlock_pin("1357");
        start_test_listener("_held_and_removed");
        let clear = |name: &str| request(&Data::Config((name.to_owned(), Some(String::new()))));
        let answers = ask(
            "_held_and_removed",
            &[
                clear("permanent-password"),
                clear(keys::OPTION_2FA),
                clear("unlock-pin"),
                request(&Data::HandOverSecrets(HandOver::Secrets(Box::new(handed)))),
            ],
        )
        .expect("the test IPC server answers");
        assert!(
            answers.iter().any(|answer| matches!(
                answer_of(Some(answer)),
                Some(Data::HandOverSecrets(HandOver::Held(key))) if key == crate::encode64(&own.key_pair.1)
            )),
            "the copies stay in the profile"
        );
        assert!(!Config::has_local_permanent_password(), "the password");
        assert!(Config::get_option(keys::OPTION_2FA).is_empty(), "the 2FA secret");
        assert!(Config::get_unlock_pin().is_empty(), "the unlock PIN");
    }

    /// An install takes over the settings of a person without administrator
    /// rights, but not their unlock PIN, also not from their window later.
    #[test]
    fn an_install_leaves_the_pin_of_a_person_without_rights() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        Config::set_option("theme".to_owned(), "dark".to_owned());
        Config::set_unlock_pin("2468");
        leave_imported_pin().unwrap();
        let file = serde_json::to_value(config::load_path::<Config2>(Config2::file())).unwrap();
        assert_eq!((&file["unlock_pin"], &file["options"]["theme"]), (&"".into(), &"dark".into()));

        Config::set_unlock_pin("");
        let pin = || config::ProfileSecrets { unlock_pin: Some("2468".to_owned()), ..Default::default() };
        assert!(!leave_locked_secrets(&mut pin()), "the copy would stay in the profile");
        take_handed_over_secrets(pin());
        assert_eq!(Config::get_unlock_pin(), "");
    }

    #[test]
    fn the_profile_copies_leave_once_the_service_holds_the_secrets() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let legacy = TestSecrets::new("legacy-password");
        // First: a holder of the secrets that stores its config, as other tests
        // do meanwhile, writes over the ones in the files
        let _not_holder = NotSecretsHolder::new();
        write_secrets_to_files(&legacy);

        // No answer (an older service): the copies stay for a later start
        assert!(!after_hand_over(None));
        assert!(
            reveals_any(&files(), &legacy),
            "the copies left the profile before the service held the secrets"
        );
        let found = Config::secrets_in_files().expect("the profile holds copies");
        // Other tests may store more secrets meanwhile, such as an unlock PIN
        let stored = legacy.handed();
        assert!(found.key_pair == stored.key_pair, "not the stored key pair");
        assert!(
            found.permanent_password == stored.permanent_password,
            "not the stored password"
        );
        assert!(
            found.options.get(keys::OPTION_2FA) == Some(&legacy.two_fa),
            "not the stored 2FA secret"
        );

        let (_, service_public) = test_key_pair();
        assert!(after_hand_over(Some(crate::encode64(&service_public))));
        assert!(Config::secrets_in_files().is_none());
        let files = files();
        assert!(
            !reveals_any(&files, &legacy),
            "the profile still holds a secret"
        );
        assert!(
            key_pair_of_file() == br#"[[],[]]"#.to_vec(),
            "the profile still holds a key pair"
        );
        assert!(Config::get_key_pair().0.is_empty());
        assert!(Config::get_key_pair().1 == service_public);
    }

    #[test]
    fn a_window_without_the_device_key_signs_no_pairing_request() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let legacy = test_key_pair();
        let _not_holder = NotSecretsHolder::new();
        write_key_pair_to_file(&legacy);

        let url = "http://127.0.0.1:9/api/pairing/redeem";
        let request = crate::hbbs_http::enrollment::sign_request(
            reqwest::Client::new().post(url),
            "POST",
            url,
            "123456789",
            None,
        )
        .build()
        .unwrap();
        assert!(
            request
                .headers()
                .get(crate::hbbs_http::enrollment::HEADER_SIGNATURE)
                .is_none(),
            "a window without the device key signed a pairing request"
        );
        assert!(crate::hbbs_http::enrollment::public_key_b64()
            .map_or(true, |key| key != crate::encode64(&legacy.1)));
        assert!(reveals(&key_pair_of_file(), &legacy.0));
    }

    // The window of an installed client takes the key proof of a pairing or a
    // join from the service only (L483). pairing_proof asks on the main pipe
    // (postfix "") through connect, which on Windows refuses that pipe when
    // its server is not the service; the request then goes out unsigned.
    #[test]
    fn the_window_takes_a_key_proof_from_the_service_only() {
        assert!(
            refuses_main_ipc_server("", false, false),
            "the window used a main pipe whose server is not the service"
        );
        assert!(!refuses_main_ipc_server("", false, true));
        // A process that holds the device's secrets signs itself when no
        // server process answers
        assert!(!refuses_main_ipc_server("", true, false));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_proves_its_key_for_a_pairing_without_handing_it_out() {
        use crate::hbbs_http::enrollment::{
            proof_payload, HEADER_NONCE, HEADER_SIGNATURE, HEADER_TIMESTAMP,
        };
        use hbb_common::sodiumoxide::crypto::sign;
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let (secret, public) = own_key_pair();
        start_test_listener("_l442_proof");

        // The pairing request and the join (L483)
        for path in [
            crate::hbbs_http::pairing_proof::PATH,
            crate::hbbs_http::pairing_proof::JOIN_PATH,
        ] {
            let answers = ask(
                "_l442_proof",
                &[request(&Data::PairingProof((path.to_owned(), None)))],
            )
            .expect("the test IPC server answers");
            let Some(Data::PairingProof((answered, Some((key, headers))))) =
                answer_of(answers.first())
            else {
                panic!("the service gave no proof for {path}");
            };
            assert_eq!(answered, path);
            assert_eq!(key, crate::encode64(&public));
            let header = |name: &str| {
                headers
                    .iter()
                    .find(|(header, _)| header == name)
                    .map(|(_, value)| value.clone())
                    .unwrap_or_default()
            };
            let payload = proof_payload(
                "POST",
                path,
                &Config::get_id(),
                &key,
                &header(HEADER_TIMESTAMP),
                &header(HEADER_NONCE),
            );
            let signature = crate::decode64(header(HEADER_SIGNATURE)).unwrap_or_default();
            let signature = sign::Signature::from_bytes(&signature).expect("a signature");
            assert!(
                sign::verify_detached(
                    &signature,
                    payload.as_bytes(),
                    &sign::PublicKey::from_slice(&public).unwrap()
                ),
                "the proof for {path} does not verify"
            );
            for answer in &answers {
                assert!(!reveals(answer, &secret));
            }
        }

        // Nothing else
        for path in [
            "/api/onboard/join/",
            "/x/api/onboard/join",
            "/api/devices/register",
            "/api/devices/register/status",
        ] {
            let answers = ask(
                "_l442_proof",
                &[request(&Data::PairingProof((path.to_owned(), None)))],
            )
            .expect("the test IPC server answers");
            assert!(
                matches!(
                    answer_of(answers.first()),
                    Some(Data::PairingProof((_, None)))
                ),
                "the service signed {path} for another process"
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_ipc_never_answers_with_the_device_secrets() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let own = TestSecrets::new("own-password").hold();
        assert_eq!(own.key_pair.0.len(), 64);
        Config::set_key_confirmed(true);
        start_test_listener("_l442_secret");

        let config = |name: &str| request(&Data::Config((name.to_owned(), None)));
        let answers = ask(
            "_l442_secret",
            &[
                br#"{"t":"ConfirmedKey","c":null}"#.to_vec(),
                request(&Data::SyncConfig(None)),
                config("key_pair"),
                config(IPC_PUBLIC_KEY),
                request(&Data::Options(None)),
                config("permanent-password-storage-and-salt"),
                config("permanent-password"),
                config(keys::OPTION_2FA),
                config(IPC_2FA_SET),
                config("permanent-password-set"),
            ],
        )
        .expect("the test IPC server answers");
        assert!(answers.len() >= 5, "too few answers: {}", answers.len());
        for (i, answer) in answers.iter().enumerate() {
            assert!(
                !reveals_any(answer, &own),
                "IPC answer {i} carries one of the device's secrets"
            );
        }
        let says = |name: &str| {
            answers.iter().find_map(|answer| match answer_of(Some(answer)) {
                Some(Data::Config((n, Some(value)))) if n == name => Some(value),
                _ => None,
            })
        };
        assert_eq!(says(IPC_2FA_SET).as_deref(), Some("Y"));
        assert_eq!(says("permanent-password-set").as_deref(), Some("Y"));
    }

    /// None of the ways another process hands the service options or a
    /// whole config plants, replaces or removes the Windows privacy recovery
    /// record, which the service writes back beneath HKLM: the window's
    /// options, the whole config of a process that may change the locked
    /// settings, and a session's config sync to the root service.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn no_ipc_path_writes_the_privacy_recovery_record() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let key = config::keys::OPTION_REG_RECOVERY;
        let own = r#"{"path":"own","key":"Recent"}"#;
        let planted = r#"{"path":"planted","key":"Run"}"#;
        start_test_listener("_rr_main");
        start_test_listener(ipc_lock::TEST_SERVICE_POSTFIX);
        for stored in ["", own] {
            Config::set_option(key.to_owned(), stored.to_owned());
            let mut options = Config::get_options_for_other_process();
            assert!(!options.contains_key(key), "another process got the record");
            options.insert(key.to_owned(), planted.to_owned());
            ask("_rr_main", &[request(&Data::Options(Some(options)))])
                .expect("the test IPC server answers");
            assert_eq!(Config::get_option(key), stored, "the window's options");

            for config2 in [
                {
                    let mut c = Config2::get();
                    c.options.insert(key.to_owned(), planted.to_owned());
                    c
                },
                {
                    let mut c = Config2::get();
                    c.options.remove(key);
                    c
                },
            ] {
                ask("_rr_main", &[request(&Data::SyncConfig(Some(Box::new((Config::get(), config2.clone())))))])
                    .expect("the test IPC server answers");
                assert_eq!(Config::get_option(key), stored, "the whole config of an unlocked process");
                ask(
                    ipc_lock::TEST_SERVICE_POSTFIX,
                    &[request(&Data::SyncConfig(Some(Box::new((Config::get(), config2)))))],
                )
                .expect("the test IPC server answers");
                assert_eq!(Config::get_option(key), stored, "a session's config sync to the root service");
            }
        }
        Config::set_option(key.to_owned(), String::new());
    }

    /// neodeskapp/neodesk#1017: none of the three ways another process
    /// hands the service options or a whole config writes the server's
    /// unattended access decision: the window's options, the whole config
    /// of a process that may change the locked settings, and a session's
    /// config sync to the root service.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn no_ipc_path_writes_the_servers_unattended_decision() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let key = crate::onboard::unattended_off::OPTION;
        Config::set_option(key.to_owned(), "off".to_owned());

        start_test_listener("_ua_main");
        let mut options = Config::get_options_for_other_process();
        options.insert(key.to_owned(), "on".to_owned());
        ask("_ua_main", &[request(&Data::Options(Some(options)))]).expect("the test IPC server answers");
        assert_eq!(Config::get_option(key), "off", "the window's options");

        let mut config2 = Config2::get();
        config2.options.remove(key);
        ask("_ua_main", &[request(&Data::SyncConfig(Some(Box::new((Config::get(), config2)))))])
            .expect("the test IPC server answers");
        assert_eq!(Config::get_option(key), "off", "the whole config of an unlocked process");

        start_test_listener(ipc_lock::TEST_SERVICE_POSTFIX);
        let mut config2 = Config2::get();
        config2.options.insert(key.to_owned(), "on".to_owned());
        ask(
            ipc_lock::TEST_SERVICE_POSTFIX,
            &[request(&Data::SyncConfig(Some(Box::new((Config::get(), config2)))))],
        )
        .expect("the test IPC server answers");
        assert_eq!(Config::get_option(key), "off", "a session's config sync to the root service");
        Config::set_option(key.to_owned(), String::new());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_config_sent_over_the_ipc_does_not_replace_the_device_secrets() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let planted = TestSecrets::new("planted-password");
        let own = TestSecrets::new("own-password").hold();
        start_test_listener("_l442_plant");

        let mut config = serde_json::to_value(Config::get()).unwrap();
        config["key_pair"] = serde_json::json!([planted.key_pair.0, planted.key_pair.1]);
        config["password"] = serde_json::json!(planted.password.0);
        config["salt"] = serde_json::json!(planted.password.1);
        let mut config2 = serde_json::to_value(Config2::get()).unwrap();
        config2["options"][keys::OPTION_2FA] = serde_json::json!(planted.two_fa);
        let sync = serde_json::json!({"t": "SyncConfig", "c": [config, config2]});
        let mut options = Config::get_options_for_other_process();
        let without_2fa = options.clone();
        options.insert(keys::OPTION_2FA.to_owned(), planted.two_fa.clone());
        ask(
            "_l442_plant",
            &[
                serde_json::to_vec(&sync).unwrap(),
                request(&Data::Options(Some(options))),
                request(&Data::Options(Some(without_2fa))),
            ],
        )
        .expect("the test IPC server answers");

        let in_files = files();
        assert!(
            !reveals_any(&in_files, &planted),
            "a secret sent over the IPC went into the config files"
        );
        assert!(
            reveals(&in_files, &own.key_pair.0),
            "the device's own key left the file"
        );
        assert!(Config::get_key_pair().1 == own.key_pair.1);
        assert!(
            Config::get_local_permanent_password_storage_and_salt() == own.password,
            "a password sent over the IPC replaced the own"
        );
        assert!(
            Config::get_option(keys::OPTION_2FA) == own.two_fa,
            "options sent over the IPC replaced or removed the 2FA secret"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_window_turns_2fa_on_and_off_in_the_service() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        Config::set_option(keys::OPTION_2FA.to_owned(), "".to_owned());
        let (two_fa, _) = test_2fa();
        start_test_listener("_l442_2fa");

        let set = |value: &str| {
            request(&Data::Config((
                keys::OPTION_2FA.to_owned(),
                Some(value.to_owned()),
            )))
        };
        let is_set = request(&Data::Config((IPC_2FA_SET.to_owned(), None)));
        let answers = ask(
            "_l442_2fa",
            &[set("not a 2FA secret"), set(&two_fa), is_set.clone()],
        )
        .expect("the test IPC server answers");
        let values: Vec<Option<String>> = answers
            .iter()
            .map(|answer| match answer_of(Some(answer)) {
                Some(Data::Config((_, value))) => value,
                _ => None,
            })
            .collect();
        assert_eq!(
            values,
            vec![Some("N".to_owned()), Some("Y".to_owned()), Some("Y".to_owned())]
        );
        assert!(
            Config::get_option(keys::OPTION_2FA) == two_fa,
            "the service did not turn 2FA on"
        );

        let answers = ask("_l442_2fa", &[set(""), is_set]).expect("the test IPC server answers");
        assert!(matches!(
            answer_of(answers.last()),
            Some(Data::Config((_, Some(value)))) if value == "N"
        ));
        assert!(
            Config::get_option(keys::OPTION_2FA).is_empty(),
            "2FA stayed on"
        );
    }

    /// The service on Windows took a change to a locked setting from any
    /// process of the person's, which only the window kept locked
    /// (neodeskapp/neodesk#439). The test's listener holds the lock as that
    /// service does; this process is neither LocalSystem nor elevated.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_service_takes_locked_settings_only_from_an_unlocked_process() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let postfix = ipc_lock::TEST_LOCKED_POSTFIX;
        ipc_lock::forget_unlocked();
        let mut options = Config::get_options();
        options.insert("enable-keyboard".to_owned(), "N".to_owned());
        options.insert(
            "custom-rendezvous-server".to_owned(),
            "desk.example.com".to_owned(),
        );
        options.remove("enable-check-update");
        Config::set_options(options.clone());
        Config::set_permanent_password("");
        Config::set_unlock_pin("2468");
        start_test_listener(postfix);

        let mut changed = options.clone();
        changed.insert("enable-keyboard".to_owned(), "Y".to_owned());
        changed.insert(
            "custom-rendezvous-server".to_owned(),
            "evil.example".to_owned(),
        );
        changed.insert("enable-check-update".to_owned(), "N".to_owned());
        let send_options = request(&Data::Options(Some(changed.clone())));
        let answers = ask(
            postfix,
            &[
                send_options.clone(),
                request(&Data::Config((
                    "permanent-password".to_owned(),
                    Some("a new password".to_owned()),
                ))),
                request(&Data::SettingsLock(
                    SettingsLock::Unlock(std::process::id()),
                )),
                request(&Data::SettingsLock(SettingsLock::AskPin)),
                request(&Data::SettingsLock(SettingsLock::Pin("1357".to_owned()))),
            ],
        )
        .expect("the test IPC server answers");
        assert_eq!(
            Config::get_option("enable-keyboard"),
            "N",
            "a locked option changed"
        );
        assert_eq!(
            Config::get_option("custom-rendezvous-server"),
            "desk.example.com",
            "the computer moved to another server"
        );
        assert_eq!(
            Config::get_option("enable-check-update"),
            "N",
            "an option of an unlocked page was not taken"
        );
        assert!(matches!(
            answer_of(answers.get(1)),
            Some(Data::Config((_, Some(value)))) if value == "N"
        ));
        assert!(
            !Config::has_permanent_password(),
            "the permanent password changed"
        );
        let lock_answers: Vec<Option<bool>> = answers[2..]
            .iter()
            .map(|answer| match answer_of(Some(answer)) {
                Some(Data::SettingsLock(SettingsLock::Answer(answer))) => Some(answer),
                _ => None,
            })
            .collect();
        assert_eq!(
            lock_answers,
            vec![Some(false), Some(true), Some(false)],
            "a process that is not elevated unlocked itself, or a wrong PIN did"
        );
        assert!(
            !answers
                .iter()
                .any(|answer| String::from_utf8_lossy(answer).contains("2468")),
            "an answer carried the unlock PIN"
        );

        // The right PIN unlocks this process: its changes go through
        let answers = ask(
            postfix,
            &[request(&Data::SettingsLock(SettingsLock::Pin(
                "2468".to_owned(),
            )))],
        )
        .expect("the test IPC server answers");
        assert!(matches!(
            answer_of(answers.first()),
            Some(Data::SettingsLock(SettingsLock::Answer(true)))
        ));
        ask(postfix, &[send_options]).expect("the test IPC server answers");
        assert_eq!(Config::get_option("enable-keyboard"), "Y");
        assert_eq!(
            Config::get_option("custom-rendezvous-server"),
            "evil.example"
        );
        Config::set_unlock_pin("");
    }

    /// The unlock PIN unlocks the settings, but only an administrator moves the
    /// installed Companion to the server of a setup file's invite, which may
    /// then use the service's full rights.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_unlock_pin_moves_no_companion() {
        use crate::onboard::{companion, companion_move, install_file::InstallFile};
        const LINK: &str = "neodesk://join/other.example.com/ABCDEF23";
        let postfix = ipc_lock::TEST_LOCKED_POSTFIX;
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        ipc_lock::forget_unlocked();
        let file = InstallFile::parse("companion=Y\nserver=desk.example.com\nkey=a2V5");
        companion::set_test_install_file(Some(file.clone()));
        Config::set_option("custom-rendezvous-server".to_owned(), "desk.example.com".to_owned());
        Config::set_unlock_pin("2468");
        start_test_listener(postfix);
        let invite = |value: Option<&str>| {
            request(&Data::Config((companion_move::IPC_INVITE.to_owned(), value.map(str::to_owned))))
        };
        // What the join of an administrator sends
        let mut options = Config::get_options();
        for (name, value) in [
            ("custom-rendezvous-server", "other.example.com"),
            ("key", "b3RoZXI="),
            (crate::server_rights::SET_KEY, "b3RoZXI="),
        ] {
            options.insert(name.to_owned(), value.to_owned());
        }
        let options = request(&Data::Options(Some(options)));
        let pin = request(&Data::SettingsLock(SettingsLock::Pin("2468".to_owned())));
        let locked = ask(postfix, &[invite(Some(LINK)), options.clone(), invite(None)]);
        let server = Config::get_option("custom-rendezvous-server");
        let unlocked = ask(postfix, &[pin, options, invite(None)]);
        let (kept, allowed) = (companion::install_file(), Config::get_option(crate::server_rights::OPTION));
        companion_move::set_invite("");
        companion::set_test_install_file(None);
        ipc_lock::forget_unlocked();
        Config::set_unlock_pin("");

        assert_eq!(server, "desk.example.com");
        let (locked, unlocked) = (locked.expect("an answer"), unlocked.expect("an answer"));
        assert!(matches!(
            answer_of(unlocked.first()),
            Some(Data::SettingsLock(SettingsLock::Answer(true)))
        ));
        for answers in [locked, unlocked] {
            assert!(
                matches!(answer_of(answers.last()), Some(Data::Config((_, Some(link)))) if link == LINK),
                "the invite is still offered"
            );
        }
        assert_eq!(kept, Some(file));
        assert_ne!(allowed, "b3RoZXI=", "the server may use full rights");
    }

    /// The PIN unlocks the settings, but while the device's IT blocks or
    /// isolates the computer only an administrator changes its servers and its
    /// proxy or pauses it, also with a whole config. The person's server
    /// process doesn't either at the root service.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_whole_config_leaves_the_servers_of_a_blocked_computer() {
        const SERVER: &str = "custom-rendezvous-server";
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        Config::set_option(SERVER.to_owned(), "desk.example.com".to_owned());
        Config::set_option("stop-service".to_owned(), String::new());
        Config::set_unlock_pin("2468");
        let proxy = |proxy: &str| config::Socks5Server { proxy: proxy.to_owned(), ..Default::default() };
        Config::set_socks(Some(proxy("proxy.example.com:1080")));
        let send = || {
            let mut config2 = serde_json::to_value(Config2::get_for_other_process()).unwrap();
            config2["socks"] = serde_json::to_value(proxy("other.example:1")).unwrap();
            let mut config2: Config2 = serde_json::from_value(config2).unwrap();
            for (key, value) in [(SERVER, "other.example"), ("stop-service", "Y"), ("theme", "dark")] {
                config2.options.insert(key.to_owned(), value.to_owned());
            }
            request(&Data::SyncConfig(Some(Box::new((Config::get(), config2)))))
        };
        let unlock = || {
            let pin = request(&Data::SettingsLock(SettingsLock::Pin("2468".to_owned())));
            let answers = ask(ipc_lock::TEST_LOCKED_POSTFIX, &[pin]).expect("the test IPC server answers");
            assert!(matches!(answer_of(answers.first()), Some(Data::SettingsLock(SettingsLock::Answer(true)))));
        };
        let now = || {
            let proxy = Config::get_socks().map(|socks| socks.proxy).unwrap_or_default();
            ([SERVER, "stop-service", "theme"].map(Config::get_option), proxy)
        };
        let of = |options: [&str; 3], proxy: &str| (options.map(str::to_owned), proxy.to_owned());
        for postfix in
            [ipc_lock::TEST_LOCKED_POSTFIX, ipc_lock::TEST_SERVICE_POSTFIX, ipc_lock::TEST_SESSION_HOST_POSTFIX]
        {
            Config::set_option("theme".to_owned(), String::new());
            ipc_lock::forget_unlocked();
            start_test_listener(postfix);
            let blocked = crate::response::block_for_test();
            if postfix == ipc_lock::TEST_LOCKED_POSTFIX {
                unlock();
                ask(postfix, &[request(&Data::Socks(Some(proxy("other.example:1")))), send()])
            } else {
                ask(postfix, &[send()])
            }
            .expect("the test IPC server answers");
            drop(blocked);
            assert_eq!(now(), of(["desk.example.com", "", "dark"], "proxy.example.com:1080"), "{postfix}");
        }
        // Without a block the PIN is enough
        Config::set_unlock_pin("2468");
        unlock();
        ask(ipc_lock::TEST_LOCKED_POSTFIX, &[send()]).expect("the test IPC server answers");
        assert_eq!(now(), of(["other.example", "Y", "dark"], "other.example:1"));
        Config::set_socks(None);
        Config::set_unlock_pin("");
    }

    /// Whoever knows the unlock PIN, or finds a page unlocked, may set the
    /// server, but not allow it full rights (server_rights.rs). And a server
    /// that somebody sets as soon as the service listens isn't one from before
    /// this version.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_unlocked_process_sets_a_server_but_does_not_allow_it() {
        use crate::server_rights::{OPTION, SET_KEY};
        const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let postfix = ipc_lock::TEST_LOCKED_POSTFIX;
        ipc_lock::forget_unlocked();
        let mut options = Config::get_options();
        for name in [OPTION, "key", "custom-rendezvous-server", "api-server"] {
            options.remove(name);
        }
        Config::set_options(options.clone());
        Config::set_unlock_pin("2468");
        start_test_listener(postfix);

        options.insert("custom-rendezvous-server".to_owned(), "desk.example.com".to_owned());
        options.insert("key".to_owned(), KEY.to_owned());
        options.insert(SET_KEY.to_owned(), KEY.to_owned());
        options.insert(OPTION.to_owned(), KEY.to_owned());
        let shown = crate::server_rights::Shown::of(&options).unwrap();
        let answers = ask(
            postfix,
            &[
                request(&Data::SettingsLock(SettingsLock::Pin("2468".to_owned()))),
                request(&Data::Options(Some(options))),
                request(&Data::Config((OPTION.to_owned(), Some(shown.to_text())))),
            ],
        )
        .expect("the test IPC server answers");
        assert!(matches!(
            answer_of(answers.first()),
            Some(Data::SettingsLock(SettingsLock::Answer(true)))
        ));
        assert_eq!(Config::get_option("key"), KEY, "the page's server was not taken");
        assert!(matches!(
            answer_of(answers.get(2)),
            Some(Data::Config((_, Some(value)))) if value == "N"
        ));
        assert_eq!(Config::get_option(OPTION), "none");
        assert_eq!(Config::get_option(SET_KEY), "");
        Config::set_unlock_pin("");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_root_service_redacts_secrets_from_unprivileged_sync() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let own = TestSecrets::new("root-only").hold();
        let postfix = ipc_lock::TEST_SERVICE_POSTFIX;
        start_test_listener(postfix);

        let answers = ask(postfix, &[request(&Data::SyncConfig(None))]).unwrap();
        assert!(matches!(
            answer_of(answers.first()),
            Some(Data::SyncConfig(Some(_)))
        ));
        assert!(answers.iter().all(|answer| !reveals_any(answer, &own)));

        let answers = ask(postfix, &[request(&Data::SyncServiceConfig(None))]);
        assert!(answers.map_or(true, |answers| answers.is_empty()));
    }

    /// A server the computer had before the service kept the note about it is
    /// allowed from the service's first start on, and the person's server
    /// process gets that with the settings, before it asks the server for work.
    /// One that is set later is not (server_rights.rs).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_server_from_before_the_note_keeps_its_rights() {
        use crate::server_rights::{self, OPTION};
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let _installed = server_rights::test_installed(true);
        own_key_pair();
        let postfix = ipc_lock::TEST_SESSION_HOST_POSTFIX;
        start_test_listener(postfix);
        // Settings as 1.7.0 left them, and the first start of the service after
        let start = |key: &str| {
            let mut options = Config::get_options();
            options.remove(OPTION);
            options.insert("key".to_owned(), key.to_owned());
            Config::set_options(options);
            server_rights::settle_before_ipc(crate::POSTFIX_SERVICE);
            let answers = ask(postfix, &[request(&Data::SyncServiceConfig(None))]).expect("the test IPC server answers");
            match answer_of(answers.first()) {
                Some(Data::SyncServiceConfig(Some(configs))) => configs.1.options,
                _ => panic!("the service did not answer with its config"),
            }
        };
        let taken = start("MINE");
        assert!(server_rights::granted_in(&taken), "the server keeps its rights");
        assert!(!server_rights::withheld() && !server_rights::undecided());

        let mut taken = start("");
        assert_eq!(taken.get(OPTION).map(String::as_str), Some(server_rights::OPEN));
        taken.insert("key".to_owned(), "MINE".to_owned());
        assert_ne!(taken.get(OPTION), taken.get("key"));
    }

    /// A new install: the root service has no key. The ID, the key, the
    /// server, the open settings and what only narrows come from everybody. The
    /// password, the 2FA secret, the unlock PIN, the Telegram bot, the proxy
    /// and the locked settings come from an administrator, and else the service
    /// notes that they stayed behind. Where no new install was noted, a person's
    /// profile comes whole too.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_first_install_takes_what_is_locked_from_an_administrator_only() {
        const SERVER: &str = "custom-rendezvous-server";
        let without = |name: &str| {
            let mut config2: Config2 = serde_json::from_value(serde_json::json!({
                "socks": { "proxy": "proxy.example.com:1080" },
                "options": { SERVER: "desk.example.com", "theme": "dark", "bot": "b", "approve-mode": "password", "enable-terminal": "N", "whitelist": "10.0.0.1", "access-mode": "full" },
            }))
            .unwrap();
            config2.options.remove(name);
            config2
        };
        let _lock = lock();
        for (postfix, new, administrator) in [
            (ipc_lock::TEST_SESSION_HOST_POSTFIX, true, false),
            (ipc_lock::TEST_ADMIN_SESSION_HOST_POSTFIX, true, true),
            (ipc_lock::TEST_SESSION_HOST_POSTFIX, false, true),
        ] {
            let _files = ConfigFilesGuard::new();
            crate::platform::settings_import::test_new_install(new);
            own_key_pair();
            Config::set_permanent_password("");
            Config2::set(Config2::default());
            Config::set_unlock_pin("");
            Config::set(Config::get_for_other_process());
            write_key_pair_to_file(&(Vec::new(), Vec::new()));
            Config::set_holds_secrets(true);
            assert!(Config::get_existing_key_pair().is_none(), "the test's service has a key");
            start_test_listener(postfix);

            let mut handed = TestSecrets::new("handed-password").handed();
            handed.unlock_pin = Some("2468".to_owned());
            let key_pair = handed.key_pair.clone().unwrap();
            let config: Config = serde_json::from_value(serde_json::json!({ "id": "987654321" })).unwrap();
            // A note in the profile doesn't come from a person
            let mut config2 = without("");
            config2.options.insert(OPTION_LOCKS_LEFT.to_owned(), "x".to_owned());
            config2.options.insert(OPTION_PROXY_NOTE.to_owned(), "x".to_owned());
            let answers = ask(
                postfix,
                &[
                    request(&Data::HandOverSecrets(HandOver::Settings(Box::new((config, config2))))),
                    request(&Data::HandOverSecrets(HandOver::Secrets(Box::new(handed)))),
                ],
            )
            .expect("the test IPC server answers");
            let held = answers.iter().find_map(|answer| match answer_of(Some(answer)) {
                Some(Data::HandOverSecrets(HandOver::Held(key))) => Some(key),
                _ => None,
            });
            let public_key = crate::encode64(&key_pair.1);
            assert_eq!(held.as_deref(), Some(public_key.as_str()));
            assert!(Config::get_key_pair() == key_pair, "{postfix}: the key");
            assert_eq!(Config::get_id(), "987654321", "{postfix}");
            assert_eq!(Config::get_option(SERVER), "desk.example.com", "{postfix}");
            assert_eq!(Config::has_local_permanent_password(), administrator, "{postfix}: the password");
            assert_eq!(!Config::get_option(keys::OPTION_2FA).is_empty(), administrator, "{postfix}: the 2FA secret");
            assert_eq!(!Config::get_unlock_pin().is_empty(), administrator, "{postfix}: the unlock PIN");
            Config::set_unlock_pin("");
            assert_eq!(Config::get_option("theme"), "dark", "{postfix}");
            assert_eq!(Config::get_option("enable-terminal"), "N", "{postfix}");
            assert_eq!(Config::get_option("whitelist"), "10.0.0.1", "{postfix}");
            assert_eq!(Config::get_option("access-mode"), if administrator { "full" } else { "" }, "{postfix}");
            assert_eq!(Config::get_option("bot"), if administrator { "b" } else { "" }, "{postfix}");
            assert_eq!(Config::get_option("approve-mode"), if administrator { "password" } else { "" }, "{postfix}");
            assert_eq!(Config::get_socks().is_some(), administrator, "{postfix}: the proxy");
            assert_eq!(Config::get_option(OPTION_LOCKS_LEFT), if administrator { "x" } else { "2fa" }, "{postfix}");
            assert_eq!(Config::get_option(OPTION_PROXY_NOTE), if administrator { "x" } else { "left" }, "{postfix}");
        }

        // The note is there only when something stayed behind
        let _files = ConfigFilesGuard::new();
        for (left, open) in [("Y", "theme"), ("", "bot")] {
            own_key_pair();
            Config2::set(Config2::default());
            write_key_pair_to_file(&(Vec::new(), Vec::new()));
            Config::set_holds_secrets(true);
            let mut config2 = without(open);
            if left.is_empty() {
                config2.options.remove("approve-mode");
                config2.options.remove("access-mode");
                keep_proxy(&mut config2);
            }
            assert!(take_profile_settings(Config::default(), config2, false));
            assert_eq!(Config::get_option(OPTION_LOCKS_LEFT), left);
        }
    }

    /// On a new install the proxy of a person comes with an https API address or
    /// without a server, and the note has its host and port. The service's own
    /// address and proxy count first. A whole profile brings it with any address.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_first_install_takes_the_proxy_with_an_https_api() {
        let _lock = lock();
        const ID_SERVER: &str = "custom-rendezvous-server";
        const API: &str = "api-server";
        let own_api = |address: &str| Config::set_option(API.to_owned(), address.to_owned());
        for (own, sent, whole, comes) in [
            ("", vec![(API, "https://desk.example.com"), (ID_SERVER, "desk.example.com")], false, true),
            ("", vec![(API, "http://desk.example.com"), (ID_SERVER, "desk.example.com")], false, false),
            ("", vec![(ID_SERVER, "desk.example.com")], false, false),
            ("", vec![], false, true),
            ("http://own.example.com", vec![(API, "https://desk.example.com")], false, false),
            ("https://own.example.com", vec![(API, "http://desk.example.com")], false, true),
            ("", vec![(API, "http://desk.example.com")], true, true),
        ] {
            let _files = ConfigFilesGuard::new();
            own_key_pair();
            Config2::set(Config2::default());
            write_key_pair_to_file(&(Vec::new(), Vec::new()));
            Config::set_holds_secrets(true);
            if !own.is_empty() {
                own_api(own);
            }
            let mut config2: Config2 = serde_json::from_value(serde_json::json!({
                "socks": { "proxy": "socks5://anna:hidden@192.0.2.7:1080", "username": "anna", "password": "hidden" },
                "options": { "allow-insecure-tls-fallback": "Y" },
            }))
            .unwrap();
            config2.options.extend(sent.iter().map(|(name, value)| (name.to_string(), value.to_string())));
            assert!(take_profile_settings(Config::default(), config2, whole));
            let case = format!("{own:?}, {sent:?}, whole {whole}");
            let socks = Config::get_socks().map(|socks| (socks.username, socks.password));
            assert_eq!(socks, comes.then(|| ("anna".to_owned(), "hidden".to_owned())), "{case}");
            let note = if whole { "" } else if comes { "192.0.2.7:1080" } else { "left" };
            assert_eq!(Config::get_option(OPTION_PROXY_NOTE), note, "{case}");
            assert_eq!(Config::get_option("allow-insecure-tls-fallback"), if whole { "Y" } else { "" }, "{case}");
        }

        let _files = ConfigFilesGuard::new();
        own_key_pair();
        Config2::set(Config2::default());
        write_key_pair_to_file(&(Vec::new(), Vec::new()));
        Config::set_holds_secrets(true);
        let with = |proxy: &str| -> Config2 { serde_json::from_value(serde_json::json!({ "socks": { "proxy": proxy } })).unwrap() };
        Config2::set(with("own.example.com:1080"));
        assert!(take_profile_settings(Config::default(), with("192.0.2.7:1080"), false));
        assert_eq!(Config::get_socks().unwrap().proxy, "own.example.com:1080");
        assert_eq!(Config::get_option(OPTION_PROXY_NOTE), "");
    }

    /// The settings a person's profile brings don't say whom an administrator
    /// allowed: a new service writes its own note before it takes any.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_settings_of_a_first_install_allow_no_server() {
        use crate::server_rights;
        const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let _installed = server_rights::test_installed(true);
        own_key_pair();
        Config2::set(Config2::default());
        write_key_pair_to_file(&(Vec::new(), Vec::new()));
        Config::set_holds_secrets(true);
        assert!(Config::get_existing_key_pair().is_none(), "the test's service has a key");
        server_rights::settle_before_ipc(crate::POSTFIX_SERVICE);

        for postfix in [ipc_lock::TEST_SESSION_HOST_POSTFIX, ipc_lock::TEST_ADMIN_SESSION_HOST_POSTFIX] {
            start_test_listener(postfix);
            let mut config2 = Config2::default();
            for name in [keys::OPTION_KEY, server_rights::OPTION] {
                config2.options.insert(name.to_owned(), KEY.to_owned());
            }
            let settings = HandOver::Settings(Box::new((Config::default(), config2)));
            ask(postfix, &[request(&Data::HandOverSecrets(settings))]).expect("the test IPC server answers");
            assert_eq!(Config::get_option(keys::OPTION_KEY), KEY, "{postfix}: the settings came");
            assert_eq!(Config::get_option(server_rights::OPTION), server_rights::OPEN, "{postfix}");
            assert!(!server_rights::granted(), "{postfix}");
        }
    }

    /// A root service without a config of its own: on a Mac that comes from
    /// 1.5.0 its server process took that empty config over its own, and
    /// the computer lost its server (neodeskapp/neodesk#642). The requests
    /// are the ones the server process sends at its start (server.rs,
    /// sync_and_watch_config_dir) from a profile that still holds the key.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_root_service_without_a_config_takes_the_settings_that_come_with_the_key() {
        const SERVER: &str = "custom-rendezvous-server";
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let postfix = ipc_lock::TEST_SESSION_HOST_POSTFIX;
        // The root service at its first start: an ID it made, one setting
        // an administrator gave it, no key
        own_key_pair();
        Config::set_permanent_password("");
        Config2::set(Config2::default());
        Config::set_option("enable-keyboard".to_owned(), "N".to_owned());
        Config::set_id("111111111");
        Config::set(Config::get_for_other_process());
        write_key_pair_to_file(&(Vec::new(), Vec::new()));
        Config::set_holds_secrets(true);
        assert!(
            Config::get_existing_key_pair().is_none(),
            "the test's root service has a key"
        );
        start_test_listener(postfix);

        // The profile of the person's server process, from an older version
        let profile_key = test_key_pair();
        let profile = |id: &str, server: &str| {
            let config: Config = serde_json::from_value(serde_json::json!({ "id": id })).unwrap();
            let mut config2 = Config2::default();
            config2
                .options
                .insert(SERVER.to_owned(), server.to_owned());
            config2
                .options
                .insert("enable-keyboard".to_owned(), "Y".to_owned());
            request(&Data::HandOverSecrets(HandOver::Settings(Box::new((
                config, config2,
            )))))
        };
        // 1.5.0 kept the unlock PIN in the person's settings only
        // (neodeskapp/neodesk#680)
        let secrets = config::ProfileSecrets {
            key_pair: Some(profile_key.clone()),
            permanent_password: None,
            options: HashMap::new(),
            unlock_pin: Some("2468".to_owned()),
        };
        let answers = ask(
            postfix,
            &[
                profile("987654321", "desk.example.com"),
                request(&Data::HandOverSecrets(HandOver::Secrets(Box::new(secrets)))),
                request(&Data::SyncServiceConfig(None)),
            ],
        )
        .expect("the test IPC server answers");
        // What the server process takes as its config
        let (config, config2) = match answer_of(answers.last()) {
            Some(Data::SyncServiceConfig(Some(configs))) => *configs,
            _ => panic!("the root service did not answer with its config"),
        };
        assert_eq!(
            config2.options.get(SERVER).map(String::as_str),
            Some("desk.example.com"),
            "the server process lost its server"
        );
        assert_eq!(config.id, "987654321", "the computer got another ID");
        assert!(
            Config::get_key_pair() == profile_key,
            "the root service did not take the profile's key"
        );
        assert_eq!(Config::get_option(SERVER), "desk.example.com");
        assert_eq!(Config::get_id(), "987654321");
        assert_eq!(
            Config::get_unlock_pin(),
            "2468",
            "the root service did not take the profile's unlock PIN"
        );
        assert_eq!(
            Config::get_option("enable-keyboard"),
            "N",
            "a setting the root service had was replaced"
        );

        // With a key, the root service keeps its ID and settings
        ask(postfix, &[profile("222222222", "other.example.com")])
            .expect("the test IPC server answers");
        assert_eq!(Config::get_option(SERVER), "desk.example.com");
        assert_eq!(Config::get_id(), "987654321");
    }

    /// The root service on Linux took the whole config of any
    /// process of the person's at `_service`, locked settings included
    /// (neodeskapp/neodesk#542). The test's listener holds the lock as that
    /// root service does; this process is not root to it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_root_service_keeps_its_locked_settings_from_the_persons_processes() {
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let postfix = ipc_lock::TEST_SERVICE_POSTFIX;
        ipc_lock::forget_unlocked();
        Config::set_id("123456789");
        let mut options = Config::get_options();
        options.insert("enable-keyboard".to_owned(), "N".to_owned());
        options.insert(
            "custom-rendezvous-server".to_owned(),
            "desk.example.com".to_owned(),
        );
        options.remove("enable-check-update");
        Config::set_options(options);
        Config::set_unlock_pin("2468");
        start_test_listener(postfix);

        // What the person's server process sends: its whole config
        let send = || {
            let config = Config::get();
            let mut config2 = Config2::get();
            config2
                .options
                .insert("enable-keyboard".to_owned(), "Y".to_owned());
            config2.options.insert(
                "custom-rendezvous-server".to_owned(),
                "evil.example".to_owned(),
            );
            config2
                .options
                .insert("enable-check-update".to_owned(), "N".to_owned());
            request(&Data::SyncConfig(Some(Box::new((config, config2)))))
        };
        let mut sent = send();
        // An unlock PIN of its own choosing, too
        let mut value: serde_json::Value = serde_json::from_slice(&sent).unwrap();
        value["c"][1]["unlock_pin"] = serde_json::json!("0000");
        sent = serde_json::to_vec(&value).unwrap();
        let answers = ask(postfix, &[sent]).expect("the test IPC server answers");
        assert_eq!(
            Config::get_option("enable-keyboard"),
            "N",
            "a locked option changed"
        );
        assert_eq!(
            Config::get_option("custom-rendezvous-server"),
            "desk.example.com",
            "the computer moved to another server"
        );
        assert_eq!(Config::get_unlock_pin(), "2468", "the unlock PIN changed");
        assert_eq!(
            Config::get_option("enable-check-update"),
            "N",
            "an option of an unlocked page was not taken"
        );
        // The answer carries the root service's config, which the sender
        // takes back
        match answer_of(answers.first()) {
            Some(Data::SyncConfig(Some(configs))) => {
                let (_, config2) = *configs;
                assert_eq!(
                    config2.options.get("enable-keyboard").map(String::as_str),
                    Some("N")
                );
            }
            other => panic!("the root service answered {other:?}"),
        }
        // A config that changes nothing locked goes through as it is
        let answers = ask(
            postfix,
            &[request(&Data::SyncConfig(Some(Box::new((
                Config::get(),
                Config2::get(),
            )))))],
        )
        .expect("the test IPC server answers");
        assert!(matches!(
            answer_of(answers.first()),
            Some(Data::SyncConfig(None))
        ));
        Config::set_unlock_pin("");
    }

    /// The root service on Linux trusts the server process it started
    /// through sudo, a child's child, and no other process of the person's.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_root_service_knows_the_processes_it_started() {
        let me = std::process::id();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 5 & wait"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let grandchild =
            std::fs::read_to_string(format!("/proc/{}/task/{}/children", child.id(), child.id()))
                .ok()
                .and_then(|children| children.split_whitespace().next()?.parse::<u32>().ok());
        assert!(ipc_lock::descends_from(child.id(), me), "a child");
        if let Some(grandchild) = grandchild {
            assert!(ipc_lock::descends_from(grandchild, me), "a child's child");
        }
        assert!(!ipc_lock::descends_from(me, me), "itself");
        assert!(!ipc_lock::descends_from(1, me), "init");
        assert!(!ipc_lock::descends_from(me, child.id()), "its parent");
        child.kill().ok();
        child.wait().ok();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod companion_socket_tests {
    use super::*;

    /// neodesk#812: a Companion run next to an installed NeoDesk Desktop
    /// used Desktop's sockets, /tmp/neodesk-service and /tmp/neodesk-<uid>.
    #[test]
    fn the_companion_has_sockets_of_its_own_on_linux() {
        let path = |generic: bool, postfix: &str| {
            crate::onboard::GENERIC_BUILD_FOR_TEST.with(|g| g.set(Some(generic)));
            let path = own_ipc_names(Config::ipc_path_for_uid(1000, postfix));
            crate::onboard::GENERIC_BUILD_FOR_TEST.with(|g| g.set(None));
            path
        };
        // The tests' own names put "-test" after the first neodesk
        assert_eq!(path(false, "_service"), "/tmp/neodesk-test-service/ipc_service");
        assert_eq!(path(false, ""), "/tmp/neodesk-test-1000/ipc");
        assert_eq!(path(true, "_service"), "/tmp/neodesk-test-companion-service/ipc_service");
        assert_eq!(path(true, ""), "/tmp/neodesk-test-companion-1000/ipc");
    }

    /// A quick support process is quick support from the Companion's file too
    /// (onboard::is_companion_package), and its helper, which isn't one, looks
    /// for the same pipe (neodeskapp/neodesk-client#518).
    #[test]
    fn the_helper_finds_quick_support_from_every_package() {
        let of_helper = |generic: bool| {
            crate::onboard::GENERIC_BUILD_FOR_TEST.with(|g| g.set(Some(generic)));
            let path = launcher_ipc_path("_portable_service", true);
            crate::onboard::GENERIC_BUILD_FOR_TEST.with(|g| g.set(None));
            path
        };
        assert_eq!(of_helper(true), quick_support_ipc_path("_portable_service"));
        assert_eq!(of_helper(false), quick_support_ipc_path("_portable_service"));
        assert!(!quick_support_ipc_path("_portable_service").contains("companion"));
    }
}
