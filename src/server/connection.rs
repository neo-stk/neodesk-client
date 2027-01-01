use super::idle_tracker::{IdleReport, IdleTracker};
#[cfg(target_os = "windows")]
use super::login_failure_check::try_acquire_os_credential_login_gate;
use super::login_failure_check::{
    evaluate_os_credential_policy, record_os_credential_failure, FailureScope,
};
use super::{input_service::*, *};
#[cfg(feature = "unix-file-copy-paste")]
use crate::clipboard::try_empty_clipboard_files;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{update_clipboard, ClipboardSide};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use crate::clipboard_file::*;
#[cfg(target_os = "android")]
use crate::keyboard::client::map_key_to_control_key;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use crate::platform::WallPaperRemover;
#[cfg(windows)]
use crate::portable_service::client as portable_client;
use crate::{
    client::{
        new_voice_call_request, new_voice_call_response, start_audio_thread, MediaData, MediaSender,
    },
    display_service, ipc, privacy_mode, video_service,
};
#[cfg(any(target_os = "android", target_os = "ios"))]
use crate::{common::DEVICE_NAME, flutter::connection_manager::start_channel};
use super::ip_lists::{self, Refused, OPTION_IP_BLOCKLIST};
#[cfg(target_os = "android")]
use hbb_common::protobuf::EnumOrUnknown;
use hbb_common::{
    config::{
        self, decode_permanent_password_h1_from_storage, decode_preset_password_h1_from_storage,
        keys, local_permanent_password_storage_is_usable_for_auth,
        preset_permanent_password_storage_is_usable_for_auth, Config, TrustedDevice,
    },
    fs::{self, can_enable_overwrite_detection, JobType},
    futures::{SinkExt, StreamExt},
    get_time, get_version_number,
    message_proto::{option_message::BoolOption, permission_info::Permission},
    password_security::{self as password, ApproveMode},
    sha2::{Digest, Sha256},
    sleep, timeout,
    tokio::{
        net::TcpStream,
        sync::{broadcast, mpsc},
        time::{self, Duration, Instant},
    },
    tokio_util::codec::{BytesCodec, Framed},
};
#[cfg(any(target_os = "android", target_os = "ios"))]
use scrap::android::{call_main_service_key_event, call_main_service_pointer_input};
use scrap::camera;
use serde_derive::Serialize;
use serde_json::{json, value::Value};
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv6Addr},
    num::NonZeroI64,
    path::PathBuf,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc as std_mpsc,
    },
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use system_shutdown;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{CloseHandle, HANDLE};

#[cfg(windows)]
use crate::virtual_display_manager;
pub type Sender = mpsc::UnboundedSender<(Instant, Arc<Message>)>;

const FAILURE_IDX_ID_WHITELIST: usize = 2;
// How long a rejection counts, so also how long a blocked address stays blocked. Longer
// throttles enumeration harder; shorter limits collateral on whitelisted neighbours.
const ID_WHITELIST_FAILURE_DECAY_MINUTES: i32 = 10;

/// A connection not authorized within this long of starting is closed, however alive it
/// keeps itself: a wrong password, a pending 2FA, an accept prompt or an admin-terminal
/// credential prompt still unanswered. The controller is told the connection timed out (a
/// close reason, not a reset socket it would show as a network error); a controller still
/// waiting for the accept prompt then asks again on its own and the prompt comes back. A
/// connection that says nothing at all goes at the 30 s idle timeout already.
#[cfg(not(test))]
const LOGIN_GRACE: Duration = Duration::from_secs(180);
/// Short in tests, so a test connection reaches it before the idle timeout.
#[cfg(test)]
const LOGIN_GRACE: Duration = Duration::from_secs(2);
/// Connections between accept and authorization, across every transport: the resource bound.
/// At this many a further arrival is refused and the oldest is told to go, one at a time.
const MAX_UNAUTHORIZED_CONNS: usize = 64;
/// Of those, how many one address may hold at once: a quarter of the room. A fairness cap
/// against the cheapest flood, one host with one address, not a security boundary: any pool
/// of addresses passes it, and the bound above is what holds. Meaningful only while the
/// address is the controller's own, which punch and relay messages carry today.
const MAX_UNAUTHORIZED_CONNS_PER_ADDR: usize = 16;
/// Of those, how many the callers that take turns (login_turns.rs) hold
/// together, so that the others keep room.
const MAX_UNAUTHORIZED_TURN_CONNS: usize = 32;
/// The largest message a connection may send before it authorizes. Until then a peer sends only
/// a public key, a login request, a test delay and a close reason, none of which carries an
/// unbounded field - a server hands the login request's avatar out as a URL, and only a custom
/// client that inlines an image into the avatar option instead reaches this. Sized to the read
/// buffer tungstenite allocates per WebSocket connection regardless, so there the cap costs
/// nothing beyond a floor already paid; with MAX_UNAUTHORIZED_CONNS it holds them to 8 MiB in
/// all, against the 1 GiB a single one could make us hold before.
pub const MAX_UNAUTHORIZED_MESSAGE: usize = 128 * 1024;

/// A place among the unauthorized connections, taken before the identity handshake and given
/// back on drop: at authorization, or when the connection ends first. The count of live
/// guards is the bound; an evicted one is told to go and keeps its place until it has.
pub struct UnauthorizedID {
    id: i32,
    shared: Arc<UnauthorizedShared>,
}

struct UnauthorizedShared {
    evicted: AtomicBool,
    notify: hbb_common::tokio::sync::Notify,
}

/// Admit a connection from `ip` among the unauthorized ones. `None` when that address already
/// holds its share, or when the global limit is reached: then the oldest connection is told to
/// go, unless one is on its way out already, and this one is refused rather than let in on a
/// place that is still occupied. At most one connection is ever on its way out, so a burst of
/// refused arrivals clears no more room than a single one. The controller retries on its own.
pub fn admit_unauthorized(id: i32, ip: IpAddr) -> Option<UnauthorizedID> {
    admit(id, ip, false)
}

/// The same for a caller that takes turns (login_turns.rs). At the limit of
/// these the oldest of them makes room, and no other connection.
pub fn admit_in_turn(id: i32, ip: IpAddr) -> Option<UnauthorizedID> {
    admit(id, ip, true)
}

fn admit(id: i32, ip: IpAddr, in_turn: bool) -> Option<UnauthorizedID> {
    let mut conns = UNAUTHORIZED_CONNS.lock().unwrap();
    let same_address = |held: &(i32, IpAddr, bool, _)| held.1 == ip && held.2 == in_turn;
    if conns.iter().filter(|held| same_address(held)).count() >= MAX_UNAUTHORIZED_CONNS_PER_ADDR
    {
        return None;
    }
    let turns_full =
        in_turn && conns.iter().filter(|held| held.2).count() >= MAX_UNAUTHORIZED_TURN_CONNS;
    if turns_full || conns.len() >= MAX_UNAUTHORIZED_CONNS {
        if let Some((_, _, _, oldest)) = conns.iter().find(|held| held.2 || !turns_full) {
            if !oldest.evicted.swap(true, Ordering::AcqRel) {
                oldest.notify.notify_one();
            }
        }
        return None;
    }
    let shared = Arc::new(UnauthorizedShared {
        evicted: AtomicBool::new(false),
        notify: hbb_common::tokio::sync::Notify::new(),
    });
    conns.push((id, ip, in_turn, shared.clone()));
    Some(UnauthorizedID { id, shared })
}

impl UnauthorizedID {
    /// Whether this connection was told to go to make room for a newer one.
    pub fn is_evicted(&self) -> bool {
        self.shared.evicted.load(Ordering::Acquire)
    }

    /// Resolves once this connection is told to go; at once if it already was.
    pub async fn evicted(&self) {
        if self.is_evicted() {
            return;
        }
        self.shared.notify.notified().await;
    }
}

impl Drop for UnauthorizedID {
    fn drop(&mut self) {
        UNAUTHORIZED_CONNS
            .lock()
            .unwrap()
            .retain(|(id, ..)| *id != self.id);
    }
}

/// Reads and drops what the peer still sends until it closes its side, at
/// most `timeout` (server/close_wait.rs says when and how long).
async fn wait_for_peer_close(stream: &mut super::Stream, timeout: Duration) {
    let _ = time::timeout(timeout, async {
        while let Some(Ok(_)) = stream.next().await {}
    })
    .await;
}

/// The connection's transport. It leaves the connection when the
/// connection is done, so the session's resources are released before the
/// wait for the peer to close (`wait_for_peer_close`).
struct StreamSlot(Option<super::Stream>);

impl StreamSlot {
    fn take(&mut self) -> Option<super::Stream> {
        self.0.take()
    }
}

impl std::ops::Deref for StreamSlot {
    type Target = super::Stream;
    fn deref(&self) -> &super::Stream {
        self.0.as_ref().expect("the connection's stream is only taken at its end")
    }
}

impl std::ops::DerefMut for StreamSlot {
    fn deref_mut(&mut self) -> &mut super::Stream {
        self.0.as_mut().expect("the connection's stream is only taken at its end")
    }
}

/// Resolves when the connection holding `unauthorized` is evicted; never once it has
/// authorized and given its place back.
async fn unauthorized_evicted(unauthorized: &Option<UnauthorizedID>) {
    match unauthorized {
        Some(u) => u.evicted().await,
        None => std::future::pending().await,
    }
}

/// Resolves at the login deadline of a connection started at `started`; never once it has
/// authorized.
async fn login_deadline(authorized: bool, started: Instant) {
    if authorized {
        return std::future::pending().await;
    }
    time::sleep_until(started + LOGIN_GRACE).await
}

lazy_static::lazy_static! {
    // Connections between accept and authorization, oldest first; see admit_unauthorized.
    static ref UNAUTHORIZED_CONNS: Mutex<Vec<(i32, IpAddr, bool, Arc<UnauthorizedShared>)>> = Default::default();
    // [0] password, [1] 2FA, [2] ID whitelist.
    // Bucket 2 is separate so its rejections do not touch the password / 2FA budgets. It is
    // decayed in `check_id_whitelist` and cleared on auth, never on a bare id match.
    static ref LOGIN_FAILURES: [Arc::<Mutex<HashMap<String, (i32, i32, i32)>>>; 3] = Default::default();
    static ref SESSIONS: Arc::<Mutex<HashMap<SessionKey, Session>>> = Default::default();
    static ref ALIVE_CONNS: Arc::<Mutex<Vec<i32>>> = Default::default();
    pub static ref AUTHED_CONNS: Arc::<Mutex<Vec<AuthedConn>>> = Default::default();
    pub static ref CONTROL_PERMISSIONS_ARRAY: Arc::<Mutex<Vec<(i32, ControlPermissions)>>> = Default::default();
    static ref WAKELOCK_SENDER: Arc::<Mutex<std::sync::mpsc::Sender<(usize, usize)>>> = Arc::new(Mutex::new(start_wakelock_thread()));
    static ref WAKELOCK_KEEP_AWAKE_OPTION: Arc::<Mutex<Option<bool>>> = Default::default();
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const SWITCH_SIDES_UUID_TTL: Duration = Duration::from_secs(10);
/// How long the other computer has to answer: its person is asked first
/// (switch_sides::ANSWER_TIME), then it connects.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const SWITCH_SIDES_ANSWER_TTL: Duration = Duration::from_secs(60);

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref SWITCH_SIDES_UUID: Arc::<Mutex<HashMap<String, (Instant, uuid::Uuid, Vec<Permission>)>>> = Default::default();
    static ref PENDING_SWITCH_SIDES_UUID: Arc::<Mutex<HashMap<String, (Instant, uuid::Uuid, bool)>>> = Default::default();
}

#[cfg(target_os = "windows")]
const TERMINAL_OS_LOGIN_FAILED_MSG: &str = "Incorrect username or password.";

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // Avoid data-dependent early exits.
    let mut x: u8 = 0;
    for i in 0..a.len() {
        x |= a[i] ^ b[i];
    }
    x == 0
}

/// The viewer's answer to a session that needs somebody signed in.
const NOBODY_SIGNED_IN: &str = "No active console user logged on, please connect and logon first.";

/// Whether a session of this kind does its work as the person who is signed
/// in. At the sign-in screen (`common::serves_sign_in_screen`) this process
/// can have full rights and nobody is signed in, so there it is refused. The
/// screen with its keyboard and mouse is what the process is there for, and
/// a port forward takes no rights.
fn login_needs_person(kind: Option<&login_request::Union>) -> bool {
    matches!(
        kind,
        Some(login_request::Union::FileTransfer(_) | login_request::Union::Terminal(_))
    )
}

/// The same for what a running session asks for: files, also as a clipboard
/// or for a printer, a terminal, and to switch sides, which starts the app.
fn message_needs_person(msg: &Message) -> bool {
    match msg.union.as_ref() {
        Some(
            message::Union::FileAction(_)
            | message::Union::FileResponse(_)
            | message::Union::Cliprdr(_)
            | message::Union::TerminalAction(_),
        ) => true,
        Some(message::Union::Misc(misc)) => {
            matches!(misc.union.as_ref(), Some(misc::Union::SwitchSidesRequest(_)))
        }
        _ => false,
    }
}

/// Whether `id`, as a caller names itself, is one this computer can connect
/// to: an ID, or an ID at another server (`id@host:port`). It becomes an
/// argument of the app, so it can't look like an option or hold a link's
/// parameters.
#[cfg_attr(not(feature = "flutter"), allow(dead_code))]
fn is_id_to_connect_to(id: &str) -> bool {
    let (id, server) = match id.split_once('@') {
        Some((id, server)) => (id, Some(server)),
        None => (id, None),
    };
    let name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    let host = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '[' | ']');
    !id.starts_with('-')
        && (1..=64).contains(&id.len())
        && id.chars().all(name)
        && server.map_or(true, |server| {
            (1..=260).contains(&server.len()) && server.chars().all(host)
        })
}

fn should_use_terminal_os_login_scope(is_terminal: bool, os_login_username: &str) -> bool {
    cfg!(target_os = "windows") && is_terminal && !os_login_username.trim().is_empty()
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
lazy_static::lazy_static! {
    static ref WALLPAPER_REMOVER: Arc<Mutex<Option<WallPaperRemover>>> = Default::default();
}
pub static CLICK_TIME: AtomicI64 = AtomicI64::new(0);

/// What a caller hears when this computer turns privacy mode down: for a
/// session that may control it, that the person here hasn't allowed it and
/// where they can (the caller's app shows the text in its language). The
/// session's own settings, the organization's policy or the rule for
/// callers nobody vouched for can have turned it off.
fn privacy_denied_details(authed_remote: bool) -> &'static str {
    if authed_remote {
        "nd-privacy-mode-off-there"
    } else {
        ""
    }
}

/// The click time the connection manager's check compares a local click
/// with (checkClickTime): now while remote input is being typed, so no
/// click counts as the local person's.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn remote_click_time() -> i64 {
    click_time_answer(
        CLICK_TIME.load(Ordering::SeqCst),
        get_time(),
        remote_input_active(),
    )
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
fn click_time_answer(click_time: i64, now: i64, remote_input: bool) -> i64 {
    if remote_input {
        now.max(click_time)
    } else {
        click_time
    }
}
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub static MOUSE_MOVE_TIME: AtomicI64 = AtomicI64::new(0);

#[derive(Clone, Default)]
pub struct ConnInner {
    id: i32,
    tx: Option<Sender>,
    tx_video: Option<Sender>,
}

struct InputMouse {
    msg: MouseEvent,
    conn_id: i32,
    username: String,
    argb: u32,
    simulate: bool,
    show_cursor: bool,
}

enum MessageInput {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Mouse(InputMouse),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Key((KeyEvent, bool)),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Pointer((PointerDeviceEvent, i32)),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    ReleaseKeys,
    BlockOn,
    BlockOff,
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
pub struct SessionKey {
    peer_id: String,
    name: String,
    session_id: u64,
}

#[derive(Clone, Debug)]
struct Session {
    last_recv_time: Arc<Mutex<Instant>>,
    random_password: String,
    tfa: bool,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct StartCmIpcPara {
    rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum AuthConnType {
    Remote,
    FileTransfer,
    PortForward,
    ViewCamera,
    Terminal,
}

impl AuthConnType {
    fn as_str(self) -> &'static str {
        match self {
            AuthConnType::Remote => "remote",
            AuthConnType::FileTransfer => "file_transfer",
            AuthConnType::PortForward => "port_forward",
            AuthConnType::ViewCamera => "view_camera",
            AuthConnType::Terminal => "terminal",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
enum ConnAuditPrimaryAuth {
    None = 0,
    Click = 1,
    TemporaryPassword = 2,
    PermanentPassword = 3,
    SwitchSides = 4,
}

impl ConnAuditPrimaryAuth {
    fn as_i64(self) -> i64 {
        self as i64
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
enum ConnAuditTwoFactor {
    None = 0,
    Totp = 1,
    TrustedDevice = 2,
}

impl ConnAuditTwoFactor {
    fn as_i64(self) -> i64 {
        self as i64
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, Debug)]
enum TerminalUserToken {
    SelfUser,
    #[cfg(target_os = "windows")]
    CurrentLogonUser(crate::terminal_service::UserToken),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl TerminalUserToken {
    fn to_terminal_service_token(&self) -> Option<crate::terminal_service::UserToken> {
        match self {
            TerminalUserToken::SelfUser => None,
            #[cfg(target_os = "windows")]
            TerminalUserToken::CurrentLogonUser(token) => Some(*token),
        }
    }
}
pub struct Connection {
    inner: ConnInner,
    display_idx: usize,
    stream: StreamSlot,
    server: super::ServerPtrWeak,
    hash: Hash,
    read_jobs: Vec<fs::TransferJob>,
    timer: crate::RustDeskInterval,
    file_timer: crate::RustDeskInterval,
    file_transfer: Option<(String, bool)>,
    view_camera: bool,
    terminal: bool,
    port_forward_socket: Option<Framed<TcpStream, BytesCodec>>,
    /// A tunnel that carries its connections in this session, and what it
    /// has to send.
    port_forward_mux: Option<(super::port_forward_mux::PortForwardMux, crate::port_forward_mux::FrameQueue)>,
    port_forward_address: String,
    tx_to_cm: mpsc::UnboundedSender<ipc::Data>,
    authorized: bool,
    // The place among the unauthorized connections; given back at authorization.
    unauthorized_id: Option<UnauthorizedID>,
    /// The last message before closing went out: a close reason or a login
    /// error that ends the session (server/close_wait.rs)
    sent_final_message: bool,
    /// The person or the connection manager ended the session
    manual_disconnect: bool,
    require_2fa: Option<totp_rs::TOTP>,
    awaiting_2fa: bool,
    /// The device's and the caller's handshake messages of this session,
    /// which a trusted-device v2 proof is checked against
    /// (ConnectionMeta). Empty for an unencrypted connection.
    nd_session_signed_id: Vec<u8>,
    nd_session_caller_handshake: Vec<u8>,
    keyboard: bool,
    clipboard: bool,
    audio: bool,
    file: bool,
    restart: bool,
    recording: bool,
    block_input: bool,
    privacy_mode: bool,
    // Dropping the receiver cancels the pending activation.
    #[cfg(windows)]
    privacy_preparation: Option<(String, privacy_mode::preparation::Preparation)>,
    control_permissions: Option<ControlPermissions>,
    last_test_delay: Option<Instant>,
    network_delay: u32,
    lock_after_session_end: bool,
    show_remote_cursor: bool,
    // by peer
    ip: String,
    // Its login tries take turns (login_turns.rs)
    nd_takes_turns: bool,
    // by peer
    disable_keyboard: bool,
    // by peer
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    show_my_cursor: bool,
    // by peer
    disable_clipboard: bool,
    // by peer
    disable_audio: bool,
    // by peer
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    enable_file_transfer: bool,
    // by peer
    audio_sender: Option<MediaSender>,
    // audio by the remote peer/client
    tx_input: std_mpsc::Sender<MessageInput>,
    // handle input messages
    video_ack_required: bool,
    server_audit_conn: String,
    /// The caller said it records this session (Misc client_record_status)
    nd_client_records: bool,
    /// What the connection window was last told about recording
    nd_recorded: bool,
    server_audit_file: String,
    server_billing_activity: String,
    // Set once authorized when an api server is configured; see `note_remote_activity`.
    idle_tracker: Option<IdleTracker>,
    controlled_context: Option<ControlledContext>,
    lr: LoginRequest,
    // Authentication retries may update credentials, but not the requested session scope.
    // A digest, so no peer-controlled strings are retained.
    login_scope: Option<[u8; 32]>,
    peer_argb: u32,
    session_last_recv_time: Option<Arc<Mutex<Instant>>>,
    chat_unanswered: bool,
    file_transferred: bool,
    #[cfg(windows)]
    portable: PortableState,
    from_switch: bool,
    // What the connection window shows of this session, for the question
    // whether to switch sides, and when the person here asked for the switch
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    nd_shown: Option<ipc::CmLogin>,
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    nd_switch_asked_here: Option<Instant>,
    voice_call_request_timestamp: Option<NonZeroI64>,
    voice_calling: bool,
    options_in_login: Option<OptionMessage>,
    #[cfg(not(any(target_os = "ios")))]
    pressed_modifiers: HashSet<rdev::Key>,
    closed: bool,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    start_cm_ipc_para: Option<StartCmIpcPara>,
    auto_disconnect_timer: Option<(Instant, u64)>,
    authed_conn_id: Option<self::raii::AuthedConnID>,
    file_remove_log_control: FileRemoveLogControl,
    last_supported_encoding: Option<SupportedEncoding>,
    services_subed: bool,
    delayed_read_dir: Option<(String, bool, bool)>,
    #[cfg(target_os = "macos")]
    retina: Retina,
    follow_remote_cursor: bool,
    follow_remote_window: bool,
    multi_ui_session: bool,
    tx_from_authed: mpsc::UnboundedSender<ipc::Data>,
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    print_notes: Arc<remote_printer::callers::Notes>,
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    print_offers: remote_printer::callers::Offers,
    // For post requests that need to be sent sequentially.
    // eg. post_conn_audit
    tx_post_seq: mpsc::UnboundedSender<(String, Value)>,
    conn_audit_primary_auth: ConnAuditPrimaryAuth,
    conn_audit_two_factor: ConnAuditTwoFactor,
    // Tracks read job IDs delegated to CM process.
    // When a read job is delegated to CM (via FS::ReadFile), the job id is added here.
    // Used to filter stale responses (FileBlockFromCM, FileReadDone, etc.) for
    // cancelled or unknown jobs.
    cm_read_job_ids: HashSet<i32>,
    // Data protection (#1464): the (job id, file index) of incoming files a
    // policy blocks, so their write blocks are dropped and nothing of them is
    // written here. Filled when a Receive is judged, read on each write block.
    dlp_blocked_recv: HashSet<(i32, i32)>,
    // Data protection (#1464): the (job id, file index) of outgoing files a
    // policy blocks on the Windows path, where the CM reads the files and this
    // process can't filter the job. Their blocks from the CM are dropped. The
    // non-Windows path filters the read job itself (process_new_read_job).
    dlp_blocked_send: HashSet<(i32, i32)>,
    terminal_service_id: String,
    terminal_persistent: bool,
    // Used to avoid too many repeated scope violation warnings.
    scope_violation_messages: HashSet<&'static str>,
    // The user token must be set when terminal is enabled.
    // 0 indicates SYSTEM user
    // other values indicate current user
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    terminal_user_token: Option<TerminalUserToken>,
    terminal_generic_service: Option<Box<GenericService>>,
    // Saved sign-in (L469): the relay session this connection came through,
    // the console state last sent, and this connection's tries
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_relay_uuid: Option<String>,
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_logon_state: Option<super::nd_signin::LogonState>,
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_signin_gate: super::nd_signin::ConnGate,
    // Quick support (A271): the helper the server vouched for as this
    // connection's caller, and whether the server was asked
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_caller: Option<crate::onboard::Helper>,
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_caller_asked: bool,
    // Unattended access on the Companion (A279): the caller let in without
    // Allow, and whether the server was asked
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_unattended: Option<crate::onboard::Unattended>,
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_unattended_asked: bool,
    // A caller the server named without vouching for it: let in with the
    // device password (#673), or waiting for the person's Allow (#1184),
    // and whether the server was asked: shown by name, never vouched
    // (onboard/named_caller.rs)
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_named_caller: Option<crate::onboard::NamedCaller>,
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_named_asked: bool,
    // Privacy mode and blocking input got the defaults of the session's
    // caller (onboard/scam_guard.rs hiding_allowed)
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_hiding_guarded: bool,
    // What that rule switched off, so the caller is told permission=false and
    // its menu drops the control instead of offering one that is refused.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_hid_block_input: bool,
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    nd_hid_privacy_mode: bool,
    // NeoDesk Headless (A282): the account the server vouched the terminal
    // to run as
    nd_shell_run_as: Option<String>,
    /// A session on a managed Mac while nobody is signed in (signed_out.rs)
    #[cfg(target_os = "macos")]
    nd_signed_out: Option<crate::signed_out::Granted>,
    // The device audit file (device_audit.rs)
    nd_audit: NdAudit,
}

/// What the device audit file (device_audit.rs) keeps of a connection.
/// Nothing is made or cloned for it while the file is off.
#[derive(Default)]
struct NdAudit {
    /// The connection's own id in the file, made with its first line.
    id: String,
    /// The servers it came through.
    via: Option<hbb_common::audit::Via>,
    /// When it was let in.
    started: Option<Instant>,
    /// How many connections a tunnel carried.
    connections: Option<u64>,
    /// A refusal was written for it.
    refused: bool,
    /// The reason of the next refusal, where the message doesn't tell it.
    next_refusal: Option<hbb_common::audit::Refusal>,
    /// Its file transfer jobs, written when they end.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    transfers: crate::device_audit::Transfers,
    /// Its terminals that opened and haven't closed.
    terminals: HashSet<i32>,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn nd_audit_operator(
    unattended: Option<&crate::onboard::Unattended>,
    caller: Option<&crate::onboard::Helper>,
    signed_out: Option<&crate::signed_out::Granted>,
) -> (bool, String) {
    match (unattended, caller, signed_out) {
        (_, _, Some(grant)) => (false, grant.helper.clone()),
        (Some(u), _, _) => (true, u.username.clone()),
        (_, Some(helper), _) => (false, helper.name.clone()),
        _ => (false, String::new()),
    }
}

/// Whether the device audit file records anything in this process now:
/// checked before anything is built for it.
#[inline]
fn nd_audit_on() -> bool {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    return crate::device_audit::recording();
    #[allow(unreachable_code)]
    false
}

/// Writes `event` to the device audit file when it is on.
#[inline]
fn nd_audit_emit(event: hbb_common::audit::DeviceEvent) {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    crate::device_audit::emit(event);
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    let _ = event;
}

impl ConnAuditPrimaryAuth {
    /// How the device audit file names this way in: `unattended` when the
    /// server vouched and the device's rule let the caller in without a
    /// click, `server_vouched` for NeoDesk Headless.
    fn let_in(self, unattended: bool, server_vouched: bool) -> hbb_common::audit::LetIn {
        use hbb_common::audit::LetIn;
        match self {
            ConnAuditPrimaryAuth::PermanentPassword => LetIn::PermanentPassword,
            ConnAuditPrimaryAuth::TemporaryPassword => LetIn::OneTimePassword,
            ConnAuditPrimaryAuth::SwitchSides => LetIn::SwitchSides,
            ConnAuditPrimaryAuth::Click if unattended => LetIn::Unattended,
            ConnAuditPrimaryAuth::Click if server_vouched => LetIn::ServerVouched,
            ConnAuditPrimaryAuth::Click => LetIn::Click,
            ConnAuditPrimaryAuth::None => LetIn::Unknown,
        }
    }
}

impl ConnInner {
    pub fn new(id: i32, tx: Option<Sender>, tx_video: Option<Sender>) -> Self {
        Self { id, tx, tx_video }
    }
}

impl Subscriber for ConnInner {
    #[inline]
    fn id(&self) -> i32 {
        self.id
    }

    #[inline]
    fn send(&mut self, msg: Arc<Message>) {
        // Send SwitchDisplay on the same channel as VideoFrame to avoid send order problems.
        let tx_by_video = match &msg.union {
            Some(message::Union::VideoFrame(_)) => true,
            Some(message::Union::Misc(misc)) => match &misc.union {
                Some(misc::Union::SwitchDisplay(_)) => true,
                _ => false,
            },
            _ => false,
        };
        let tx = if tx_by_video {
            self.tx_video.as_mut()
        } else {
            self.tx.as_mut()
        };
        tx.map(|tx| {
            allow_err!(tx.send((Instant::now(), msg)));
        });
    }
}

const TEST_DELAY_TIMEOUT: Duration = Duration::from_secs(1);
const SEC30: Duration = Duration::from_secs(30);
const H1: Duration = Duration::from_secs(3600);
const MILLI1: Duration = Duration::from_millis(1);
const SEND_TIMEOUT_VIDEO: u64 = 12_000;
const SEND_TIMEOUT_OTHER: u64 = SEND_TIMEOUT_VIDEO * 10;

/// How long one send to the peer of `lr` may take. A picture that is late is
/// worth nothing, but a file, a terminal or a tunnel outlasts a break of the
/// network.
fn send_timeout_of(lr: &LoginRequest) -> u64 {
    match lr.union {
        Some(login_request::Union::FileTransfer(_))
        | Some(login_request::Union::Terminal(_))
        | Some(login_request::Union::PortForward(_)) => SEND_TIMEOUT_OTHER,
        _ => SEND_TIMEOUT_VIDEO,
    }
}

/// Why this computer's own lists of addresses keep `ip` out, None when they
/// don't.
fn ip_refusal(ip: std::net::IpAddr) -> Option<Refused> {
    ip_lists::refusal(ip, &Config::get_option(OPTION_IP_BLOCKLIST), &Config::get_option("whitelist"))
}

/// Whether this computer or its organization has rules about addresses.
pub fn has_address_rules() -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::onboard::org_policy_has_ip_rules() {
        return true;
    }
    [OPTION_IP_BLOCKLIST, "whitelist"]
        .iter()
        .any(|option| Config::get_option(option).split(',').any(|entry| !entry.is_empty()))
}

/// Whether a caller at `ip` may connect now, as its login was checked.
fn ip_allowed(ip: std::net::IpAddr) -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::onboard::org_policy_refuses_ip(ip).is_some() {
        return false;
    }
    ip_refusal(ip).is_none()
}

fn id_whitelist_entries() -> Vec<String> {
    Config::get_option(keys::OPTION_ID_WHITELIST)
        .split(',')
        .map(|x| x.trim().to_owned())
        .filter(|x| !x.is_empty())
        .collect()
}

/// The same for the ID the caller logged in with.
fn caller_id_allowed(id: &str) -> bool {
    let whitelist = id_whitelist_entries();
    whitelist.is_empty() || id_whitelist_allows(&whitelist, id)
}

const SESSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether the DRM backend can serve a Wayland login screen here.
///
/// A cold cache probes off-thread; admission still requires a definitive `Available` verdict.
#[cfg(all(target_os = "linux", feature = "drm"))]
fn drm_can_serve_login_screen() -> bool {
    super::drm_capturer::availability_cached() == super::drm_capturer::Availability::Available
}

/// Without the feature nothing can capture a Wayland greeter, so the refusal stands.
#[cfg(all(target_os = "linux", not(feature = "drm")))]
fn drm_can_serve_login_screen() -> bool {
    false
}

/// Whether the caller's sound is played here: only during a voice call the
/// person at this computer accepted.
fn plays_callers_sound(sound_off: bool, voice_calling: bool) -> bool {
    voice_calling && !sound_off
}

/// Whether the #55 rule just switched a control off: it was on, but the rule
/// doesn't allow it. The caller is then told permission=false so its menu drops
/// the control instead of offering one that is refused.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn guard_hides(was_on: bool, allowed: bool) -> bool {
    was_on && !allowed
}

/// Sent to the viewer when a block-on is refused only because this computer has
/// no administrator rights. A whole English sentence, so a viewer too old to
/// know the key still shows it (translate() returns an unknown key unchanged);
/// en.rs maps it to itself so newer viewers can translate it.
#[cfg(any(target_os = "windows", test))]
const BLOCK_INPUT_NEEDS_ADMIN: &str =
    "The remote computer refused to block input. It needs administrator rights there.";

/// What to tell the viewer when turning the block on fails. Keep the system's
/// raw error unless the only reason is missing administrator rights, in which
/// case say that: claiming "needs admin" when the app has admin would be wrong.
#[cfg(any(target_os = "windows", test))]
fn block_on_refused_details(os_error: String, has_admin: bool) -> String {
    if has_admin {
        os_error
    } else {
        BLOCK_INPUT_NEEDS_ADMIN.to_owned()
    }
}

/// Whether a 2FA login's trust key may be kept: only over an encrypted session
/// and only a real trust public key. Otherwise someone who changes the traffic
/// of an unencrypted login could add their own key and be trusted for 90 days
/// (neodeskapp/neodesk#1298).
fn keeps_trusted_key(secured: bool, key: &[u8]) -> bool {
    secured && key.len() == crate::trusted_device::PUBLIC_KEY_LEN
}

/// Whether a message from the caller names one of the `count` displays.
fn is_known_display(display: i32, count: usize) -> bool {
    usize::try_from(display).map_or(false, |display| display < count)
}

impl Connection {
    pub async fn start(
        addr: SocketAddr,
        stream: super::Stream,
        id: i32,
        server: super::ServerPtrWeak,
        meta: super::ConnectionMeta,
        unauthorized: UnauthorizedID,
    ) {
        let super::ConnectionMeta {
            control_permissions,
            controlled_context,
            relay_uuid,
            audit_via,
            is_kcp,
            nd_signed_id,
            nd_caller_handshake,
            nd_takes_turns,
        } = meta;
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let _ = relay_uuid;
        // Android is not supported yet, so we always set control_permissions to None.
        #[cfg(target_os = "android")]
        let control_permissions = None;
        let _raii_id = raii::ConnectionID::new(id);
        let _raii_control_permissions_id =
            raii::ControlPermissionsID::new(id, &control_permissions);
        let salt = Config::get_effective_permanent_password_salt();
        let hash = Hash {
            salt,
            challenge: Config::get_auto_password(6),
            ..Default::default()
        };
        let (tx_from_cm_holder, mut rx_from_cm) = mpsc::unbounded_channel::<ipc::Data>();
        // holding tx_from_cm_holder to avoid cpu burning of rx_from_cm.recv when all sender closed
        let tx_from_cm = tx_from_cm_holder.clone();
        let (tx_to_cm, rx_to_cm) = mpsc::unbounded_channel::<ipc::Data>();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Arc<Message>)>();
        let (tx_video, mut rx_video) = mpsc::unbounded_channel::<(Instant, Arc<Message>)>();
        let (tx_input, _rx_input) = std_mpsc::channel();
        let (tx_from_authed, mut rx_from_authed) = mpsc::unbounded_channel::<ipc::Data>();
        let mut hbbs_rx = crate::hbbs_http::sync::signal_receiver();
        let mut hbbs_open = true;
        let (tx_post_seq, rx_post_seq) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            Self::post_seq_loop(rx_post_seq).await;
        });

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let tx_cloned = tx.clone();
        #[cfg(all(target_os = "windows", feature = "flutter"))]
        let print_notes: Arc<remote_printer::callers::Notes> = Default::default();
        let mut conn = Self {
            inner: ConnInner {
                id,
                tx: Some(tx),
                tx_video: Some(tx_video),
            },
            require_2fa: crate::auth_2fa::get_2fa(None),
            awaiting_2fa: false,
            nd_session_signed_id: nd_signed_id,
            nd_session_caller_handshake: nd_caller_handshake,
            // Defer display enumeration until login succeeds. Monitor login replaces this
            // with the primary index returned with the refreshed display snapshot.
            display_idx: 0,
            stream: StreamSlot(Some(stream)),
            server,
            hash,
            read_jobs: Vec::new(),
            timer: crate::rustdesk_interval(time::interval(SEC30)),
            file_timer: crate::rustdesk_interval(time::interval(SEC30)),
            file_transfer: None,
            view_camera: false,
            terminal: false,
            port_forward_socket: None,
            port_forward_mux: None,
            port_forward_address: "".to_owned(),
            tx_to_cm,
            authorized: false,
            unauthorized_id: Some(unauthorized),
            sent_final_message: false,
            manual_disconnect: false,
            keyboard: Self::permission(keys::OPTION_ENABLE_KEYBOARD, &control_permissions),
            clipboard: Self::permission(keys::OPTION_ENABLE_CLIPBOARD, &control_permissions),
            audio: Self::permission(keys::OPTION_ENABLE_AUDIO, &control_permissions),
            // to-do: make sure is the option correct here
            file: Self::permission(keys::OPTION_ENABLE_FILE_TRANSFER, &control_permissions),
            restart: Self::permission(keys::OPTION_ENABLE_REMOTE_RESTART, &control_permissions),
            recording: Self::permission(keys::OPTION_ENABLE_RECORD_SESSION, &control_permissions),
            block_input: Self::permission(keys::OPTION_ENABLE_BLOCK_INPUT, &control_permissions),
            privacy_mode: Self::permission(keys::OPTION_ENABLE_PRIVACY_MODE, &control_permissions),
            #[cfg(windows)]
            privacy_preparation: None,
            control_permissions,
            last_test_delay: None,
            network_delay: 0,
            lock_after_session_end: false,
            show_remote_cursor: false,
            follow_remote_cursor: false,
            follow_remote_window: false,
            multi_ui_session: false,
            ip: "".to_owned(),
            nd_takes_turns,
            disable_audio: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            enable_file_transfer: false,
            disable_clipboard: false,
            disable_keyboard: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            show_my_cursor: false,
            tx_input,
            video_ack_required: false,
            server_audit_conn: "".to_owned(),
            nd_client_records: false,
            nd_recorded: false,
            server_audit_file: "".to_owned(),
            server_billing_activity: "".to_owned(),
            idle_tracker: None,
            controlled_context,
            lr: Default::default(),
            login_scope: None,
            peer_argb: 0u32,
            session_last_recv_time: None,
            chat_unanswered: false,
            file_transferred: false,
            #[cfg(windows)]
            portable: Default::default(),
            from_switch: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            nd_shown: None,
            #[cfg(feature = "flutter")]
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            nd_switch_asked_here: None,
            audio_sender: None,
            voice_call_request_timestamp: None,
            voice_calling: false,
            options_in_login: None,
            #[cfg(not(any(target_os = "ios")))]
            pressed_modifiers: Default::default(),
            closed: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            start_cm_ipc_para: Some(StartCmIpcPara {
                rx_to_cm,
                tx_from_cm,
            }),
            auto_disconnect_timer: None,
            authed_conn_id: None,
            file_remove_log_control: FileRemoveLogControl::new(id),
            last_supported_encoding: None,
            services_subed: false,
            delayed_read_dir: None,
            #[cfg(target_os = "macos")]
            retina: Retina::default(),
            tx_from_authed,
            #[cfg(all(target_os = "windows", feature = "flutter"))]
            print_offers: remote_printer::callers::Offers::new(print_notes.clone()),
            #[cfg(all(target_os = "windows", feature = "flutter"))]
            print_notes,
            tx_post_seq,
            cm_read_job_ids: HashSet::new(),
            dlp_blocked_recv: HashSet::new(),
            dlp_blocked_send: HashSet::new(),
            terminal_service_id: "".to_owned(),
            terminal_persistent: false,
            scope_violation_messages: HashSet::new(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal_user_token: None,
            terminal_generic_service: None,
            conn_audit_primary_auth: ConnAuditPrimaryAuth::None,
            conn_audit_two_factor: ConnAuditTwoFactor::None,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_relay_uuid: relay_uuid,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_logon_state: None,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_signin_gate: Default::default(),
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_caller: None,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_caller_asked: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_unattended: None,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_unattended_asked: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_named_caller: None,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_named_asked: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_hiding_guarded: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_hid_block_input: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            nd_hid_privacy_mode: false,
            nd_shell_run_as: None,
            #[cfg(target_os = "macos")]
            nd_signed_out: None,
            nd_audit: NdAudit {
                via: audit_via,
                ..Default::default()
            },
        };
        let addr = hbb_common::try_into_v4(addr);
        if !conn.on_open(addr).await {
            conn.closed = true;
            // sleep to ensure msg got received.
            sleep(1.).await;
            return;
        }
        #[cfg(target_os = "android")]
        start_channel(rx_to_cm, tx_from_cm);
        #[cfg(target_os = "android")]
        conn.send_permission(Permission::Keyboard, conn.keyboard)
            .await;
        #[cfg(not(target_os = "android"))]
        if !conn.keyboard {
            conn.send_permission(Permission::Keyboard, false).await;
        }
        if !conn.clipboard {
            conn.send_permission(Permission::Clipboard, false).await;
        }
        if !conn.audio {
            conn.send_permission(Permission::Audio, false).await;
        }
        if !conn.file {
            conn.send_permission(Permission::File, false).await;
        }
        if !conn.restart {
            conn.send_permission(Permission::Restart, false).await;
        }
        if !conn.recording {
            conn.send_permission(Permission::Recording, false).await;
        }
        if !conn.block_input {
            conn.send_permission(Permission::BlockInput, false).await;
        }
        if !conn.privacy_mode {
            conn.send_permission(Permission::PrivacyMode, false).await;
        }
        let mut test_delay_timer =
            crate::rustdesk_interval(time::interval_at(Instant::now(), TEST_DELAY_TIMEOUT));
        let mut last_recv_time = Instant::now();
        let started = Instant::now();

        // The login request says what kind of connection it is and sets the
        // limit for it
        conn.stream.set_send_timeout(SEND_TIMEOUT_VIDEO);

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let input_conn_id = conn.inner.id();
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        std::thread::spawn(move || Self::handle_input(_rx_input, tx_cloned, input_conn_id));
        let mut second_timer = crate::rustdesk_interval(time::interval(Duration::from_secs(1)));

        #[cfg(feature = "unix-file-copy-paste")]
        let rx_clip_holder;
        let mut rx_clip;
        let _tx_clip: mpsc::UnboundedSender<i32>;
        #[cfg(feature = "unix-file-copy-paste")]
        {
            rx_clip_holder = (
                clipboard::get_rx_cliprdr_server(id),
                crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(move || {
                        clipboard::remove_channel_by_conn_id(id);
                    }),
                },
            );
            rx_clip = rx_clip_holder.0.lock().await;
        }
        #[cfg(not(feature = "unix-file-copy-paste"))]
        {
            (_tx_clip, rx_clip) = mpsc::unbounded_channel::<i32>();
        }

        loop {
            tokio::select! {
                // biased; // video has higher priority // causing test_delay_timer failed while transferring big file

                // Both end an unauthorized connection at once, not on the next timer tick:
                // told to go to make room, or past the grace for its authorization. Neither
                // fires once the connection has authorized.
                _ = unauthorized_evicted(&conn.unauthorized_id) => {
                    conn.on_close("Timeout", true).await;
                    break;
                }
                _ = login_deadline(conn.authorized, started) => {
                    // "Timeout" reads "The connection timed out" on the controller
                    conn.send_close_reason_no_retry("Timeout").await;
                    conn.on_close("Timeout", true).await;
                    break;
                }
                Some(data) = rx_from_cm.recv() => {
                    match data {
                        ipc::Data::Authorize => {
                            // In quick support a click lets in only a caller
                            // the server vouched for (A271)
                            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                            if !crate::onboard::click_may_let_in(conn.nd_caller.is_some()) {
                                log::warn!("Quick support: a click can't let in a caller the server did not vouch for");
                                continue;
                            }
                            conn.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::Click);
                            conn.require_2fa.take();
                            if !conn.send_logon_response_and_keep_alive().await {
                                break;
                            }
                            if conn.is_port_forward() {
                                break;
                            }
                        }
                        ipc::Data::Close => {
                            conn.chat_unanswered = false; // seen
                            conn.file_transferred = false; //seen
                            conn.manual_disconnect = true;
                            conn.send_close_reason_no_retry("").await;
                            conn.on_close("connection manager", true).await;
                            break;
                        }
                        // The connection manager's window went away rather than a person
                        // disconnecting this peer. End the session exactly as above, but do not
                        // send the manual close reason: it is the one thing that stops the peer
                        // from retrying, and on a logout the retry is the whole point - it is
                        // what puts the peer back on the login screen a moment later.
                        #[cfg(target_os = "linux")]
                        ipc::Data::CmWindowClosed => {
                            conn.chat_unanswered = false; // seen
                            conn.file_transferred = false; //seen
                            conn.on_close("connection manager window closed", true).await;
                            break;
                        }
                        ipc::Data::CmErr(e) => {
                            if e != "expected" {
                                // cm closed before connection
                                conn.on_close(&format!("connection manager error: {}", e), false).await;
                                break;
                            }
                        }
                        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                        ipc::Data::DeviceAuditWriteJob { id, result, files, bytes } => {
                            // What the connection manager wrote of a job the
                            // peer sent: this side's result
                            conn.nd_audit_transfer_end(
                                true,
                                id,
                                crate::device_audit::write_result(result),
                                Some(files),
                                Some(bytes),
                            );
                        }
                        ipc::Data::ChatMessage{text} => {
                            // The person's own line, for the quick support end screen
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            crate::onboard::note_chat_from_here(&text);
                            let mut misc = Misc::new();
                            misc.set_chat_message(ChatMessage {
                                text,
                                ..Default::default()
                            });
                            let mut msg_out = Message::new();
                            msg_out.set_misc(misc);
                            conn.send(msg_out).await;
                            conn.chat_unanswered = false;
                        }
                        ipc::Data::SwitchPermission{name, enabled} => {
                            if enabled && crate::cm_switch_blocked_by_server(
                                conn.control_permissions.as_ref().map(|cp| cp.permissions),
                                &name,
                            ) {
                                // The server turned this permission off for the session; the
                                // connection manager's switch flips back.
                                log::info!("Permission {} stays off: the server turned it off for this session", name);
                                conn.send_to_cm(ipc::Data::SwitchPermission { name, enabled: false });
                                continue;
                            }
                            if enabled && Self::org_policy_blocks_switch(&name) {
                                log::info!("Permission {} stays off: the organization's policy turned it off", name);
                                conn.send_to_cm(ipc::Data::SwitchPermission { name, enabled: false });
                                continue;
                            }
                            // A pending session only records keyboard, clipboard and file; the
                            // clipboard services start once it is approved (try_sub_monitor_services).
                            let effect = super::permission_switch::switch_effect(
                                &name,
                                conn.authorized,
                                conn.is_remote(),
                            );
                            if effect == super::permission_switch::SwitchEffect::Ignore {
                                continue;
                            }
                            log::info!("Change permission {} -> {}", name, enabled);
                            if &name == "keyboard" {
                                conn.keyboard = enabled;
                                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                                if !enabled && conn.authorized {
                                    conn.tx_input.send(MessageInput::ReleaseKeys).ok();
                                }
                                conn.send_permission(Permission::Keyboard, enabled).await;
                                conn.apply_switch_subscriptions(&name, effect);
                            } else if &name == "clipboard" {
                                conn.clipboard = enabled;
                                conn.send_permission(Permission::Clipboard, enabled).await;
                                conn.apply_switch_subscriptions(&name, effect);
                            } else if &name == "audio" {
                                conn.audio = enabled;
                                conn.send_permission(Permission::Audio, enabled).await;
                                if conn.authorized {
                                    if let Some(s) = conn.server.upgrade() {
                                        if conn.is_authed_view_camera_conn() {
                                            if conn.voice_calling || !conn.audio_enabled() {
                                                s.write().unwrap().subscribe(
                                                    super::audio_service::NAME,
                                                    conn.inner.clone(), conn.audio_enabled());
                                            }
                                        } else {
                                            s.write().unwrap().subscribe(
                                                super::audio_service::NAME,
                                                conn.inner.clone(), conn.audio_enabled());
                                        }
                                    }
                                }
                            } else if &name == "file" {
                                conn.file = enabled;
                                conn.send_permission(Permission::File, enabled).await;
                                #[cfg(feature = "unix-file-copy-paste")]
                                if !enabled {
                                    conn.try_empty_file_clipboard();
                                }
                                conn.apply_switch_subscriptions(&name, effect);
                            } else if &name == "restart" {
                                conn.restart = enabled;
                                conn.send_permission(Permission::Restart, enabled).await;
                            } else if &name == "recording" {
                                conn.recording = enabled;
                                conn.send_permission(Permission::Recording, enabled).await;
                            } else if &name == "block_input" {
                                conn.block_input = enabled;
                                conn.send_permission(Permission::BlockInput, enabled).await;
                            } else if &name == "privacy_mode" {
                                #[cfg(windows)]
                                if !enabled {
                                    conn.privacy_preparation = None;
                                }
                                // Keep permission state and runtime state consistent:
                                // when revoking the permission, try to leave privacy mode first.
                                // Otherwise we could end up in an inconsistent state where
                                // permission looks disabled while privacy mode is still active.
                                if !enabled && privacy_mode::is_in_privacy_mode() {
                                    if let Some(conn_id) = privacy_mode::get_privacy_mode_conn_id() {
                                        if conn_id == conn.inner.id() {
                                            let impl_key =
                                                privacy_mode::get_cur_impl_key().unwrap_or_default();
                                            let turn_off_res =
                                                privacy_mode::turn_off_privacy(conn_id, None);
                                            match turn_off_res {
                                                Some(Ok(_)) => {
                                                    let msg_out = crate::common::make_privacy_mode_msg(
                                                        back_notification::PrivacyModeState::PrvOffByPeer,
                                                        impl_key.clone(),
                                                    );
                                                    conn.send(msg_out).await;
                                                }
                                                _ => {
                                                    let msg_out = Self::turn_off_privacy_result_to_msg(
                                                        turn_off_res,
                                                        impl_key,
                                                    );
                                                    conn.send(msg_out).await;
                                                    // Turn-off failed, so revert CM's optimistic toggle
                                                    // and keep the previous permission value.
                                                    conn.send_to_cm(ipc::Data::SwitchPermission {
                                                        name: "privacy_mode".to_owned(),
                                                        enabled: conn.privacy_mode,
                                                    });
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }
                                conn.privacy_mode = enabled;
                                conn.send_permission(Permission::PrivacyMode, enabled).await;
                            }
                        }
                        ipc::Data::RawMessage(bytes) => {
                            allow_err!(conn.stream.send_raw(bytes).await);
                        }
                        #[cfg(target_os = "windows")]
                        ipc::Data::ClipboardFile(clip) => {
                            // Only an approved remote desktop session gets it
                            let Some(clip) = super::permission_switch::clipboard_file_for_peer(
                                conn.authorized,
                                conn.is_remote(),
                                clip,
                            ) else {
                                continue;
                            };
                            match clip {
                                clipboard::ClipboardFile::Files { files } => {
                                    let files = files.into_iter().map(|(f, s)| {
                                        (f, s as i64)
                                    }).collect::<Vec<_>>();
                                    conn.post_file_audit(
                                        FileAuditType::RemoteSend,
                                        "",
                                        files,
                                        json!({}),
                                    );
                                }
                                _ => {
                                    let clip = crate::clipboard_file::clear_file_size_flags_for_old_peer(
                                        clip,
                                        hbb_common::get_version_number(&conn.lr.version),
                                    );
                                    allow_err!(conn.stream.send(&clip_2_msg(clip)).await);
                                }
                            }
                        }
                        ipc::Data::PrivacyModeState((_, state, impl_key)) => {
                            #[cfg(windows)]
                            conn.privacy_preparation.take();
                            let msg_out = match state {
                                privacy_mode::PrivacyModeState::OffSucceeded => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffSucceeded,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffByPeer => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffByPeer,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffUnknown => {
                                     crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffUnknown,
                                        impl_key,
                                    )
                                }
                            };
                            conn.send(msg_out).await;
                        }
                        #[cfg(windows)]
                        ipc::Data::DataPortableService(ipc::DataPortableService::RequestStart) => {
                            if let Err(e) = portable_client::start_portable_service(portable_client::StartPara::Direct) {
                                log::error!("Failed to start portable service from cm: {:?}", e);
                                if !portable_client::is_starting() {
                                    conn.send_to_cm(ipc::Data::DataPortableService(
                                        ipc::DataPortableService::CmElevationFailed,
                                    ));
                                }
                            }
                        }
                        #[cfg(feature = "flutter")]
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        ipc::Data::SwitchSidesBack => {
                            if super::switch_sides::clicked_here(get_time(), remote_click_time()) {
                                conn.nd_switch_asked_here = Some(Instant::now());
                            }
                            let mut misc = Misc::new();
                            misc.set_switch_back(SwitchBack::default());
                            let mut msg = Message::new();
                            msg.set_misc(misc);
                            conn.send(msg).await;
                        }
                        ipc::Data::VoiceCallResponse(accepted) => {
                            conn.handle_voice_call(accepted).await;
                        }
                        ipc::Data::CloseVoiceCall(_reason) => {
                            log::debug!("Close the voice call from the ipc.");
                            conn.close_voice_call().await;
                            // Notify the peer that we closed the voice call.
                            let msg = new_voice_call_request(false);
                            conn.send(msg).await;
                        }
                        ipc::Data::ReadJobInitResult { id, file_num, include_hidden, conn_id, result } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_read_job_init_result(id, file_num, include_hidden, result).await;
                            }
                        }
                        ipc::Data::FileBlockFromCM { id, file_num, data, compressed, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_block_from_cm(id, file_num, data, compressed).await;
                                // Cancelled jobs also release their outstanding slots.
                                conn.send_to_cm(ipc::Data::FileBlockConsumed);
                            }
                        }
                        ipc::Data::FileReadDone { id, file_num, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_read_done(id, file_num).await;
                            }
                        }
                        ipc::Data::FileReadError { id, file_num, err, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_read_error(id, file_num, err).await;
                            }
                        }
                        ipc::Data::FileReadSkipped { id, file_num, err, conn_id } => {
                            if conn_id == conn.inner.id() && conn.cm_read_job_ids.contains(&id) {
                                conn.send(fs::new_skip_error(id, err, file_num)).await;
                            }
                        }
                        ipc::Data::FileDigestFromCM { id, file_num, last_modified, file_size, is_resume, content_hash, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_digest_from_cm(id, file_num, last_modified, file_size, is_resume, content_hash).await;
                            }
                        }
                        ipc::Data::AllFilesResult { id, conn_id, path, result } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_all_files_result(id, path, result).await;
                            }
                        }
                        _ => {}
                    }
                },
                res = conn.stream.next() => {
                    if let Some(res) = res {
                        match res {
                            Err(err) => {
                                conn.on_close(&err.to_string(), true).await;
                                break;
                            },
                            Ok(bytes) => {
                                last_recv_time = Instant::now();
                                conn.session_last_recv_time.as_mut().map(|t| *t.lock().unwrap() = Instant::now());
                                if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                                    if !conn.on_message(msg_in).await {
                                        break;
                                    }
                                    if conn.port_forward_socket.is_some() && conn.authorized {
                                        log::info!("Port forward, last_test_delay is none: {}", conn.last_test_delay.is_none());
                                        // Avoid TestDelay reply injection into rdp data stream
                                        if conn.last_test_delay.is_none() {
                                            break;
                                        }
                                    }
                                    // These keep the message channel, a late answer does no harm
                                    if conn.port_forward_mux.is_some() && conn.authorized {
                                        break;
                                    }
                                }
                            }
                        }
                    } else {
                        conn.on_close("Reset by the peer", true).await;
                        break;
                    }
                },
                _ = conn.file_timer.tick() => {
                    if !conn.read_jobs.is_empty() {
                        conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), fs::serialize_transfer_jobs(&conn.read_jobs))));
                        match fs::handle_read_jobs_finished(&mut conn.read_jobs, &mut conn.stream).await {
                            Ok((log, ended)) => {
                                for job in ended {
                                    let result = if job.error.is_some() {
                                        hbb_common::audit::TransferResult::Failed
                                    } else {
                                        hbb_common::audit::TransferResult::Done
                                    };
                                    conn.nd_audit_transfer_end(false, job.id, result, Some(job.files as u64), Some(job.bytes));
                                }
                                if !log.is_empty() {
                                    conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), log)));
                                }
                            }
                            Err(err) =>  {
                                conn.on_close(&err.to_string(), true).await;
                                break;
                            }
                        }
                    } else {
                        conn.file_timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));
                    }
                }
                received = hbbs_rx.recv(), if hbbs_open => {
                    if matches!(received, Err(broadcast::error::RecvError::Closed)) {
                        hbbs_open = false;
                    }
                    if let Some(why) = end_after_receive(received, id, admitted_by_permanent_password(id), permanent_password_refused()) {
                        let (text, reason) = end_texts(why);
                        // Ended on purpose, by the web console or the server's decision:
                        // the reason has to reach the peer (server/close_wait.rs)
                        conn.manual_disconnect = true;
                        conn.send_close_reason_no_retry(text).await;
                        conn.on_close(reason, true).await;
                        break;
                    }
                }
                Some((instant, value)) = rx_video.recv() => {
                    if !conn.video_ack_required {
                        if let Some(message::Union::VideoFrame(vf)) = &value.union {
                            video_service::notify_video_frame_fetched(vf.display as usize, id, Some(instant.into()));
                        }
                    }
                    if let Err(err) = conn.stream.send(&value as &Message).await {
                        conn.on_close(&err.to_string(), true).await;
                        break;
                    }
                },
                Some((instant, value)) = rx.recv() => {
                    // A terminal whose shell ended closes in the audit file
                    if let Some(message::Union::TerminalResponse(r)) = &value.union {
                        conn.nd_audit_terminal_response(r);
                    }
                    let latency = instant.elapsed().as_millis() as i64;
                    #[allow(unused_mut)]
                    let mut msg = value;

                    if latency > 1000 {
                        match &msg.union {
                            Some(message::Union::AudioFrame(_)) => {
                                // log::info!("audio frame latency {}", instant.elapsed().as_secs_f32());
                                continue;
                            }
                            _ => {}
                        }
                    }
                    match &msg.union {
                        Some(message::Union::Misc(m)) => {
                            match &m.union {
                                Some(misc::Union::StopService(_)) => {
                                    conn.manual_disconnect = true;
                                    conn.send_close_reason_no_retry("").await;
                                    conn.on_close("stop service", false).await;
                                    break;
                                }
                                _ => {},
                            }
                        }
                        Some(message::Union::PeerInfo(_pi)) => {
                            conn.refresh_video_display(None);
                            #[cfg(target_os = "macos")]
                            conn.retina.set_displays(&_pi.displays);
                        }
                        Some(message::Union::CursorPosition(pos)) => {
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            {
                                if conn.follow_remote_cursor {
                                    conn.handle_cursor_switch_display(pos.clone()).await;
                                }
                            }
                            #[cfg(target_os = "macos")]
                            if let Some(new_msg) = conn.retina.on_cursor_pos(&pos, conn.display_idx) {
                                msg = Arc::new(new_msg);
                            }
                        }
                        Some(message::Union::MultiClipboards(_multi_clipboards)) => {
                            #[cfg(not(target_os = "ios"))]
                            if let Some(msg_out) = crate::clipboard::get_msg_if_not_support_multi_clip(&conn.lr.version, &conn.lr.my_platform, _multi_clipboards) {
                                if let Err(err) = conn.stream.send(&msg_out).await {
                                    conn.on_close(&err.to_string(), true).await;
                                    break;
                                }
                                continue;
                            }
                        }
                        _ => {}
                    }

                    let msg: &Message = &msg;
                    if let Err(err) = conn.stream.send(msg).await {
                        conn.on_close(&err.to_string(), true).await;
                        break;
                    }
                },
                Some(data) = rx_from_authed.recv() => {
                    match data {
                        // Another session has turned privacy mode on
                        ipc::Data::Close => {
                            conn.send(crate::common::make_privacy_mode_msg(
                                back_notification::PrivacyModeState::PrvOnByOther,
                                String::new(),
                            )).await;
                            conn.on_close("privacy mode of another session", false).await;
                            break;
                        }
                        #[cfg(windows)]
                        ipc::Data::PrivacyModeState((_, privacy_mode::PrivacyModeState::OffUnknown, impl_key)) => {
                            if privacy_mode::get_cur_impl_key().as_deref() == Some(impl_key.as_str()) {
                                conn.privacy_preparation = None;
                                conn.send(crate::common::make_privacy_mode_msg(
                                    back_notification::PrivacyModeState::PrvOffUnknown,
                                    impl_key,
                                )).await;
                            }
                        }
                        #[cfg(all(target_os = "windows", feature = "flutter"))]
                        ipc::Data::PrinterData(data) => {
                            if Self::permission(keys::OPTION_ENABLE_REMOTE_PRINTER, &conn.control_permissions) {
                                conn.send_printer_request(data).await;
                            } else {
                                conn.print_notes.done(data.len());
                                conn.send_remote_printing_disallowed().await;
                            }
                        }
                        // A chat line from the quick support screen, which runs in this process.
                        ipc::Data::ChatMessage { text } => {
                            let mut misc = Misc::new();
                            misc.set_chat_message(ChatMessage {
                                text,
                                ..Default::default()
                            });
                            let mut msg_out = Message::new();
                            msg_out.set_misc(misc);
                            conn.send(msg_out).await;
                            conn.chat_unanswered = false;
                        }
                        ipc::Data::RecordingStopped(reason) => {
                            conn.send_close_reason_no_retry(&reason).await;
                            conn.on_close("recording stopped", true).await;
                            break;
                        }
                        _ => {}
                    }
                }
                _ = second_timer.tick() => {
                    conn.nd_sync_recorded();
                    #[cfg(target_os = "macos")]
                    if conn.nd_signed_out.as_ref().map_or(false, crate::signed_out::over) {
                        conn.send_close_reason_no_retry("Somebody signed in on this Mac, so this session ended.").await;
                        conn.on_close("somebody signed in", false).await;
                        break;
                    }
                    #[cfg(windows)]
                    conn.portable_check();
                    #[cfg(all(target_os = "windows", feature = "flutter"))]
                    {
                        let jobs = &conn.read_jobs;
                        conn.print_offers.tidy(|id| jobs.iter().any(|job| job.id() == id), std::time::Instant::now());
                    }
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    conn.nd_send_logon_state().await;
                    #[cfg(windows)]
                    if let Some((impl_key, _)) = conn.privacy_preparation.as_ref() {
                        let impl_key = impl_key.clone();
                        conn.turn_on_privacy(impl_key).await;
                    }
                    raii::AuthedConnID::check_wake_lock_on_setting_changed();
                    if !conn.read_jobs.is_empty() || !conn.cm_read_job_ids.is_empty() {
                        conn.note_remote_activity();
                    }
                    conn.check_idle();
                    if let Some((instant, minute)) = conn.auto_disconnect_timer.as_ref() {
                        if instant.elapsed().as_secs() > minute * 60 {
                            conn.send_close_reason_no_retry("Connection failed due to inactivity").await;
                            conn.on_close("auto disconnect", true).await;
                            break;
                        }
                    }
                    conn.file_remove_log_control.on_timer().drain(..).map(|x| conn.send_to_cm(x)).count();
                    #[cfg(feature = "hwcodec")]
                    conn.update_supported_encoding();
                }
                _ = test_delay_timer.tick() => {
                    if last_recv_time.elapsed() >= SEC30 {
                        conn.on_close("Timeout", true).await;
                        break;
                    }
                    // The control end will jump out of the loop after receiving LoginResponse and will not reply to the TestDelay
                    if conn.last_test_delay.is_none() && !(conn.port_forward_socket.is_some() && conn.authorized) {
                        conn.last_test_delay = Some(Instant::now());
                        let mut msg_out = Message::new();
                        msg_out.set_test_delay(TestDelay{
                            last_delay: conn.network_delay,
                            target_bitrate: video_service::VIDEO_QOS.lock().unwrap().bitrate(),
                            ..Default::default()
                        });
                        conn.send(msg_out.into()).await;
                    }
                    if conn.is_authed_remote_conn() || conn.view_camera {
                        if let Some(last_test_delay) = conn.last_test_delay {
                            video_service::VIDEO_QOS.lock().unwrap().user_delay_response_elapsed(id, last_test_delay.elapsed().as_millis());
                        }
                    }
                }
                clip_file = rx_clip.recv() => match clip_file {
                    Some(_clip) => {
                        #[cfg(feature = "unix-file-copy-paste")]
                        if crate::is_support_file_copy_paste(&conn.lr.version)
                        {
                            conn.handle_file_clip(_clip).await;
                        }
                    }
                    None => {
                        //
                    }
                },
            }
        }

        #[cfg(feature = "unix-file-copy-paste")]
        {
            conn.try_empty_file_clipboard();
        }

        if let Some(video_privacy_conn_id) = privacy_mode::get_privacy_mode_conn_id() {
            if video_privacy_conn_id == id {
                let _ = Self::turn_off_privacy_to_msg(id, String::new());
            }
        }
        video_service::notify_video_frame_fetched_by_conn_id(id, None);
        // The tunnel keeps the connection's own receiver of the device's
        // session ends: a new one would miss an end sent during the switch
        if let Err(err) = conn.try_port_forward_loop(&mut rx_from_cm, &mut hbbs_rx).await {
            conn.on_close(&err.to_string(), false).await;
            raii::AuthedConnID::check_remove_session(conn.inner.id(), conn.session_key());
        }

        let mut audit = json!({
            "action": "close",
        });
        if let Some(connections) = conn.nd_audit.connections {
            audit["connections"] = json!(connections);
        }
        conn.post_conn_audit(audit);
        if let Some(s) = conn.server.upgrade() {
            let mut s = s.write().unwrap();
            s.remove_connection(&conn.inner);
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            try_stop_record_cursor_pos();
        }
        conn.on_close("End", true).await;
        log::info!("#{} connection loop exited", id);
        // The last message has to reach the peer before the transport goes:
        // release the session first, then wait for the peer to close
        let close_timeout = super::close_wait::peer_close_timeout(
            conn.sent_final_message,
            is_kcp,
            conn.manual_disconnect,
            conn.authorized,
        );
        // A declined pending session keeps its admission place while it waits
        let unauthorized = conn.unauthorized_id.take();
        let stream = conn.stream.take();
        drop(conn);
        drop(_raii_control_permissions_id);
        drop(_raii_id);
        Self::wait_then_close(stream, close_timeout, unauthorized).await;
    }

    /// The end of a connection whose session is already released: with a
    /// last message out, waits up to `timeout` for the peer to close before
    /// the transport goes, so the message reaches it. A declined pending
    /// session keeps `unauthorized` meanwhile and gives it up at once to a
    /// newer connection.
    async fn wait_then_close(
        stream: Option<super::Stream>,
        timeout: Option<Duration>,
        unauthorized: Option<UnauthorizedID>,
    ) {
        if let (Some(timeout), Some(mut stream)) = (timeout, stream) {
            tokio::select! {
                _ = wait_for_peer_close(&mut stream, timeout) => {}
                _ = unauthorized_evicted(&unauthorized) => {}
            }
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn handle_input(receiver: std_mpsc::Receiver<MessageInput>, tx: Sender, conn_id: i32) {
        let mut block_input_mode = false;
        set_input_conn(conn_id);
        #[cfg(windows)]
        let mut sent_keys = false;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            rdev::set_mouse_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
            rdev::set_keyboard_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
        }
        #[cfg(target_os = "macos")]
        reset_input_ondisconn();
        loop {
            match receiver.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(v) => match v {
                    MessageInput::Mouse(mouse_input) => {
                        // A click that waited in this queue still counts as a click
                        // for the connection manager (checkClickTime), when it is
                        // made and after
                        let _typing = is_button_event(&mouse_input.msg).then(|| {
                            CLICK_TIME.store(get_time(), Ordering::SeqCst);
                            RemoteInputGuard::new()
                        });
                        handle_mouse(
                            &mouse_input.msg,
                            mouse_input.conn_id,
                            mouse_input.username,
                            mouse_input.argb,
                            mouse_input.simulate,
                            mouse_input.show_cursor,
                        );
                    }
                    MessageInput::Key((mut msg, press)) => {
                        #[cfg(windows)]
                        {
                            sent_keys = true;
                        }
                        // Set the press state to false, use `down` only in `handle_key()`.
                        msg.press = false;
                        if press {
                            msg.down = true;
                        }
                        // Counted when it is typed, not only when it arrived: a key
                        // that waited in this queue still counts as a click for the
                        // connection manager (checkClickTime)
                        CLICK_TIME.store(get_time(), Ordering::SeqCst);
                        // ...and again once typed, also after a long text
                        let _typing = RemoteInputGuard::new();
                        handle_key(&msg);
                        if press {
                            msg.down = false;
                            handle_key(&msg);
                        }
                    }
                    MessageInput::Pointer((msg, id)) => {
                        handle_pointer(&msg, id);
                    }
                    MessageInput::ReleaseKeys => {
                        release_conn_keys(conn_id);
                        #[cfg(windows)]
                        if sent_keys {
                            crate::portable_service::client::release_keys(true);
                        }
                    }
                    MessageInput::BlockOn | MessageInput::BlockOff => {
                        use back_notification::BlockInputState::*;
                        let on = matches!(v, MessageInput::BlockOn);
                        #[allow(unused_mut)]
                        let (ok, mut details) = crate::platform::block_input(on);
                        if ok {
                            block_input_mode = on;
                        }
                        // The raw OS error ("Access is denied") doesn't tell the
                        // viewer what to do. On Windows, replace it with a clear
                        // sentence only when the block was refused for lack of
                        // administrator rights.
                        #[cfg(target_os = "windows")]
                        if on && !ok {
                            let has_admin = crate::platform::is_root()
                                || crate::platform::is_elevated(None).unwrap_or(false);
                            details = block_on_refused_details(details, has_admin);
                        }
                        let state = match (on, ok) {
                            (true, true) => BlkOnSucceeded,
                            (false, true) => BlkOffSucceeded,
                            (true, false) => BlkOnFailed,
                            (false, false) => BlkOffFailed,
                        };
                        Self::send_block_input_state(&tx, state, details);
                    }
                },
                Err(err) => {
                    if block_input_mode {
                        let _ = crate::platform::block_input(true);
                    }
                    if std_mpsc::RecvTimeoutError::Disconnected == err {
                        break;
                    }
                }
            }
        }
        // The connection is gone: a key it held down stays pressed no longer
        release_conn_keys(conn_id);
        // The capture helper holds the keys it typed itself, for all sessions
        // together: only a session that typed lets go of them
        #[cfg(windows)]
        if sent_keys {
            crate::portable_service::client::release_keys(true);
        }
        #[cfg(target_os = "linux")]
        clear_remapped_keycode();
        log::debug!("Input thread exited");
    }

    async fn post_seq_loop(mut rx: mpsc::UnboundedReceiver<(String, Value)>) {
        while let Some((url, v)) = rx.recv().await {
            allow_err!(super::audit_outbox::post(url, v).await);
        }
        log::debug!("post_seq_loop exited");
    }

    async fn try_port_forward_loop(
        &mut self,
        rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
        hbbs_rx: &mut hbb_common::tokio::sync::broadcast::Receiver<(Vec<i32>, crate::hbbs_http::sync::EndWhy)>,
    ) -> ResultType<()> {
        let id = self.inner.id;
        if let Some((mux, queue)) = self.port_forward_mux.take() {
            if !self.authorized {
                return Ok(());
            }
            let by_permanent_password = admitted_by_permanent_password(id);
            let password = Config::get_local_permanent_password_storage_and_salt();
            let addr = self.ip.parse().ok();
            let (permissions, caller) = (self.control_permissions.clone(), self.lr.my_id.clone());
            let ended = run_shared_tunnel(
                SharedTunnel {
                    stream: &mut self.stream,
                    mux,
                    queue,
                    timer: &mut self.timer,
                    session: (id, by_permanent_password),
                    connections: &mut self.nd_audit.connections,
                },
                rx_from_cm,
                hbbs_rx,
                permanent_password_refused,
                || {
                    by_permanent_password
                        && Config::get_local_permanent_password_storage_and_salt() != password
                },
                || {
                    if !Self::permission(keys::OPTION_ENABLE_TUNNEL, &permissions) {
                        Some("No permission of IP tunneling")
                    } else if !addr.map_or(true, |addr| ip_allowed(addr)) {
                        Some("Your ip is blocked by the peer")
                    } else if !caller_id_allowed(&caller) {
                        Some("Your ID is blocked by the peer")
                    } else {
                        None
                    }
                },
            )
            .await;
            return ended;
        }
        if self.authorized && self.port_forward_socket.is_some() {
            self.nd_audit.connections = Some(1);
        }
        run_tunnel(
            Tunnel {
                stream: &mut self.stream,
                socket: &mut self.port_forward_socket,
                timer: &mut self.timer,
                authorized: self.authorized,
                frames: self.lr.port_forward().nd_frames,
                id,
                admitted_by_permanent_password: admitted_by_permanent_password(id),
            },
            rx_from_cm,
            hbbs_rx,
            permanent_password_refused,
        )
        .await
    }

    async fn send_permission(&mut self, permission: Permission, enabled: bool) {
        let mut misc = Misc::new();
        misc.set_permission_info(PermissionInfo {
            permission: permission.into(),
            enabled,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(msg_out).await;
    }

    async fn check_privacy_mode_on(&mut self) -> bool {
        if privacy_mode::is_in_privacy_mode() {
            self.send_login_error_before_close("Someone turns on privacy mode, exit")
                .await;
            false
        } else {
            true
        }
    }

    async fn check_whitelist(&mut self, addr: &SocketAddr) -> bool {
        let refused = ip_refusal(addr.ip());
        // The organization's IP ranges (NeoDesk), with the same message,
        // which the RustDesk apps show in their language
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let refused = refused.or_else(|| crate::onboard::org_policy_refuses_ip(addr.ip()));
        let Some(refused) = refused else {
            return true;
        };
        log::info!("#{} Refused {}: {refused:?} by the lists of addresses", self.inner.id, addr.ip());
        self.send_login_error("Your ip is blocked by the peer").await;
        let alarm = match refused {
            Refused::Blocked => AlarmAuditType::IpBlocked,
            Refused::NotAllowed => AlarmAuditType::IpWhitelist,
        };
        self.post_alarm_audit(alarm, json!({ "ip": addr.ip() }));
        false
    }

    async fn check_id_whitelist(&mut self) -> bool {
        let id_whitelist = id_whitelist_entries();
        if id_whitelist.is_empty() {
            return true;
        }
        // Limit before matching, or a match returning early would never touch the counter and
        // leave enumeration unthrottled. Not cleared here: `my_id` is self-reported, so that
        // would let anyone holding one allowed id reset the budget between probes.
        self.decay_id_whitelist_failures();
        let (failure, res) = self.check_failure(FAILURE_IDX_ID_WHITELIST).await;
        if !res {
            // check_failure sent the error, and here the connection closes;
            // its other callers keep the connection open
            self.sent_final_message = true;
            return false;
        }
        if id_whitelist_allows(&id_whitelist, &self.lr.my_id) {
            return true;
        }
        self.update_failure(failure, false, FAILURE_IDX_ID_WHITELIST);
        self.send_login_error_before_close("Your ID is blocked by the peer")
            .await;
        self.post_alarm_audit(
            AlarmAuditType::IdWhitelist,
            json!({ "id": self.lr.my_id.clone(), "ip": self.ip.clone(), "name": self.lr.my_name.clone() }),
        );
        false
    }

    // What `check_failure` consults: the source address, plus shared IPv6 prefixes.
    fn failure_keys(&self) -> Vec<String> {
        let mut keys = vec![self.failure_ip()];
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            keys.extend([p64, p56, p48]);
        }
        keys
    }

    // The source address among them.
    fn failure_ip(&self) -> String {
        super::login_turns::key(&self.ip, self.nd_takes_turns)
    }

    // Only this connection's own keys, so it stays O(1) instead of scanning the map.
    fn decay_id_whitelist_failures(&self) {
        decay_stale_failures(
            &mut LOGIN_FAILURES[FAILURE_IDX_ID_WHITELIST].lock().unwrap(),
            &self.failure_keys(),
            (get_time() / 60_000) as i32,
            ID_WHITELIST_FAILURE_DECAY_MINUTES,
        );
    }

    // Not `update_failure(.., true, ..)`: it no-ops when the peer's own address has no entry,
    // normal on IPv6, leaving the shared prefixes that are what actually block it.
    fn clear_id_whitelist_failures(&self) {
        clear_failures(
            &mut LOGIN_FAILURES[FAILURE_IDX_ID_WHITELIST].lock().unwrap(),
            &self.failure_keys(),
        );
    }

    async fn on_open(&mut self, addr: SocketAddr) -> bool {
        log::debug!("#{} Connection opened from {}.", self.inner.id, addr);
        // Known before any check, so a refusal names the observed address
        self.ip = addr.ip().to_string();
        if !self.check_whitelist(&addr).await {
            return false;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if crate::is_server() && Config::get_option("allow-only-conn-window-open") == "Y" {
            if !crate::check_process("", !crate::platform::is_root()) {
                self.send_login_error("The main window is not open").await;
                return false;
            }
        }
        self.ip = addr.ip().to_string();
        let mut msg_out = Message::new();
        msg_out.set_hash(self.hash.clone());
        self.send(msg_out).await;
        self.get_api_server();
        let mut audit = json!({
            "ip": addr.ip(),
            "action": "new",
        });
        if let Some(audit_ref) = self.conn_audit_ref() {
            audit["conn_audit_ref"] = json!(audit_ref);
        }
        self.post_conn_audit(audit);
        true
    }

    fn get_api_server(&mut self) {
        self.server_audit_conn = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "conn".to_owned(),
        );
        self.server_audit_file = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "file".to_owned(),
        );
        self.server_billing_activity = crate::get_custom_api_endpoint(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "billing/activity",
        );
    }

    fn note_remote_activity(&mut self) {
        let report = self
            .idle_tracker
            .as_mut()
            .and_then(|t| t.on_activity(Instant::now()));
        if let Some(report) = report {
            self.post_billing_activity(report);
        }
    }

    fn check_idle(&mut self) {
        let report = self
            .idle_tracker
            .as_mut()
            .and_then(|t| t.on_tick(Instant::now()));
        if let Some(report) = report {
            self.post_billing_activity(report);
        }
    }

    fn post_billing_activity(&self, report: IdleReport) {
        if self.server_billing_activity.is_empty() {
            return;
        }
        #[allow(unused_mut)]
        let mut v = json!({
            "id": Config::get_id(),
            "uuid": crate::encode64(hbb_common::get_uuid()),
            "peer_id": self.lr.my_id,
            "session_id": self.lr.session_id,
            "conn_id": self.inner.id,
            "state": report.state(),
            "idle_seconds": report.idle_seconds(),
        });
        // The relay names the billed session: a controller with a desktop and
        // a file transfer open has one per connection, and they go idle apart
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        if let Some(relay_uuid) = self.nd_relay_uuid.as_deref() {
            v["relay_uuid"] = json!(relay_uuid);
        }
        allow_err!(self
            .tx_post_seq
            .send((self.server_billing_activity.clone(), v)));
    }

    fn conn_audit_ref(&self) -> Option<&str> {
        let audit_ref = self
            .controlled_context
            .as_ref()
            .map(|c| c.conn_audit_ref.as_str())?;
        if audit_ref.is_empty() {
            None
        } else {
            Some(audit_ref)
        }
    }

    /// The connection as the device audit file names it. What the peer
    /// sent is cut to the line's limits before it is cloned.
    fn nd_audit_session(&mut self) -> hbb_common::audit::Session {
        use hbb_common::audit::{clip, Peer, Route, Session, Via, MAX_VALUE};
        if self.nd_audit.id.is_empty() {
            self.nd_audit.id = uuid::Uuid::new_v4().simple().to_string();
        }
        let kind = (!self.lr.my_id.is_empty() || self.authorized).then(|| self.nd_audit_kind());
        Session {
            id: self.nd_audit.id.clone(),
            reference: clip(self.conn_audit_ref().unwrap_or_default(), MAX_VALUE).to_owned(),
            kind,
            peer: Peer {
                id: clip(&self.lr.my_id, MAX_VALUE).to_owned(),
                name: clip(&self.lr.my_name, MAX_VALUE).to_owned(),
                ip: clip(&self.ip, MAX_VALUE).to_owned(),
            },
            via: self.nd_audit.via.clone().unwrap_or(Via {
                route: Route::Direct,
                rendezvous: String::new(),
                relay: String::new(),
            }),
        }
    }

    fn nd_audit_kind(&self) -> hbb_common::audit::SessionKind {
        use hbb_common::audit::SessionKind;
        match self.lr.union {
            Some(login_request::Union::FileTransfer(_)) => SessionKind::File,
            Some(login_request::Union::PortForward(_)) => SessionKind::PortForward,
            Some(login_request::Union::ViewCamera(_)) => SessionKind::Camera,
            Some(login_request::Union::Terminal(_)) => SessionKind::Terminal,
            _ => SessionKind::Remote,
        }
    }

    /// The peer was let in: written where the login response that lets it
    /// in goes out, never before a refusal.
    fn nd_audit_started(&mut self) {
        use hbb_common::audit::{DeviceEvent, SecondFactor, SessionKind, Start};
        self.nd_audit.started = Some(Instant::now());
        if !nd_audit_on() {
            return;
        }
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let (unattended, operator) = nd_audit_operator(
            self.nd_unattended.as_ref(),
            self.nd_caller.as_ref(),
            #[cfg(target_os = "macos")]
            self.nd_signed_out.as_ref(),
            #[cfg(not(target_os = "macos"))]
            None,
        );
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let (unattended, operator) = (false, String::new());
        let kind = self.nd_audit_kind();
        let session = self.nd_audit_session();
        nd_audit_emit(DeviceEvent::SessionStarted(Start {
            session,
            control: match kind {
                SessionKind::Remote => Some(self.keyboard),
                SessionKind::Camera => Some(false),
                _ => None,
            },
            let_in: self
                .conn_audit_primary_auth
                .let_in(unattended, self.nd_shell_run_as.is_some()),
            second_factor: match self.conn_audit_two_factor {
                ConnAuditTwoFactor::Totp => Some(SecondFactor::Totp),
                ConnAuditTwoFactor::TrustedDevice => Some(SecondFactor::TrustedDevice),
                ConnAuditTwoFactor::None => None,
            },
            operator: hbb_common::audit::clip(&operator, hbb_common::audit::MAX_VALUE).to_owned(),
            target: hbb_common::audit::clip(&self.port_forward_address, hbb_common::audit::MAX_VALUE).to_owned(),
        }));
    }

    /// A refusal: written once per reason given.
    fn nd_audit_refused(&mut self, reason: hbb_common::audit::Refusal) {
        self.nd_audit.refused = true;
        if !nd_audit_on() {
            return;
        }
        let session = self.nd_audit_session();
        nd_audit_emit(hbb_common::audit::DeviceEvent::SessionRefused { session, reason });
    }

    /// A login error sent before the session was let in: a refusal, unless
    /// it only asks for more.
    fn nd_audit_login_error(&mut self, message: &str) {
        let next = self.nd_audit.next_refusal.take();
        if self.authorized {
            return;
        }
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let reason = next.or_else(|| crate::device_audit::refusal_of(message));
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let reason = next.or_else(|| {
            let _ = message;
            None
        });
        if let Some(reason) = reason {
            self.nd_audit_refused(reason);
        }
    }

    /// The connection closed: its unfinished file jobs failed, then the
    /// session's end, or the refusal of a login that never got in and
    /// wasn't refused yet (the person said no, nobody answered, the caller
    /// left). A connection that never sent a login is left out.
    fn nd_audit_closed(&mut self, reason: &str) {
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        {
            use hbb_common::audit::DeviceEvent;
            for ended in self.nd_audit.transfers.end_all() {
                self.nd_audit_transfer_ended(ended);
            }
            if let Some(started) = self.nd_audit.started {
                if nd_audit_on() {
                    let session = self.nd_audit_session();
                    nd_audit_emit(DeviceEvent::SessionEnded {
                        session,
                        duration_s: started.elapsed().as_secs(),
                        reason: crate::device_audit::end_reason_of(reason),
                        connections: self.nd_audit.connections,
                    });
                }
            } else if !self.nd_audit.refused && !self.lr.my_id.is_empty() {
                self.nd_audit_refused(crate::device_audit::refusal_at_close(reason));
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let _ = reason;
    }

    /// A job of this side begins (`upload`: the peer sends files here,
    /// the connection manager writes them): followed to its end, nothing
    /// written yet.
    fn nd_audit_transfer_begins(&mut self, id: i32, upload: bool, path: &str, files: impl FnOnce() -> Vec<(String, i64)>) {
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        if nd_audit_on() {
            use hbb_common::audit::Direction;
            let direction = if upload { Direction::Upload } else { Direction::Download };
            self.nd_audit.transfers.begin(direction, id, path, files());
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let _ = (id, upload, path, files);
    }

    /// Bytes of a file this side read went out (the connection manager's
    /// reads).
    #[inline]
    fn nd_audit_transfer_read(&mut self, id: i32, file_num: i32, bytes: usize) {
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        self.nd_audit
            .transfers
            .moved(hbb_common::audit::Direction::Download, id, file_num, bytes);
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let _ = (id, file_num, bytes);
    }

    /// This side's job ended: written from this side's own count (`files`,
    /// `bytes`, or what was counted here). A job never begun writes nothing.
    fn nd_audit_transfer_end(
        &mut self,
        upload: bool,
        id: i32,
        result: hbb_common::audit::TransferResult,
        files: Option<u64>,
        bytes: Option<u64>,
    ) {
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        {
            use hbb_common::audit::Direction;
            let direction = if upload { Direction::Upload } else { Direction::Download };
            if let Some(ended) = self.nd_audit.transfers.end(direction, id, result, files, bytes) {
                self.nd_audit_transfer_ended(ended);
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let _ = (upload, id, result, files, bytes);
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn nd_audit_transfer_ended(&mut self, ended: crate::device_audit::Ended) {
        if !nd_audit_on() {
            return;
        }
        let names = crate::device_audit::file_names();
        let session = self.nd_audit_session();
        nd_audit_emit(hbb_common::audit::DeviceEvent::FileTransfer(hbb_common::audit::FileTransfer {
            session,
            direction: ended.direction,
            result: ended.result,
            count: ended.count,
            bytes: Some(ended.bytes),
            path: if names { ended.path } else { String::new() },
            largest: if names { ended.largest } else { String::new() },
        }));
    }

    /// A terminal response on its way to the peer: an open that worked
    /// opens the terminal in the file, a close of an open terminal closes
    /// it, whether asked for or because its shell ended.
    fn nd_audit_terminal_response(&mut self, response: &TerminalResponse) {
        use hbb_common::audit::DeviceEvent;
        match &response.union {
            Some(terminal_response::Union::Opened(opened)) => {
                if opened.success && !self.nd_audit.terminals.insert(opened.terminal_id) {
                    return;
                }
                if !nd_audit_on() {
                    return;
                }
                let session = self.nd_audit_session();
                nd_audit_emit(DeviceEvent::TerminalOpened {
                    session,
                    terminal_id: opened.terminal_id,
                    ok: opened.success,
                });
            }
            Some(terminal_response::Union::Closed(closed)) => {
                if !self.nd_audit.terminals.remove(&closed.terminal_id) || !nd_audit_on() {
                    return;
                }
                let session = self.nd_audit_session();
                nd_audit_emit(DeviceEvent::TerminalClosed {
                    session,
                    terminal_id: closed.terminal_id,
                });
            }
            _ => {}
        }
    }

    fn post_conn_audit(&self, v: Value) {
        if self.server_audit_conn.is_empty() {
            return;
        }
        let url = self.server_audit_conn.clone();
        let mut v = v;
        super::audit_outbox::clip_texts(&mut v, super::audit_outbox::MAX_NAME);
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["conn_id"] = json!(self.inner.id);
        v["session_id"] = json!(self.lr.session_id);
        // Unique per record; the api server dedups retried posts by it.
        v["nonce"] = json!(uuid::Uuid::new_v4().to_string());
        allow_err!(self.tx_post_seq.send((url, v)));
    }

    fn get_files_for_audit(job_type: fs::JobType, mut files: Vec<FileEntry>) -> Vec<(String, i64)> {
        files
            .drain(..)
            .map(|f| {
                (
                    if job_type == fs::JobType::Printer {
                        "Remote print".to_owned()
                    } else {
                        f.name
                    },
                    f.size as _,
                )
            })
            .collect()
    }

    fn post_file_audit(
        &self,
        r#type: FileAuditType,
        path: &str,
        files: Vec<(String, i64)>,
        info: Value,
    ) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        crate::onboard::note_file_transfer(
            matches!(r#type, FileAuditType::RemoteReceive),
            path,
            &files,
        );
        if self.server_audit_file.is_empty() {
            return;
        }
        let url = self.server_audit_file.clone();
        let file_num = files.len();
        let mut files = files;
        files.sort_by(|a, b| b.1.cmp(&a.1));
        files.truncate(10);
        let is_file = files.len() == 1 && files[0].0.is_empty();
        let mut info = info;
        info["ip"] = json!(self.ip.clone());
        info["name"] = json!(self.lr.my_name.clone());
        info["num"] = json!(file_num);
        info["files"] = json!(files);
        use super::audit_outbox::{clip_texts, MAX_NAME, MAX_PATH};
        clip_texts(&mut info, MAX_NAME);
        let mut peer_id = json!(self.lr.my_id);
        clip_texts(&mut peer_id, MAX_NAME);
        let path = hbb_common::audit::clip(path, MAX_PATH);
        let v = json!({
            "id":json!(Config::get_id()),
            "uuid":json!(crate::encode64(hbb_common::get_uuid())),
            "peer_id":peer_id,
            "conn_id":json!(self.inner.id()),
            "type": r#type as i8,
            "path":path,
            "is_file":is_file,
            "info":json!(info).to_string(),
            "nonce": uuid::Uuid::new_v4().to_string(),
        });
        tokio::spawn(async move {
            allow_err!(super::audit_outbox::post(url, v).await);
        });
    }

    fn post_alarm_audit(&self, typ: AlarmAuditType, info: Value) {
        let url = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "alarm".to_owned(),
        );
        if url.is_empty() {
            return;
        }
        let mut info = info;
        super::audit_outbox::clip_texts(&mut info, super::audit_outbox::MAX_NAME);
        let mut v = Value::default();
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["typ"] = json!(typ as i8);
        v["info"] = serde_json::Value::String(info.to_string());
        v["conn_id"] = json!(self.inner.id());
        v["nonce"] = json!(uuid::Uuid::new_v4().to_string());
        if matches!(
            typ,
            AlarmAuditType::IpWhitelist | AlarmAuditType::IdWhitelist | AlarmAuditType::IpBlocked
        ) {
            if let Some(audit_ref) = self.conn_audit_ref() {
                v["conn_audit_ref"] = json!(audit_ref);
            }
        }
        tokio::spawn(async move {
            allow_err!(super::audit_outbox::post(url, v).await);
        });
    }

    fn post_session_scope_violation_alarm(&self, message: &'static str) {
        let conn_type = self
            .authed_conn_type()
            .map(AuthConnType::as_str)
            .unwrap_or("unknown");
        self.post_alarm_audit(
            AlarmAuditType::SessionScopeViolation,
            json!({
                "id": self.lr.my_id.clone(),
                "name": self.lr.my_name.clone(),
                "ip": &self.ip,
                "conn_type": conn_type,
                "message": message,
            }),
        );
    }

    fn set_conn_audit_primary_auth(&mut self, method: ConnAuditPrimaryAuth) {
        self.conn_audit_primary_auth = method;
    }

    fn set_conn_audit_two_factor(&mut self, two_factor: ConnAuditTwoFactor) {
        self.conn_audit_two_factor = two_factor;
    }

    fn normalize_conn_audit_auth_fields(&mut self) {
        if matches!(
            self.conn_audit_primary_auth,
            ConnAuditPrimaryAuth::Click | ConnAuditPrimaryAuth::SwitchSides
        ) {
            self.conn_audit_two_factor = ConnAuditTwoFactor::None;
        }
    }

    pub(super) fn normalize_port_forward_target(pf: &mut PortForward) -> (String, bool) {
        let mut is_rdp = false;
        if pf.host == "RDP" && pf.port == 0 {
            pf.host = "localhost".to_owned();
            pf.port = 3389;
            is_rdp = true;
        }
        if pf.host.is_empty() {
            pf.host = "localhost".to_owned();
        }
        (format!("{}:{}", pf.host, pf.port), is_rdp)
    }

    async fn connect_port_forward_if_needed(&mut self) -> bool {
        if self.is_port_forward() {
            return true;
        }
        let Some(login_request::Union::PortForward(pf)) = self.lr.union.as_ref() else {
            return true;
        };
        let mut pf = pf.clone();
        // Only encrypted, so that it never carries less protection than a
        // tunnel of today (RustDesk's apps ask for it either way)
        let shared = pf.multiplex && self.stream.is_secured();
        if !shared && !pf.nd_frames && crate::kx_minimum::requires_encryption() {
            log::warn!("Refused a tunnel without encryption: the server requires it");
            self.send_login_error_before_close(crate::kx_minimum::RAW_TUNNEL_REFUSED)
                .await;
            return false;
        }
        let (mut addr, is_rdp) = Self::normalize_port_forward_target(&mut pf);
        self.port_forward_address = addr.clone();
        if shared {
            // The target is reached with the first connection
            self.port_forward_mux = Some(super::port_forward_mux::PortForwardMux::new(addr));
            return true;
        }
        match timeout(3000, TcpStream::connect(&addr)).await {
            Ok(Ok(sock)) => {
                self.port_forward_socket = Some(Framed::new(sock, BytesCodec::new()));
                true
            }
            Ok(Err(e)) => {
                log::warn!("Port forward connect failed for {}: {}", addr, e);
                if is_rdp {
                    addr = "RDP".to_owned();
                }
                self.send_login_error_before_close(format!(
                    "Failed to access remote {}. Please make sure it is reachable/open.",
                    addr
                ))
                .await;
                false
            }
            Err(e) => {
                log::warn!("Port forward connect timed out for {}: {}", addr, e);
                if is_rdp {
                    addr = "RDP".to_owned();
                }
                self.send_login_error_before_close(format!(
                    "Failed to access remote {}. Please make sure it is reachable/open.",
                    addr
                ))
                .await;
                false
            }
        }
    }

    // Returns whether this connection should be kept alive.
    // `true` does not necessarily mean authorization succeeded (e.g. REQUIRE_2FA case).
    async fn send_logon_response_and_keep_alive(&mut self) -> bool {
        if self.authorized {
            return true;
        }
        if let Some(refusal) = refusal_at_authorization() {
            log::info!("#{} Refused: new sessions are blocked by the device's IT", self.inner.id);
            self.send_login_error(refusal).await;
            return false;
        }
        // A permanent password let in before the server switched unattended
        // access off, while the second factor was pending (#1017)
        if permanent_refused_at_authorization(self.conn_audit_primary_auth) {
            log::info!(
                "#{} Refused: the server switched unattended access off, so the permanent password lets nobody in",
                self.inner.id
            );
            self.send_login_error(PERMANENT_PASSWORD_REFUSED).await;
            return false;
        }
        // NeoDesk Headless: whatever let the caller in, no terminal while the
        // organization turns the shell off
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Some(words) = self.nd_shell_off() {
            self.nd_audit.next_refusal = Some(hbb_common::audit::Refusal::BlockedByPolicy);
            self.send_login_error(words).await;
            sleep(1.).await;
            return false;
        }
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        self.nd_guard_hiding();
        // The #55 rule may have just switched blocking input or privacy mode
        // off here. The initial permissions went out before the rule ran, so
        // tell the caller now, the same way other permissions are announced;
        // its menu then drops the control instead of offering one that ends in
        // "Not allowed". The owner allowing it later sends the update that
        // brings it back.
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        {
            if self.nd_hid_block_input {
                self.send_permission(Permission::BlockInput, false).await;
            }
            if self.nd_hid_privacy_mode {
                self.send_permission(Permission::PrivacyMode, false).await;
            }
        }
        // NeoDesk Headless: a file session works in a helper that runs as
        // the shell account; no helper, no session (A283)
        #[cfg(any(target_os = "linux", windows))]
        if crate::headless::ENABLED && self.file_transfer.is_some() {
            if let Err(err) = self.start_file_helper() {
                log::warn!("NeoDesk Headless: {err}");
                self.send_login_error(format!("Can't open the files here: {err}")).await;
                sleep(1.).await;
                return false;
            }
        }
        #[cfg(target_os = "macos")]
        if crate::common::serves_sign_in_screen() && self.file_transfer.is_some() {
            if let Err(err) = self.start_signed_out_files() {
                log::warn!("signed out: {err}");
                self.send_login_error(format!("Can't open the files here: {err}")).await;
                sleep(1.).await;
                return false;
            }
        }
        if self.require_2fa.is_some() && !self.is_recent_session(true) && !self.from_switch {
            self.require_2fa.as_ref().map(|totp| {
                let bot = crate::auth_2fa::TelegramBot::get();
                let bot = match bot {
                    Ok(Some(bot)) => bot,
                    Err(err) => {
                        log::error!("Failed to get telegram bot: {}", err);
                        return;
                    }
                    _ => return,
                };
                let code = totp.generate_current();
                if let Ok(code) = code {
                    let (id, ip) = (Config::get_id(), self.ip.clone());
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    let text = crate::lang::translate_with(
                        "nd-2fa-telegram-code",
                        &[code.as_str(), id.as_str(), ip.as_str()],
                    );
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    let text = format!(
                        "Two-factor code: {code}\n\nSomeone is connecting to your computer (ID {id}) from the IP address {ip}."
                    );
                    tokio::spawn(async move {
                        if let Err(err) =
                            crate::auth_2fa::send_2fa_code_to_telegram(&text, bot).await
                        {
                            log::error!("Failed to send 2fa code to telegram bot: {}", err);
                        }
                    });
                }
            });
            self.awaiting_2fa = true;
            self.send_login_error(crate::client::REQUIRE_2FA).await;
            // Keep the connection alive so the client can continue with 2FA.
            return true;
        }
        self.awaiting_2fa = false;
        if let Some(keep_alive) = self.prepare_terminal_login_for_authorization().await {
            return keep_alive;
        }
        // Lifted here rather than below with the rest of authorization: a multiplexed tunnel
        // narrows it again for its own framing (`port_forward_mux::cap_packet_size`), so that
        // call has to come after this one, not before.
        self.stream.set_max_packet_length(usize::MAX);
        if !self.connect_port_forward_if_needed().await {
            return false;
        }
        // The server's recording rule says every session is recorded: one that
        // can't be recorded now doesn't start (hbbs_http::recording_rule)
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.file_transfer.is_none() && !self.is_port_forward() && !self.terminal {
            if let Some(refusal) = crate::hbbs_http::recording_rule::check_session().await {
                log::info!("session refused: {refusal}");
                self.nd_audit.next_refusal = Some(hbb_common::audit::Refusal::RecordingUnavailable);
                self.send_login_error(&refusal).await;
                return false;
            }
        }
        self.authorized = true;
        self.unauthorized_id = None;
        // One-time means gone once it has let a peer in, not once that peer
        // leaves. This session's later logins come in on the password the
        // session remembers, so they are not affected.
        password::update_temporary_password();
        if !self.server_billing_activity.is_empty() && !self.is_port_forward() {
            self.idle_tracker = Some(IdleTracker::new(Instant::now()));
        }
        // Releases the budget `check_id_whitelist` charges against this address: only a peer
        // that got this far proved more than a self-reported id.
        self.clear_id_whitelist_failures();
        let (conn_type, auth_conn_type) = if self.file_transfer.is_some() {
            (1, AuthConnType::FileTransfer)
        } else if self.is_port_forward() {
            (2, AuthConnType::PortForward)
        } else if self.view_camera {
            (3, AuthConnType::ViewCamera)
        } else if self.terminal {
            (4, AuthConnType::Terminal)
        } else {
            (0, AuthConnType::Remote)
        };
        let primary = self.conn_audit_primary_auth;
        self.authed_conn_id = register_login(
            || {
                self::raii::AuthedConnID::new(
                    self.inner.id(),
                    auth_conn_type,
                    self.session_key(),
                    self.tx_from_authed.clone(),
                    self.lr.clone(),
                    ends_when_unattended_off(primary),
                    #[cfg(all(target_os = "windows", feature = "flutter"))]
                    self.print_notes.clone(),
                )
            },
            || permanent_refused_at_authorization(primary),
        );
        if self.authed_conn_id.is_none() {
            log::info!(
                "#{} Refused: the server switched unattended access off while the login waited, so the permanent password lets nobody in",
                self.inner.id
            );
            self.authorized = false;
            // A tunnel's target socket may be open already: it closes now
            // and never reaches raw forwarding
            self.port_forward_socket = None;
            self.port_forward_mux = None;
            self.send_login_error(PERMANENT_PASSWORD_REFUSED).await;
            return false;
        }
        self.session_last_recv_time = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.last_recv_time.clone());
        self.normalize_conn_audit_auth_fields();
        let mut audit = json!({"peer": ((&self.lr.my_id, &self.lr.my_name)), "type": conn_type});
        if self.conn_audit_primary_auth != ConnAuditPrimaryAuth::None {
            audit["primary_auth"] = json!(self.conn_audit_primary_auth.as_i64());
        }
        if self.conn_audit_two_factor != ConnAuditTwoFactor::None {
            audit["two_factor"] = json!(self.conn_audit_two_factor.as_i64());
        }
        if self.is_port_forward() {
            audit["target"] = json!(self.port_forward_address);
        }
        self.post_conn_audit(audit);
        #[allow(unused_mut)]
        let mut username = crate::platform::get_active_username();
        let mut res = LoginResponse::new();
        let mut pi = PeerInfo {
            username: username.clone(),
            version: crate::common::PROTOCOL_VERSION.to_owned(),
            ..Default::default()
        };

        #[cfg(not(target_os = "android"))]
        {
            pi.hostname = crate::whoami_hostname();
            pi.platform = hbb_common::whoami::platform().to_string();
        }
        #[cfg(target_os = "android")]
        {
            pi.hostname = DEVICE_NAME.lock().unwrap().clone();
            pi.platform = "Android".into();
        }
        #[cfg(all(target_os = "macos", not(feature = "unix-file-copy-paste")))]
        let mut platform_additions = serde_json::Map::new();
        #[cfg(any(
            target_os = "windows",
            target_os = "linux",
            all(target_os = "macos", feature = "unix-file-copy-paste")
        ))]
        let mut platform_additions = serde_json::Map::new();
        #[cfg(target_os = "linux")]
        {
            if crate::platform::current_is_wayland() {
                platform_additions.insert("is_wayland".into(), json!(true));
            }
        }
        #[cfg(target_os = "windows")]
        {
            platform_additions.insert(
                "is_installed".into(),
                json!(crate::platform::is_installed()),
            );
            if crate::platform::is_installed() {
                platform_additions.extend(virtual_display_manager::get_platform_additions());
            }
            platform_additions.insert(
                "supported_privacy_mode_impl".into(),
                json!(privacy_mode::get_supported_privacy_mode_impl()),
            );
            // Blocking the remote keyboard and mouse needs administrator rights
            // on this computer; tell the viewer up front so it can grey the
            // menu entry instead of letting a block silently fail.
            let can_block_input = crate::platform::is_root()
                || crate::platform::is_elevated(None).unwrap_or(false);
            platform_additions.insert("can_block_input".into(), json!(can_block_input));
        }
        #[cfg(target_os = "macos")]
        {
            platform_additions.insert(
                "supported_privacy_mode_impl".into(),
                json!(privacy_mode::get_supported_privacy_mode_impl()),
            );
        }

        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        {
            let is_both_windows = cfg!(target_os = "windows")
                && self.lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            #[cfg(feature = "unix-file-copy-paste")]
            let is_unix_and_peer_supported = crate::is_support_file_copy_paste(&self.lr.version);
            #[cfg(not(feature = "unix-file-copy-paste"))]
            let is_unix_and_peer_supported = false;
            let is_both_macos = cfg!(target_os = "macos")
                && self.lr.my_platform == hbb_common::whoami::Platform::MacOS.to_string();
            let is_peer_support_paste_if_macos =
                crate::is_support_file_paste_if_macos(&self.lr.version);
            let has_file_clipboard = is_both_windows
                || (is_unix_and_peer_supported
                    && (!is_both_macos || is_peer_support_paste_if_macos));
            platform_additions.insert("has_file_clipboard".into(), json!(has_file_clipboard));
        }

        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            platform_additions.insert("support_view_camera".into(), json!(true));
        }

        // Saved sign-in (L469): where the console is, and whether this
        // process can type a sign-in there
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        {
            self.nd_logon_state = nd_signin_host::logon_state();
            if let Some(state) = self.nd_logon_state {
                platform_additions.insert(nd_signin::LOGON_STATE_KEY.into(), json!(state.as_str()));
            }
            nd_signin::add_capability(&mut platform_additions, nd_signin_host::can_sign_in());
            platform_additions.insert(crate::auto_login::CAPABILITY_KEY.into(), json!(true));
            platform_additions.insert(crate::client::skipped_files::CAPABILITY_KEY.into(), json!(true));
            if crate::headless::ENABLED {
                platform_additions.insert(crate::client::headless_peer::CAPABILITY_KEY.into(), json!(true));
            }
        }

        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        if !platform_additions.is_empty() {
            pi.platform_additions = serde_json::to_string(&platform_additions).unwrap_or("".into());
        }

        if self.is_port_forward() {
            pi.features = Some(Features {
                port_forward_mux: self.port_forward_mux.is_some(),
                nd_tunnel_frames: self.lr.port_forward().nd_frames,
                ..Default::default()
            })
            .into();
            let mut msg_out = Message::new();
            res.set_peer_info(pi);
            msg_out.set_login_response(res);
            if self.stream.send(&msg_out).await.is_ok() {
                self.nd_audit_started();
            }
            return true;
        }
        #[cfg(target_os = "linux")]
        if self.is_remote() {
            let mut msg = "".to_string();
            #[cfg(feature = "drm")]
            if crate::platform::linux::drm_capture_enabled()
                && !crate::platform::linux::is_x11_for_drm()
            {
                super::drm_capturer::settle_unknown_availability().await;
            }
            // Refuse only while nothing can capture a Wayland greeter: the DRM path can.
            let login_screen_wayland = crate::platform::linux::is_login_screen_wayland();
            if login_screen_wayland && !drm_can_serve_login_screen() {
                msg = crate::client::LOGIN_SCREEN_WAYLAND.to_owned()
            } else if !login_screen_wayland {
                // Not at a Wayland login screen that DRM serves: there the display server is
                // Wayland by definition, and `get_display_server()` cannot say so for SDDM. It
                // skips the greeter's own session (its account is on the gdm/sddm list) and reads
                // the session `sudo -u sddm` opened for this --server, which is "unspecified".
                let dtype = crate::platform::linux::get_display_server();
                if dtype != crate::platform::linux::DISPLAY_SERVER_X11
                    && dtype != crate::platform::linux::DISPLAY_SERVER_WAYLAND
                {
                    msg = format!(
                        "Unsupported display server type \"{}\", x11 or wayland expected",
                        dtype
                    );
                }
            }
            if !msg.is_empty() {
                res.set_error(msg);
                let mut msg_out = Message::new();
                msg_out.set_login_response(res);
                self.send(msg_out).await;
                self.nd_audit_refused(hbb_common::audit::Refusal::UnsupportedDisplay);
                return true;
            }
        }
        #[allow(unused_mut)]
        let mut sas_enabled = false;
        #[cfg(windows)]
        if crate::platform::is_root() {
            sas_enabled = true;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.file_transfer.is_some() {
            if crate::platform::is_prelogin() {
                // }|| self.tx_to_cm.send(ipc::Data::Test).is_err() {
                username = "".to_owned();
            }
            // The caller's app takes an empty name for a computer that opens
            // no files now
            #[cfg(target_os = "macos")]
            if let Some(granted) = self.nd_signed_out.as_ref() {
                username = granted.run_as.clone();
            }
        }
        // Terminal feature is supported on desktop only
        #[allow(unused_mut)]
        let mut terminal = cfg!(not(any(target_os = "android", target_os = "ios")));
        #[cfg(target_os = "windows")]
        {
            terminal = terminal && portable_pty::win::check_support().is_ok();
        }
        pi.username = username;
        pi.sas_enabled = sas_enabled;
        pi.features = Some(Features {
            privacy_mode: privacy_mode::is_privacy_mode_supported(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal,
            ..Default::default()
        })
        .into();

        let mut sub_service = false;
        #[allow(unused_mut)]
        let mut wait_session_id_confirm = false;
        #[cfg(windows)]
        if !self.terminal {
            self.handle_windows_specific_session(&mut pi, &mut wait_session_id_confirm);
        }
        if self.file_transfer.is_some() || self.terminal {
            res.set_peer_info(pi);
        } else if self.view_camera {
            let supported_encoding = scrap::codec::Encoder::supported_encoding();
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();

            pi.displays = camera::Cameras::all_info().unwrap_or(Vec::new());
            pi.current_display = camera::PRIMARY_CAMERA_IDX as _;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                pi.resolutions = Some(SupportedResolutions {
                    resolutions: camera::Cameras::get_camera_resolution(
                        pi.current_display as usize,
                    )
                    .ok()
                    .into_iter()
                    .collect(),
                    ..Default::default()
                })
                .into();
            }
            res.set_peer_info(pi);
            self.update_codec_on_login();
        } else {
            let supported_encoding = scrap::codec::Encoder::supported_encoding();
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();
            if let Some(msg_out) = super::display_service::is_inited_msg() {
                self.send(msg_out).await;
            }

            try_activate_screen();

            match super::display_service::update_get_sync_displays_on_login().await {
                Err(err) => {
                    res.set_error(format!("{}", err));
                }
                Ok((displays, primary_display_idx)) => {
                    // For compatibility with old versions, we need to send the displays to the peer.
                    // But the displays may be updated later, before creating the video capturer.
                    #[cfg(target_os = "macos")]
                    {
                        self.retina.set_displays(&displays);
                    }
                    // A separate primary lookup here could race with display hot-plug.
                    self.display_idx = primary_display_idx;
                    pi.displays = displays;
                    pi.current_display = self.display_idx as _;
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        pi.resolutions = Some(SupportedResolutions {
                            resolutions: pi
                                .displays
                                .get(self.display_idx)
                                .map(|d| crate::platform::resolutions(&d.name))
                                .unwrap_or(vec![]),
                            ..Default::default()
                        })
                        .into();
                    }
                    res.set_peer_info(pi);
                    sub_service = true;

                    #[cfg(target_os = "linux")]
                    {
                        // use rdp_input when uinput is not available in wayland. Ex: flatpak
                        if input_service::wayland_use_rdp_input() {
                            let _ = setup_rdp_input().await;
                        }
                    }
                }
            }
            self.on_remote_authorized();
        }
        let let_in = !res.has_error();
        let mut msg_out = Message::new();
        msg_out.set_login_response(res);
        // The start is written once the answer that lets the peer in went out
        let sent = self.stream.send(&msg_out).await.is_ok();
        if let_in && sent {
            self.nd_audit_started();
        } else if !let_in {
            self.nd_audit_refused(hbb_common::audit::Refusal::Other);
        }
        self.update_scoped_login_options().await;
        if let Some((dir, show_hidden)) = self.file_transfer.clone() {
            self.keyboard = false;
            // Only the helper looks whether the folder is there, with the
            // rights of the session's account: this process may be root, and
            // its answer would tell of folders the account can't see
            let or_home = crate::common::need_fs_cm_send_files();
            let is_existing_dir = !dir.is_empty() && (or_home || std::path::Path::new(&dir).is_dir());
            let is_allowed_dir =
                is_existing_dir && crate::common::is_peer_path_allowed(&dir, false);
            #[cfg(target_os = "android")]
            if is_existing_dir && !is_allowed_dir {
                log::warn!(
                    "Use the app workspace because the initial file-transfer directory is outside it: {}",
                    dir
                );
            }
            let dir = if is_allowed_dir { &dir } else { "" };
            if !wait_session_id_confirm {
                self.read_dir(dir, show_hidden, or_home);
            } else {
                self.delayed_read_dir = Some((dir.to_owned(), show_hidden, or_home));
            }
        } else if self.terminal {
            self.keyboard = false;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            self.init_terminal_service().await;
        } else if self.view_camera {
            if !wait_session_id_confirm {
                self.try_sub_camera_displays();
            }
            self.keyboard = false;
            self.send_permission(Permission::Keyboard, false).await;
        } else if sub_service {
            if !wait_session_id_confirm {
                self.try_sub_monitor_services();
            }
        }
        true
    }

    fn try_sub_camera_displays(&mut self) {
        if let Some(s) = self.server.upgrade() {
            let mut s = s.write().unwrap();

            s.try_add_primary_camera_service();
            s.add_camera_connection(self.inner.clone());
        }
    }

    /// Whether this is a tunnel that was let in or is about to be.
    #[inline]
    fn is_port_forward(&self) -> bool {
        self.port_forward_socket.is_some() || self.port_forward_mux.is_some()
    }

    #[inline]
    fn is_remote(&self) -> bool {
        self.file_transfer.is_none()
            && !self.is_port_forward()
            && !self.view_camera
            && !self.terminal
    }

    /// Starts or stops the services a permission switch controls, as
    /// permission_switch.rs says: none while the session waits for approval.
    fn apply_switch_subscriptions(&self, name: &str, effect: super::permission_switch::SwitchEffect) {
        use super::permission_switch::{switch_subscriptions, Service, Wanted};
        let wanted = Wanted {
            clipboard: self.can_sub_clipboard_service(),
            #[cfg(feature = "unix-file-copy-paste")]
            file_clipboard: self.can_sub_file_clipboard_service(),
            #[cfg(not(feature = "unix-file-copy-paste"))]
            file_clipboard: false,
            cursor: self.keyboard || self.show_remote_cursor,
        };
        let Some(s) = self.server.upgrade() else {
            return;
        };
        for (service, on) in switch_subscriptions(name, effect, wanted) {
            let service_name = match service {
                Service::Clipboard => super::clipboard_service::NAME,
                #[cfg(feature = "unix-file-copy-paste")]
                Service::FileClipboard => super::clipboard_service::FILE_NAME,
                #[cfg(not(feature = "unix-file-copy-paste"))]
                Service::FileClipboard => continue,
                Service::Cursor => NAME_CURSOR,
            };
            s.write().unwrap().subscribe(service_name, self.inner.clone(), on);
        }
    }

    fn try_sub_monitor_services(&mut self) {
        let is_remote = self.is_remote();
        if is_remote && !self.services_subed {
            self.services_subed = true;
            if let Some(s) = self.server.upgrade() {
                let mut noperms = Vec::new();
                if !self.peer_keyboard_enabled() && !self.show_remote_cursor {
                    noperms.push(NAME_CURSOR);
                }
                if !self.show_remote_cursor {
                    noperms.push(NAME_POS);
                }
                if !self.follow_remote_window {
                    noperms.push(NAME_WINDOW_FOCUS);
                }
                if !self.can_sub_clipboard_service() {
                    noperms.push(super::clipboard_service::NAME);
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if !self.can_sub_file_clipboard_service() {
                    noperms.push(super::clipboard_service::FILE_NAME);
                }
                if !self.audio_enabled() {
                    noperms.push(super::audio_service::NAME);
                }
                let mut s = s.write().unwrap();
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                let _h = try_start_record_cursor_pos();
                self.auto_disconnect_timer = Self::get_auto_disconenct_timer();
                s.try_add_monitor_service(self.display_idx);
                s.add_monitor_connection(self.inner.clone(), &noperms, self.display_idx);
            }
        }
    }

    #[cfg(windows)]
    fn handle_windows_specific_session(
        &mut self,
        pi: &mut PeerInfo,
        wait_session_id_confirm: &mut bool,
    ) {
        let sessions = crate::platform::get_available_sessions(true);
        if let Some(current_sid) = crate::platform::get_current_process_session_id() {
            if crate::platform::is_installed()
                && crate::platform::is_share_rdp()
                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                && sessions.len() > 1
                && sessions.iter().any(|e| e.sid == current_sid)
                && get_version_number(&self.lr.version) >= get_version_number("1.2.4")
            {
                pi.windows_sessions = Some(WindowsSessions {
                    sessions,
                    current_sid,
                    ..Default::default()
                })
                .into();
                *wait_session_id_confirm = true;
            }
        }
    }

    fn on_remote_authorized(&self) {
        self.update_codec_on_login();
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if config::option2bool(
            "allow-remove-wallpaper",
            &Config::get_option("allow-remove-wallpaper"),
        ) {
            // multi connections set once
            let mut wallpaper = WALLPAPER_REMOVER.lock().unwrap();
            if wallpaper.is_none() {
                match crate::platform::WallPaperRemover::new() {
                    Ok(remover) => {
                        *wallpaper = Some(remover);
                    }
                    Err(e) => {
                        log::info!("create wallpaper remover failed: {:?}", e);
                    }
                }
            }
        }
    }

    fn peer_keyboard_enabled(&self) -> bool {
        self.keyboard && !self.disable_keyboard
    }

    fn clipboard_enabled(&self) -> bool {
        self.clipboard && !self.disable_clipboard
    }

    #[inline]
    fn can_sub_clipboard_service(&self) -> bool {
        self.clipboard_enabled()
            && self.peer_keyboard_enabled()
            && crate::get_builtin_option(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION) != "Y"
    }

    fn audio_enabled(&self) -> bool {
        self.audio && !self.disable_audio
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    fn file_transfer_enabled(&self) -> bool {
        self.file && self.enable_file_transfer
    }

    #[cfg(feature = "unix-file-copy-paste")]
    fn can_sub_file_clipboard_service(&self) -> bool {
        self.clipboard_enabled()
            && self.file_transfer_enabled()
            && crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) != "Y"
    }

    /// Quick support (A271): asks the server once per connection whether it
    /// vouches for the caller of this connection's relay session, and
    /// reports whether it did. A connection that did not come through the
    /// relay has nothing the server could vouch for.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    async fn nd_ask_for_caller(&mut self, password: &[u8], secret: &str) -> bool {
        if !self.nd_caller_asked {
            // Only a login with the caller secret of its relay response
            if let Some(check) = crate::onboard::caller_check_of(
                self.stream.is_secured(),
                password,
                secret,
                self.nd_relay_uuid.as_deref(),
                false,
            ) {
                self.nd_caller_asked = true;
                self.nd_caller = crate::onboard::vouched_caller(&Config::get_id(), &check).await;
            }
        }
        self.nd_caller.is_some()
    }

    /// Unattended access on the Companion (A279): asks the server once per
    /// connection, for a login without a password, whether it vouches for
    /// the caller of this connection's relay session, and lets the device's
    /// rule decide (onboard/unattended.rs, unattended_may_let_in). True
    /// when the caller gets in without the person's Allow.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    async fn nd_unattended_let_in(&mut self, check: &crate::onboard::CallerCheck) -> bool {
        if !self.nd_unattended_asked {
            self.nd_unattended_asked = true;
            use crate::onboard::UnattendedOutcome;
            match crate::onboard::unattended_caller(check).await {
                UnattendedOutcome::LetIn(unattended) => {
                    self.nd_caller = Some(unattended.helper.clone());
                    self.nd_unattended = Some(unattended);
                }
                UnattendedOutcome::AskPerson(named) => {
                    // The server answers once per relay session
                    self.nd_named_asked = true;
                    self.nd_named_caller = named;
                }
                UnattendedOutcome::NotAsked => {}
            }
        }
        self.nd_unattended.is_some()
    }

    /// A caller let in with the device password (#673): asks the server
    /// once per connection who it is, for the connection window. The name
    /// is kept apart from a vouched caller (`nd_caller`): it counts for
    /// nothing the server's vouch decides (onboard/named_caller.rs).
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    async fn nd_name_password_caller(&mut self, has_password: bool, secret: &str) {
        if self.nd_named_asked || self.nd_caller.is_some() {
            return;
        }
        self.nd_named_asked = true;
        self.nd_named_caller = crate::onboard::password_caller(
            self.stream.is_secured(),
            has_password,
            secret,
            self.nd_relay_uuid.as_deref(),
        )
        .await;
    }

    /// The person is about to be asked for Allow (#1184): asks the server
    /// once per connection who the caller is, so the prompt and the window
    /// after it name the person the server knows. Like a password caller's
    /// the name decides nothing.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    async fn nd_name_prompt_caller(&mut self, secret: &str) {
        if self.nd_named_asked || self.nd_caller.is_some() {
            return;
        }
        self.nd_named_asked = true;
        self.nd_named_caller = crate::onboard::prompt_caller(
            self.stream.is_secured(),
            secret,
            self.nd_relay_uuid.as_deref(),
        )
        .await;
    }

    /// Shows the connection window's Allow prompt for a login by `my_id`,
    /// with the caller's name when the server confirms it by the login's
    /// caller secret.
    async fn nd_ask_person(&mut self, my_id: String, my_name: String, _secret: &str) {
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        self.nd_name_prompt_caller(_secret).await;
        self.try_start_cm(my_id, my_name, false);
    }

    /// Privacy mode and blocking the person's input (onboard/scam_guard.rs):
    /// off by default for a caller the server did not vouch for on a device
    /// no allowed server manages, unless the device's option turns them on (the
    /// owner in Settings, or the organization's access rule). Runs once per
    /// connection, before the connection window hears of the session and
    /// before the session starts, so a switch the person turns on in the
    /// window afterwards stays on.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn nd_guard_hiding(&mut self) {
        if self.nd_hiding_guarded {
            return;
        }
        self.nd_hiding_guarded = true;
        use crate::onboard::scam_guard::{choice_of, hiding_allowed};
        let vouched = self.nd_caller.is_some();
        let managed = crate::onboard::server_stands_for_callers();
        #[cfg(feature = "flutter")]
        let access_mode = Config::get_option("access-mode");
        #[cfg(not(feature = "flutter"))]
        let access_mode = String::new();
        let allowed = |option: &str| {
            hiding_allowed(
                choice_of(&access_mode, &Config::get_option(option)),
                vouched,
                managed,
            )
        };
        let block_input = allowed(keys::OPTION_ENABLE_BLOCK_INPUT);
        let privacy_mode = allowed(keys::OPTION_ENABLE_PRIVACY_MODE);
        if (self.block_input && !block_input) || (self.privacy_mode && !privacy_mode) {
            log::info!("Privacy mode and blocking input stay off: nobody vouched for the caller and the device chose nothing");
        }
        self.nd_hid_block_input = guard_hides(self.block_input, block_input);
        self.nd_hid_privacy_mode = guard_hides(self.privacy_mode, privacy_mode);
        self.block_input &= block_input;
        self.privacy_mode &= privacy_mode;
    }

    fn try_start_cm(&mut self, peer_id: String, name: String, authorized: bool) {
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        self.nd_guard_hiding();
        // The connection manager names the caller only when the server
        // vouched for it, with the server's name for the helper (A271) and
        // its picture from the console, not the one the caller sent; or,
        // when the server named it for a password login (#673) or for the
        // Allow prompt (#1184), which vouches for nothing. On a computer an
        // organization's server manages, the name and the picture a caller
        // gives itself never show (onboard/named_caller.rs shown)
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let (name, vouched, avatar, named_via) = {
            let vouched = match &self.nd_caller {
                Some(helper) => Some((
                    helper.name.clone(),
                    helper.avatar.clone().unwrap_or_default(),
                )),
                // Quick support: the one-time password went only to the
                // supporter the console named when the code was redeemed, so
                // a connection let in with it is that supporter
                None => crate::onboard::supporter_for_password(
                    authorized
                        && self.conn_audit_primary_auth
                            == ConnAuditPrimaryAuth::TemporaryPassword,
                )
                .map(|supporter| (supporter, String::new())),
            };
            let shown = crate::onboard::named_caller::shown(
                vouched,
                self.nd_named_caller.as_ref(),
                name,
                self.lr.avatar.clone(),
                crate::onboard::device_managed(),
            );
            (shown.name, shown.vouched, shown.avatar, shown.named_via)
        };
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let (vouched, avatar, named_via) = (false, self.lr.avatar.clone(), String::new());
        // The company of the server's branding, read once: the window's bar
        // and card name it, and so does the notification at the start of an
        // unattended session (#820)
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let company = Some(crate::onboard::branding_company());
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let company = None;
        // Unattended access (A279): how the server vouched, and for the
        // notification at the start the company of the server's branding
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let (vouched_via, unattended) = match &self.nd_unattended {
            Some(caller) => (
                caller.via.clone(),
                authorized.then(|| company.clone().unwrap_or_default()),
            ),
            None => (String::new(), None),
        };
        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        let (vouched_via, unattended) = (String::new(), None);
        // ask_always on the full client: Allow whatever its approve mode;
        // the same when the server switched unattended access off, as the
        // person's Allow takes the permanent password's place (#1017)
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let ask_always = crate::onboard::full_client_approval()
            == crate::onboard::companion_policy::FullClientApproval::AskAlways
            || permanent_password_refused();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let ask_always = false;
        // The scam warning (onboard/scam_guard.rs): before the first
        // request nobody vouches for on a device no allowed server manages, and as
        // the first such session with the one-time password starts
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let scam_warning = {
            use crate::onboard::scam_guard::{eligible, Login, Session, Trigger};
            let login = if !authorized {
                Login::Request
            } else if self.conn_audit_primary_auth == ConnAuditPrimaryAuth::TemporaryPassword {
                Login::OneTimePassword
            } else {
                Login::Other
            };
            eligible(Trigger::Session(Session {
                quick_support: crate::onboard::is_quick_support(),
                vouched,
                managed: crate::onboard::server_stands_for_callers(),
                login,
            }))
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let scam_warning = false;
        // The quick support window says a request waits for the person
        // (L553), by name only for a caller the server vouched for
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if vouched || authorized {
            crate::onboard::note_request(self.inner.id(), &name, authorized);
        }
        let login = ipc::CmLogin {
            id: self.inner.id(),
            is_file_transfer: self.file_transfer.is_some(),
            is_view_camera: self.view_camera,
            is_terminal: self.terminal,
            port_forward: self.port_forward_address.clone(),
            peer_id,
            name,
            avatar,
            authorized,
            keyboard: self.keyboard,
            clipboard: self.clipboard,
            audio: self.audio,
            file: self.file,
            file_transfer_enabled: self.file,
            restart: self.restart,
            recording: self.recording,
            block_input: self.block_input,
            privacy_mode: self.privacy_mode,
            from_switch: self.from_switch,
            vouched,
            vouched_via,
            named_via,
            unattended,
            company,
            ask_always,
            scam_warning,
            switch_sides: false,
        };
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.nd_shown = Some(login.clone());
        }
        self.send_to_cm(ipc::Data::Login(Box::new(login)));
    }

    #[inline]
    fn send_to_cm(&mut self, data: ipc::Data) {
        self.tx_to_cm.send(data).ok();
    }

    /// Tells the connection window whether this session is recorded: the
    /// caller records it, or this computer does for the server's rule.
    fn nd_sync_recorded(&mut self) {
        if !self.authorized || !self.is_remote() {
            return;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let rule = crate::hbbs_http::recording_rule::records_incoming();
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let rule = false;
        let recorded = self.nd_client_records || rule;
        if recorded != self.nd_recorded {
            self.nd_recorded = recorded;
            self.send_to_cm(ipc::Data::Recorded(recorded));
        }
    }

    #[inline]
    fn send_fs(&mut self, data: ipc::FS) {
        self.send_to_cm(ipc::Data::FS(data));
    }

    async fn send_login_error<T: std::string::ToString>(&mut self, err: T) {
        self.nd_audit_login_error(&err.to_string());
        let mut msg_out = Message::new();
        let mut res = LoginResponse::new();
        res.set_error(err.to_string());
        if err.to_string() == crate::client::REQUIRE_2FA {
            // This build proves trust with the v2 signed-session key, so it
            // tells the caller to offer "Trust this device" only through the
            // v2 field; enable_trusted_devices stays false here (#1298).
            res.nd_trusted_device_v2 = Self::offers_trusted_device();
        }
        msg_out.set_login_response(res);
        self.send(msg_out).await;
    }

    /// A login error that ends the session: the connection waits for it to
    /// reach the peer before it drops the transport.
    async fn send_login_error_before_close<T: std::string::ToString>(&mut self, err: T) {
        self.nd_audit_login_error(&err.to_string());
        let mut msg_out = Message::new();
        let mut res = LoginResponse::new();
        res.set_error(err.to_string());
        msg_out.set_login_response(res);
        self.send_before_close(msg_out).await;
    }

    /// The last message before the connection closes.
    async fn send_before_close(&mut self, msg: Message) {
        match self.stream.send(&msg).await {
            Ok(()) => self.sent_final_message = true,
            Err(err) => log::debug!("Failed to send the last message before closing: {err}"),
        }
    }

    #[inline]
    pub fn send_block_input_state(
        s: &Sender,
        state: back_notification::BlockInputState,
        details: String,
    ) {
        let mut misc = Misc::new();
        let mut back_notification = BackNotification {
            details,
            ..Default::default()
        };
        back_notification.set_block_input_state(state);
        misc.set_back_notification(back_notification);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        s.send((Instant::now(), Arc::new(msg_out))).ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_mouse(
        &self,
        msg: MouseEvent,
        conn_id: i32,
        username: String,
        argb: u32,
        simulate: bool,
        show_cursor: bool,
    ) {
        self.note_peer_input();
        self.tx_input
            .send(MessageInput::Mouse(InputMouse {
                msg,
                conn_id,
                username,
                argb,
                simulate,
                show_cursor,
            }))
            .ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_pointer(&self, msg: PointerDeviceEvent, conn_id: i32) {
        self.note_peer_input();
        self.tx_input
            .send(MessageInput::Pointer((msg, conn_id)))
            .ok();
    }

    /// Saved sign-in (L469): tells the viewer of a remote session when the
    /// console's state changed since the last one sent
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    async fn nd_send_logon_state(&mut self) {
        if !self.authorized || !self.is_authed_remote_conn() {
            return;
        }
        let Some(state) = super::nd_signin_host::logon_state() else {
            return;
        };
        if self.nd_logon_state != Some(state) {
            self.nd_logon_state = Some(state);
            self.send(super::nd_signin_host::logon_state_message(state))
                .await;
        }
    }

    /// Saved sign-in (L469): a sealed sign-in packet from the viewer. Only a
    /// remote session that may use the keyboard gets it checked and typed;
    /// the answer goes out on this connection once the typing is done.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn on_nd_signin(&mut self, packet: &[u8], format: u64) {
        use nd_signin::Outcome;
        let tx = self.inner.tx.clone();
        let answer = move |msg: Message| {
            if let Some(tx) = tx {
                tx.send((Instant::now(), Arc::new(msg))).ok();
            }
        };
        if !self.is_authed_remote_conn() || !self.peer_keyboard_enabled() {
            log::info!("saved sign-in refused: this session may not use the keyboard");
            answer(nd_signin_host::result_message(Outcome::BadBlob, ""));
            return;
        }
        nd_signin_host::on_request(
            packet,
            format,
            self.nd_relay_uuid.as_deref(),
            &mut self.nd_signin_gate,
            answer,
        );
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_key(&self, msg: KeyEvent, press: bool) {
        // to-do: if is the legacy mode, and the key is function key "LockScreen".
        // Switch to the primary display.
        self.note_peer_input();
        self.tx_input.send(MessageInput::Key((msg, press))).ok();
    }

    /// Auto login: the password and Return, typed only when a check right
    /// before finds the sign-in or lock screen.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    async fn type_auto_login(&self, password: String) {
        // A peer can send this at any rate, hence the throttled logs
        let at_logon_screen = tokio::task::spawn_blocking(crate::platform::is_logon_screen)
            .await
            .unwrap_or_else(|e| {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    error,
                    "Failed to check for the lock screen: {}",
                    e
                );
                false
            });
        if !at_logon_screen {
            hbb_common::throttled_log!(
                Duration::from_secs(60),
                info,
                "Auto login dropped, not at the sign-in or lock screen"
            );
            return;
        }
        let mut key_event = KeyEvent::new();
        key_event.mode = KeyboardMode::Legacy.into();
        key_event.press = true;
        key_event.set_seq(password);
        CLICK_TIME.store(get_time(), Ordering::SeqCst);
        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
        self.input_key(key_event.clone(), false);
        key_event.set_control_key(ControlKey::Return);
        self.input_key(key_event, true);
    }

    /// Input of this connection's peer arrived.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn note_peer_input(&self) {
        crate::onboard::note_input();
    }

    fn verify_h1(&self, h1: &[u8]) -> bool {
        let mut hasher2 = Sha256::new();
        hasher2.update(h1);
        hasher2.update(self.hash.challenge.as_bytes());
        // A normal `==` on slices may short-circuit on the first mismatch, which can leak how many leading
        // bytes matched via timing. In typical remote scenarios this is difficult to exploit due to network
        // jitter, changing challenges, and login attempt throttling, but a constant-time comparison here is
        // low-cost defensive programming.
        constant_time_eq(&hasher2.finalize()[..], &self.lr.password[..])
    }

    fn validate_password_plain(&self, password: &str) -> bool {
        if password.is_empty() {
            return false;
        }

        let mut hasher = Sha256::new();
        hasher.update(password.as_bytes());
        hasher.update(self.hash.salt.as_bytes());
        let h1_plain = hasher.finalize();
        self.verify_h1(&h1_plain[..])
    }

    fn validate_password_storage(&self, storage: &str) -> bool {
        if storage.is_empty() {
            return false;
        }

        // Use strict decode success to detect hashed storage.
        // If decode fails, treat as legacy plaintext storage for compatibility.
        if let Some(h1) = decode_permanent_password_h1_from_storage(storage) {
            return self.verify_h1(&h1[..]);
        }

        // Legacy plaintext storage path.
        self.validate_password_plain(storage)
    }

    fn validate_preset_password_storage(&self, storage: &str, salt: &str) -> bool {
        if salt.is_empty() {
            return self.validate_password_plain(storage);
        }
        let Some(h1) = decode_preset_password_h1_from_storage(storage) else {
            return false;
        };
        self.verify_h1(&h1[..])
    }

    // This is coarse brute-force protection for the current temporary password value.
    // We only care whether the active temporary password itself was presented correctly,
    // not whether later authorization steps succeed. A successful temporary-password
    // match clears this state immediately, and the counter also resets whenever the
    // temporary password changes or is rotated.
    fn check_update_temporary_password(&self, temporary_password_success: bool) {
        const MAX_CONSECUTIVE_FAILURES: i32 = 10;
        #[derive(Default)]
        struct State {
            password: String,
            failures: i32,
        }
        lazy_static::lazy_static! {
            static ref TEMPORARY_PASSWORD_FAILURES: Mutex<State> =
                Mutex::new(State::default());
        }

        if !password::temporary_enabled() {
            return;
        }

        let mut state = TEMPORARY_PASSWORD_FAILURES.lock().unwrap();
        let current_password = password::temporary_password();
        if current_password.is_empty() {
            return;
        }
        if state.password != current_password {
            state.password = current_password;
            state.failures = 0;
        }

        if temporary_password_success {
            state.failures = 0;
            return;
        }
        state.failures += 1;

        if state.failures < MAX_CONSECUTIVE_FAILURES {
            return;
        }

        password::update_temporary_password();
        let new_password = password::temporary_password();
        log::warn!(
            "Temporary password rotated after too many consecutive wrong attempts: failures={}, ip={}",
            state.failures,
            self.ip,
        );
        state.password = new_password;
        state.failures = 0;
    }

    fn validate_password(&mut self, allow_permanent_password: bool) -> bool {
        if password::temporary_enabled() {
            let password = password::temporary_password();
            if self.validate_password_plain(&password) {
                self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::TemporaryPassword);
                raii::AuthedConnID::update_or_insert_session(
                    self.session_key(),
                    Some(password),
                    Some(false),
                );
                self.check_update_temporary_password(true);
                return true;
            }
        }
        // The server's decision about unattended access closes the
        // permanent password on every path, the logon screen fallback and a
        // preset password included (#1017). What was typed is never
        // compared with it then, so no answer tells a right permanent
        // password from a wrong one (W108)
        if (password::permanent_enabled() || allow_permanent_password) && permanent_password_refused() {
            log::info!("The permanent password was not tried: the server switched unattended access off for this computer");
            return false;
        }
        if permanent_password_allowed(allow_permanent_password) && self.matches_permanent_password() {
            self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::PermanentPassword);
            if allow_permanent_password && !password::permanent_enabled() {
                log::info!("Permanent password accepted via logon-screen fallback");
            }
            return true;
        }
        false
    }

    /// Whether the login's password is this computer's permanent password
    /// (its own, or the preset one when it has none).
    fn matches_permanent_password(&self) -> bool {
        // Strictly check storage usability before auth so malformed encrypted/hash storage
        // cannot fall back to being accepted as legacy plaintext.
        let (local_storage, local_salt) = Config::get_local_permanent_password_storage_and_salt();
        if !local_storage.is_empty() {
            local_permanent_password_storage_is_usable_for_auth(&local_storage, &local_salt)
                && self.validate_password_storage(&local_storage)
        } else {
            let (hard, salt) = Config::get_preset_password_storage_and_salt();
            preset_permanent_password_storage_is_usable_for_auth(&hard, &salt)
                && self.validate_preset_password_storage(&hard, &salt)
        }
    }

    fn is_recent_session(&mut self, tfa: bool) -> bool {
        SESSIONS
            .lock()
            .unwrap()
            .retain(|_, s| s.last_recv_time.lock().unwrap().elapsed() < SESSION_TIMEOUT);
        let session = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.to_owned());
        // last_recv_time is a mutex variable shared with connection, can be updated lively.
        if let Some(session) = session {
            if !self.lr.password.is_empty()
                && (tfa && session.tfa
                    || !tfa && self.validate_password_plain(&session.random_password))
            {
                if tfa {
                    self.set_conn_audit_two_factor(ConnAuditTwoFactor::Totp);
                } else {
                    self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::TemporaryPassword);
                }
                log::info!("is recent session");
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn is_permission_enabled_locally(enable_prefix_option: &str) -> bool {
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let access_mode = Config::get_option("access-mode");
            if access_mode == "full" {
                return true;
            } else if access_mode == "view" {
                return false;
            }
        }
        config::option2bool(
            enable_prefix_option,
            &Config::get_option(enable_prefix_option),
        )
    }

    /// Whether the organization's policy keeps the connection manager's
    /// switch `name` from turning its feature on.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn org_policy_blocks_switch(name: &str) -> bool {
        !crate::onboard::org_policy_allows_switch(name)
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn org_policy_blocks_switch(_name: &str) -> bool {
        false
    }

    fn permission(
        enable_prefix_option: &str,
        control_permissions: &Option<ControlPermissions>,
    ) -> bool {
        use hbb_common::rendezvous_proto::control_permissions::Permission;
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if !crate::onboard::quick_support_allows(enable_prefix_option) {
            return false;
        }
        // The organization's policy switched the feature off (NeoDesk):
        // off wins over the server's account features and the computer's
        // own setting
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if !crate::onboard::org_policy_allows(enable_prefix_option) {
            return false;
        }
        if let Some(control_permissions) = control_permissions {
            let permission = match enable_prefix_option {
                keys::OPTION_ENABLE_KEYBOARD => Some(Permission::keyboard),
                keys::OPTION_ENABLE_REMOTE_PRINTER => Some(Permission::remote_printer),
                keys::OPTION_ENABLE_CLIPBOARD => Some(Permission::clipboard),
                keys::OPTION_ENABLE_FILE_TRANSFER => Some(Permission::file),
                keys::OPTION_ENABLE_AUDIO => Some(Permission::audio),
                keys::OPTION_ENABLE_CAMERA => Some(Permission::camera),
                keys::OPTION_ENABLE_TERMINAL => Some(Permission::terminal),
                keys::OPTION_ENABLE_TUNNEL => Some(Permission::tunnel),
                keys::OPTION_ENABLE_REMOTE_RESTART => Some(Permission::restart),
                keys::OPTION_ENABLE_RECORD_SESSION => Some(Permission::recording),
                keys::OPTION_ENABLE_BLOCK_INPUT => Some(Permission::block_input),
                keys::OPTION_ENABLE_PRIVACY_MODE => Some(Permission::privacy_mode),
                _ => None,
            };
            if let Some(permission) = permission {
                if let Some(enabled) =
                    crate::get_control_permission(control_permissions.permissions, permission)
                {
                    return enabled;
                }
            }
        }
        Self::is_permission_enabled_locally(enable_prefix_option)
    }

    fn update_codec_on_login(&self) {
        use scrap::codec::{Encoder, EncodingUpdate::*};
        if let Some(o) = self.lr.clone().option.as_ref() {
            if let Some(q) = o.supported_decoding.clone().take() {
                Encoder::update(Update(self.inner.id(), q));
            } else {
                Encoder::update(NewOnlyVP9(self.inner.id()));
            }
        } else {
            Encoder::update(NewOnlyVP9(self.inner.id()));
        }
    }

    #[inline]
    fn enable_trusted_devices() -> bool {
        config::option2bool(
            keys::OPTION_ENABLE_TRUSTED_DEVICES,
            &Config::get_option(keys::OPTION_ENABLE_TRUSTED_DEVICES),
        )
    }

    /// Whether this computer offers a caller to trust it and honours a trust
    /// (skips the code). It needs the option on, and on Linux and macOS a
    /// signed-in person: at the login window the config is the root service's,
    /// which the person can't see or remove, so there is no offer there and no
    /// skipping either. Windows has one config, so it stays there. NeoDesk
    /// Headless has only the root process and no person, so it offers and
    /// counts like Windows, and the login-window rule does not apply to it
    /// (neo-stk/neodesk#1298).
    fn offers_trusted_device() -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let prelogin = crate::platform::is_prelogin() && !crate::headless::ENABLED;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let prelogin = false;
        Self::offers_trusted_device_when(Self::enable_trusted_devices(), prelogin)
    }

    /// Whether this computer offers a caller to trust it: only when trusted
    /// devices are turned on, and never at the login window, where no person
    /// is there to decide (neo-stk/neodesk#1298).
    fn offers_trusted_device_when(enabled: bool, prelogin: bool) -> bool {
        enabled && !prelogin
    }

    fn reset_session_scope_for_login(&mut self) {
        self.file_transfer = None;
        self.view_camera = false;
        self.terminal = false;
        self.port_forward_address.clear();
        self.terminal_persistent = false;
    }

    // Approval and whitelist decisions must stay bound to the same controller identity and
    // session scope across authentication retries.
    fn login_scope_digest(lr: &LoginRequest) -> [u8; 32] {
        let mut hasher = Sha256::new();
        // Length-prefixed so adjacent fields cannot alias.
        let mut push = |bytes: &[u8]| {
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        };
        push(lr.my_id.as_bytes());
        // Payloads are destructured exhaustively: a new field fails to compile until it is
        // either latched here or deliberately ignored.
        match lr.union.as_ref() {
            Some(login_request::Union::FileTransfer(ft)) => {
                let FileTransfer {
                    dir,
                    show_hidden,
                    special_fields: _,
                } = ft;
                push(b"file_transfer");
                push(dir.as_bytes());
                push(&[*show_hidden as u8]);
            }
            Some(login_request::Union::ViewCamera(vc)) => {
                let ViewCamera { special_fields: _ } = vc;
                push(b"view_camera");
            }
            Some(login_request::Union::Terminal(t)) => {
                let Terminal {
                    service_id,
                    special_fields: _,
                } = t;
                push(b"terminal");
                push(service_id.as_bytes());
            }
            Some(login_request::Union::PortForward(pf)) => {
                let PortForward {
                    host,
                    port,
                    // How the bytes travel, not where to
                    nd_frames: _,
                    multiplex: _,
                    special_fields: _,
                } = pf;
                push(b"port_forward");
                push(host.as_bytes());
                push(&port.to_le_bytes());
            }
            // Variants this build does not know execute as remote, so they latch as remote.
            None | Some(_) => push(b"remote"),
        }
        hasher.finalize().into()
    }

    // Logging only; security decisions compare digests.
    fn login_scope_kind(lr: &LoginRequest) -> &'static str {
        match lr.union.as_ref() {
            Some(login_request::Union::FileTransfer(_)) => "file_transfer",
            Some(login_request::Union::ViewCamera(_)) => "view_camera",
            Some(login_request::Union::Terminal(_)) => "terminal",
            Some(login_request::Union::PortForward(_)) => "port_forward",
            _ => "remote",
        }
    }

    async fn check_login_scope(&mut self, lr: &LoginRequest) -> bool {
        let requested = Self::login_scope_digest(lr);
        match self.login_scope {
            Some(initial) if initial != requested => {
                // self.lr still holds the first accepted request, whose scope is the latched one.
                log::warn!(
                    "Rejected login scope change: conn_id={}, initial={}, requested={}",
                    self.inner.id(),
                    Self::login_scope_kind(&self.lr),
                    Self::login_scope_kind(lr),
                );
                self.send_login_error_before_close("Connection not allowed").await;
                false
            }
            Some(_) => true,
            None => {
                self.login_scope = Some(requested);
                true
            }
        }
    }

    async fn handle_login_request_without_validation(&mut self, lr: &LoginRequest) {
        self.lr = lr.clone();
        self.peer_argb = crate::str2color(&format!("{}{}", &lr.my_id, &lr.my_platform), 0xff);
        if let Some(o) = lr.option.as_ref() {
            self.options_in_login = Some(o.clone());
        }
        // Trusted devices v2 (neodeskapp/neodesk#1298): a trusted caller skips
        // the second factor by signing this session with the key the device
        // stored for it. The caller's ID, name and platform are not proof; the
        // signature over this session's signed_id is, so a recorded login is
        // worth nothing on another session.
        if self.require_2fa.is_some()
            && self.stream.is_secured()
            && !lr.nd_trusted_key.is_empty()
            && !lr.nd_trusted_proof.is_empty()
            && Self::offers_trusted_device()
        {
            // Only over an encrypted session: an unencrypted one carries no real
            // handshake, so a caller that filled the parts itself must not pass
            // (neodeskapp/neodesk#1298).
            let identity = Config::get_key_pair().1;
            let binding = crate::trusted_device::Binding {
                device_id: &Config::get_id(),
                device_identity_key: &identity,
                caller_trusted_key: &lr.nd_trusted_key,
                device_handshake: &self.nd_session_signed_id,
                caller_handshake: &self.nd_session_caller_handshake,
            };
            // The key the caller sent must be one this device trusts for the
            // caller's ID; several accounts on one computer each have their own.
            let stored = Config::trusted_device_key_match(&lr.my_id, &lr.nd_trusted_key)
                .unwrap_or_default();
            if crate::trusted_device::accepts(
                &stored,
                &lr.nd_trusted_key,
                &binding,
                &lr.nd_trusted_proof,
            ) {
                log::info!("2FA bypassed by a trusted device");
                self.set_conn_audit_two_factor(ConnAuditTwoFactor::TrustedDevice);
                self.require_2fa = None;
            }
        }
        self.video_ack_required = lr.video_ack_required;
    }

    /// Why this terminal session opens no shell on NeoDesk Headless
    /// ([`crate::headless::shell_off`]).
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn nd_shell_off(&self) -> Option<String> {
        (crate::headless::ENABLED && self.terminal).then(crate::headless::shell_off).flatten()
    }

    /// NeoDesk Headless: starts the file helper as the shell account and
    /// puts it where the connection manager would be.
    #[cfg(any(target_os = "linux", windows))]
    fn start_file_helper(&mut self) -> Result<(), String> {
        let policy = crate::headless::policy();
        let user = crate::headless::resolve_run_as(
            self.nd_shell_run_as.as_deref(),
            &policy.user,
            &crate::headless::local_user(),
            crate::headless::root_allowed(),
        )
        .map_err(str::to_owned)?;
        let Some(para) = self.start_cm_ipc_para.take() else {
            return Err("the session already has a helper".to_owned());
        };
        #[cfg(target_os = "linux")]
        {
            let (child, stream) =
                super::file_helper::spawn(&user, self.inner.id()).map_err(|e| e.to_string())?;
            super::CHILD_PROCESS.lock().unwrap().push(child);
            tokio::spawn(async move {
                if let Err(err) = super::file_helper::bridge(stream, para.rx_to_cm, para.tx_from_cm).await {
                    log::info!("NeoDesk Headless: file helper bridge ends: {err}");
                }
            });
        }
        // On Windows the helper connects to its pipe once it runs; it ends
        // with the bridge, which owns it
        #[cfg(windows)]
        {
            let (helper, pipe) =
                super::file_helper::spawn(&user, self.inner.id()).map_err(|e| e.to_string())?;
            tokio::spawn(async move {
                let _helper = helper;
                let res = match super::file_helper::connected(pipe).await {
                    Ok(stream) => super::file_helper::bridge(stream, para.rx_to_cm, para.tx_from_cm).await,
                    Err(err) => Err(err),
                };
                if let Err(err) = res {
                    log::info!("NeoDesk Headless: file helper bridge ends: {err}");
                }
            });
        }
        Ok(())
    }

    /// Whether a terminal or file login at the sign-in screen may be asked
    /// about. Only a managed Mac asks.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn nd_may_ask_signed_out(&self, lr: &LoginRequest) -> Result<(), &'static str> {
        #[cfg(target_os = "macos")]
        if crate::root_channel::managing_server().is_some() {
            return crate::signed_out::may_ask(
                self.stream.is_secured(),
                self.nd_relay_uuid.as_deref().unwrap_or(""),
                &lr.nd_caller_secret,
                &lr.password,
            );
        }
        let _ = lr;
        Err(NOBODY_SIGNED_IN)
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn nd_may_ask_signed_out(&self, _lr: &LoginRequest) -> Result<(), &'static str> {
        Err(NOBODY_SIGNED_IN)
    }

    /// Whether a message is part of the session the server vouched for while
    /// nobody is signed in: the terminal's of a terminal, the files' of a
    /// file session, and nothing once somebody signed in.
    fn nd_signed_out_takes(&self, _msg: &Message) -> bool {
        #[cfg(target_os = "macos")]
        if self.nd_signed_out.as_ref().map_or(false, |granted| !crate::signed_out::over(granted)) {
            return match _msg.union.as_ref() {
                Some(message::Union::TerminalAction(_)) => self.terminal,
                Some(message::Union::FileAction(_) | message::Union::FileResponse(_)) => self.file_transfer.is_some(),
                _ => false,
            };
        }
        false
    }

    /// A relayed terminal or file login at the login window of a managed Mac
    /// (signed_out.rs). Returns whether the connection goes on.
    #[cfg(target_os = "macos")]
    async fn nd_signed_out_login(&mut self, secret: &str) -> bool {
        use crate::headless::Kind;
        let kind = if self.terminal { Kind::Terminal } else { Kind::Files };
        let session = self.nd_relay_uuid.clone().unwrap_or_default();
        match crate::signed_out::login(&session, secret, kind).await {
            Ok(granted) => {
                self.nd_shell_run_as = Some(granted.run_as.clone());
                self.nd_signed_out = Some(granted);
                // It ends with this connection, so no other one takes it over
                self.terminal_persistent = false;
                self.terminal_service_id = String::new();
                self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::Click);
                self.require_2fa.take();
                self.send_logon_response_and_keep_alive().await
            }
            Err(words) => {
                self.nd_audit.next_refusal = Some(hbb_common::audit::Refusal::BlockedByPolicy);
                self.send_login_error(words).await;
                sleep(1.).await;
                false
            }
        }
    }

    /// The file helper of such a session, where the connection manager would
    /// be.
    #[cfg(target_os = "macos")]
    fn start_signed_out_files(&mut self) -> ResultType<()> {
        let Some(granted) = self.nd_signed_out.as_ref() else {
            bail!("nobody is signed in");
        };
        let (program, args) = crate::signed_out::command(granted, Some(self.inner.id()))?;
        let mut command = std::process::Command::new(program);
        command.args(args);
        let Some(para) = self.start_cm_ipc_para.take() else {
            bail!("the session already has a helper");
        };
        let (child, stream) = super::file_helper::start(command)?;
        super::CHILD_PROCESS.lock().unwrap().push(child);
        tokio::spawn(async move {
            if let Err(err) = super::file_helper::bridge(stream, para.rx_to_cm, para.tx_from_cm).await {
                log::info!("signed out: the file helper's bridge ends: {err}");
            }
        });
        Ok(())
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn try_start_cm_ipc(&mut self) {
        // NeoDesk Headless has no connection manager; a file session gets
        // its helper once it is let in (start_file_helper)
        if crate::headless::ENABLED {
            return;
        }
        // Nor has a session at a Mac's login window (nd_signed_out_login)
        #[cfg(target_os = "macos")]
        if crate::common::serves_sign_in_screen() && (self.terminal || self.file_transfer.is_some()) {
            return;
        }
        if let Some(p) = self.start_cm_ipc_para.take() {
            tokio::spawn(async move {
                #[cfg(windows)]
                let tx_from_cm_clone = p.tx_from_cm.clone();
                if let Err(err) = start_ipc(p.rx_to_cm, p.tx_from_cm).await {
                    log::warn!("ipc to connection manager exit: {}", err);
                    // https://github.com/rustdesk/rustdesk-server-pro/discussions/382#discussioncomment-10525725, cm may start failed
                    #[cfg(windows)]
                    if !crate::platform::is_prelogin()
                        && !err.to_string().contains(crate::platform::EXPLORER_EXE)
                        && !crate::hbbs_http::sync::is_pro()
                    {
                        allow_err!(tx_from_cm_clone.send(Data::CmErr(err.to_string())));
                    }
                }
            });
            #[cfg(all(windows, feature = "flutter"))]
            std::thread::spawn(move || {
                if crate::is_server() && !crate::check_process("--tray", false) {
                    // In the person's session, also while the server serves
                    // the sign-in screen (neodesk#821)
                    crate::platform::windows::run_as_person(
                        vec!["--tray"],
                        crate::platform::windows::person_session_beside_own(),
                    )
                    .ok();
                }
            });
        }
    }

    async fn on_message(&mut self, msg: Message) -> bool {
        if let Some(message::Union::Misc(misc)) = &msg.union {
            // Move the CloseReason forward, as this message needs to be received when unauthorized, especially for kcp.
            if let Some(misc::Union::CloseReason(s)) = &misc.union {
                log::info!("receive close reason: {}", s);
                self.on_close("Peer close", true).await;
                raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
                return false;
            }
        }
        if self.authorized {
            if matches!(msg.union.as_ref(), Some(message::Union::LoginRequest(_))) {
                return true;
            }
            if let Some(message) = self.authorized_scope_violation(&msg) {
                return self.handle_authorized_scope_violation(message).await;
            }
            if crate::common::serves_sign_in_screen()
                && message_needs_person(&msg)
                && !self.nd_signed_out_takes(&msg)
            {
                log::warn!("#{} Left out: nobody is signed in", self.inner.id);
                return true;
            }
        }
        // After handling CloseReason messages, proceed to process other message types
        if let Some(message::Union::LoginRequest(lr)) = msg.union {
            if !self.check_login_scope(&lr).await {
                return false;
            }
            // A block of the device's IT refuses every new session, direct
            // or relayed (response/mod.rs); running ones go on
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            if crate::response::sessions_blocked() {
                log::info!("#{} Refused: new sessions are blocked by the device's IT", self.inner.id);
                self.send_login_error(crate::response::BLOCKED_TEXT).await;
                return false;
            }
            #[cfg(any(target_os = "linux", windows))]
            if crate::updater::headless::sessions_held() {
                log::info!("#{} Refused: NeoDesk is being updated", self.inner.id);
                self.send_login_error(crate::updater::headless::UPDATING_TEXT).await;
                return false;
            }
            self.awaiting_2fa = false;
            self.handle_login_request_without_validation(&lr).await;
            if self.authorized {
                return true;
            }
            self.reset_session_scope_for_login();
            if !self.check_id_whitelist().await {
                return false;
            }
            if crate::common::serves_sign_in_screen() && login_needs_person(lr.union.as_ref()) {
                if let Err(words) = self.nd_may_ask_signed_out(&lr) {
                    self.send_login_error(words).await;
                    sleep(1.).await;
                    return false;
                }
            }
            // Whoever gets a shell or the files of NeoDesk Headless comes with
            // the server's word, so an administrator has to allow it first
            if crate::server_rights::closes_headless() && login_needs_person(lr.union.as_ref()) {
                self.send_login_error(crate::server_rights::HEADLESS_CLOSED).await;
                sleep(1.).await;
                return false;
            }
            match lr.union {
                Some(login_request::Union::FileTransfer(ft)) => {
                    if !Self::permission(
                        keys::OPTION_ENABLE_FILE_TRANSFER,
                        &self.control_permissions,
                    ) {
                        self.send_login_error("No permission of file transfer")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.file_transfer = Some((ft.dir, ft.show_hidden));
                }
                Some(login_request::Union::ViewCamera(_vc)) => {
                    if !Self::permission(keys::OPTION_ENABLE_CAMERA, &self.control_permissions) {
                        self.send_login_error("No permission of viewing camera")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.view_camera = true;
                }
                Some(login_request::Union::Terminal(terminal)) => {
                    if !Self::permission(keys::OPTION_ENABLE_TERMINAL, &self.control_permissions) {
                        self.send_login_error("No permission of terminal").await;
                        sleep(1.).await;
                        return false;
                    }
                    #[cfg(target_os = "windows")]
                    if !lr.os_login.username.is_empty() && !crate::platform::is_installed() {
                        self.send_login_error("Supported only in the installed version.")
                            .await;
                        sleep(1.).await;
                        return false;
                    }

                    self.terminal = true;
                    if let Some(o) = self.options_in_login.as_ref() {
                        self.terminal_persistent =
                            o.terminal_persistent.enum_value() == Ok(BoolOption::Yes);
                    }
                    self.terminal_service_id = terminal.service_id;
                }
                Some(login_request::Union::PortForward(mut pf)) => {
                    if !Self::permission(keys::OPTION_ENABLE_TUNNEL, &self.control_permissions) {
                        self.send_login_error("No permission of IP tunneling").await;
                        sleep(1.).await;
                        return false;
                    }
                    let (addr, _is_rdp) = Self::normalize_port_forward_target(&mut pf);
                    self.port_forward_address = addr;
                }
                _ => {
                    if !self.check_privacy_mode_on().await {
                        return false;
                    }
                }
            }
            self.stream.set_send_timeout(send_timeout_of(&self.lr));

            if !crate::common::is_direct_ip_access(&lr.username) && lr.username != Config::get_id()
            {
                self.send_login_error_before_close(crate::client::LOGIN_MSG_OFFLINE)
                    .await;
                return false;
            }

            // NeoDesk Headless opens its shell as the shell account, also with
            // nobody signed in (fill_headless_terminal_token)
            #[cfg(target_os = "windows")]
            if self.terminal
                && !crate::headless::ENABLED
                && lr.os_login.username.trim().is_empty()
                && crate::platform::is_prelogin()
            {
                self.send_login_error(NOBODY_SIGNED_IN).await;
                sleep(1.).await;
                return false;
            }

            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if !should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                self.try_start_cm_ipc();
            }

            // https://github.com/rustdesk/rustdesk-server-pro/discussions/646
            // `is_logon` is used to check login with `OPTION_ALLOW_LOGON_SCREEN_PASSWORD` == "Y".
            // `is_logon_ui()` is a fallback for logon UI detection on Windows.
            #[cfg(target_os = "windows")]
            let is_logon = || {
                crate::platform::is_prelogin() || crate::platform::is_locked() || {
                    match crate::platform::is_logon_ui() {
                        Ok(result) => result,
                        Err(e) => {
                            log::error!("Failed to detect logon UI: {:?}", e);
                            false
                        }
                    }
                }
            };
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let is_logon = || crate::platform::is_prelogin() || crate::platform::is_locked();
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let is_logon = || crate::platform::is_prelogin();

            #[cfg(any(target_os = "android", target_os = "ios"))]
            let allow_logon_screen_password =
                crate::get_builtin_option(keys::OPTION_ALLOW_LOGON_SCREEN_PASSWORD) == "Y"
                    && is_logon();
            // The Companion takes no permanent password, on the logon screen
            // neither (A279)
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            let allow_logon_screen_password = {
                let option_on =
                    crate::get_builtin_option(keys::OPTION_ALLOW_LOGON_SCREEN_PASSWORD) == "Y";
                logon_fallback_allowed(option_on, option_on && is_logon())
            };

            // NeoDesk Headless (A282): nobody sits at the computer to click
            // Allow. A relayed terminal or file login without a password gets
            // in when the server vouches for its account under the shell's
            // rules, and is refused otherwise; the organization's
            // device_password setting, or a server without the route, leaves
            // the device password as the way in
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if crate::headless::ENABLED
                && (self.terminal || self.file_transfer.is_some())
                && lr.password.is_empty()
                && !should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username)
            {
                let session = self.nd_relay_uuid.clone().unwrap_or_default();
                let kind = if self.terminal {
                    crate::headless::Kind::Terminal
                } else {
                    crate::headless::Kind::Files
                };
                let decision = if !self.stream.is_secured() || session.is_empty() {
                    crate::headless::Decision::Refuse(
                        "Connect through the server's relay with an encrypted connection.".to_owned(),
                    )
                } else {
                    crate::headless::login(&session, &lr.nd_caller_secret, kind).await
                };
                match decision {
                    crate::headless::Decision::Allow { helper, run_as } => {
                        log::info!("NeoDesk Headless: the server vouched for {helper} ({})", kind.wire());
                        self.nd_shell_run_as = Some(run_as);
                        self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::Click);
                        self.require_2fa.take();
                        if !self.send_logon_response_and_keep_alive().await {
                            return false;
                        }
                        return true;
                    }
                    crate::headless::Decision::Refuse(words) => {
                        self.nd_audit.next_refusal =
                            Some(hbb_common::audit::Refusal::BlockedByPolicy);
                        self.send_login_error(words).await;
                        sleep(1.).await;
                        return false;
                    }
                    crate::headless::Decision::Password => {
                        self.send_login_error(crate::client::LOGIN_MSG_PASSWORD_EMPTY)
                            .await;
                        return true;
                    }
                }
            }

            // A managed Mac while nobody is signed in: the server's word alone
            // lets a terminal or a file session in, and nothing below may
            #[cfg(target_os = "macos")]
            if crate::common::serves_sign_in_screen() && (self.terminal || self.file_transfer.is_some()) {
                return self.nd_signed_out_login(&lr.nd_caller_secret).await;
            }

            // Unattended access on the Companion (A279): a relayed caller the
            // server vouches for gets in without Allow when the device's rule
            // allows it now, also on the logon screen and a locked computer;
            // every other caller is asked as before
            // (onboard caller_check_of decides which login is asked about: no
            // password, through the relay, with the caller secret)
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            if let Some(check) = crate::onboard::caller_check_of(
                self.stream.is_secured(),
                &lr.password,
                &lr.nd_caller_secret,
                self.nd_relay_uuid.as_deref(),
                should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username),
            ) {
                if self.nd_unattended_let_in(&check).await {
                    self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::Click);
                    self.require_2fa.take();
                    if !self.send_logon_response_and_keep_alive().await {
                        return false;
                    }
                    self.try_start_cm(lr.my_id, lr.my_name, self.authorized);
                    return true;
                }
            } else if !self.nd_unattended_asked {
                // An older caller without the secret: say why it needs Allow
                self.nd_unattended_asked = crate::onboard::note_login_without_secret(
                    self.stream.is_secured(),
                    !lr.password.is_empty(),
                    &lr.nd_caller_secret,
                    self.nd_relay_uuid.as_deref(),
                );
            }

            // The full client under the organization's ask_always: no
            // password lets anyone in (the permanent one, the logon screen
            // one, a recent session's), and the person allows every session
            // (onboard policy_login decides)
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            match crate::onboard::policy_login(!lr.password.is_empty()) {
                Some(crate::onboard::PolicyLogin::RefusePassword) => {
                    self.send_login_error(crate::onboard::POLICY_PASSWORD_REFUSED)
                        .await;
                    sleep(1.).await;
                    return false;
                }
                Some(crate::onboard::PolicyLogin::AskPerson) => {
                    if should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                        if let Some(keep_alive) =
                            self.prepare_terminal_login_for_authorization().await
                        {
                            return keep_alive;
                        }
                    }
                    self.nd_ask_person(lr.my_id, lr.my_name, &lr.nd_caller_secret)
                    .await;
                    if hbb_common::get_version_number(&lr.version)
                        >= hbb_common::get_version_number("1.2.0")
                    {
                        self.send_login_error(crate::client::LOGIN_MSG_NO_PASSWORD_ACCESS)
                            .await;
                    }
                    return true;
                }
                None => {}
            }

            // The Companion outside a Get help session lets in by click only,
            // whatever the option says, so the caller waits for Allow
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            let click_only = crate::onboard::click_only();
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let click_only = false;

            // Under the server's refusal of the permanent password only the
            // one-time password counts; without one the person's Allow is
            // the way in, whatever the approve mode (#1017)
            if ((click_only || password::approve_mode() == ApproveMode::Click)
                && !allow_logon_screen_password)
                || (password::approve_mode() == ApproveMode::Both || permanent_password_refused())
                    && !has_valid_password()
            {
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                    if let Some(keep_alive) = self.prepare_terminal_login_for_authorization().await
                    {
                        return keep_alive;
                    }
                }
                self.nd_ask_person(lr.my_id, lr.my_name, &lr.nd_caller_secret)
                    .await;
                if hbb_common::get_version_number(&lr.version)
                    >= hbb_common::get_version_number("1.2.0")
                {
                    self.send_login_error(crate::client::LOGIN_MSG_NO_PASSWORD_ACCESS)
                        .await;
                }
                return true;
            } else if self.is_recent_session(false) {
                if !self.send_logon_response_and_keep_alive().await {
                    return false;
                }
                self.try_start_cm(lr.my_id.clone(), lr.my_name.clone(), self.authorized);
            } else if lr.password.is_empty() {
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                    if let Some(keep_alive) = self.prepare_terminal_login_for_authorization().await
                    {
                        return keep_alive;
                    }
                }
                // Quick support: the person may accept by click only a
                // caller the server vouches for (A271); the caller's own ID
                // and name prove nothing
                #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                if self.nd_ask_for_caller(&lr.password, &lr.nd_caller_secret).await {
                    self.nd_ask_person(lr.my_id, lr.my_name, &lr.nd_caller_secret)
                    .await;
                    if hbb_common::get_version_number(&lr.version)
                        >= hbb_common::get_version_number("1.2.0")
                    {
                        self.send_login_error(crate::client::LOGIN_MSG_NO_PASSWORD_ACCESS)
                            .await;
                    }
                    return true;
                }
                self.nd_ask_person(lr.my_id, lr.my_name, &lr.nd_caller_secret)
                    .await;
                // Nobody can click Allow here: a caller who asked for
                // approval hears it (client/login_method.rs), any other one
                // has the password prompt open
                #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                let vouched = self.nd_caller.is_some();
                #[cfg(any(target_os = "android", target_os = "ios"))]
                let vouched = false;
                if password::approve_mode() == ApproveMode::Password && !vouched {
                    self.send_login_error(crate::client::LOGIN_MSG_PASSWORD_EMPTY)
                        .await;
                }
            } else {
                let (failure, res) = self.check_failure(0).await;
                if !res {
                    return true;
                }
                if !self.validate_password(allow_logon_screen_password) {
                    self.update_failure_with_scope(failure, false, 0, FailureScope::Default);
                    self.check_update_temporary_password(false);
                    // Under the server's refusal the caller hears why, the
                    // same for every password that isn't the one-time one
                    self.send_login_error(wrong_password_answer(
                        permanent_password_refused(),
                        password::permanent_enabled() || allow_logon_screen_password,
                    ))
                    .await;
                    self.nd_ask_person(lr.my_id, lr.my_name, &lr.nd_caller_secret)
                    .await;
                } else {
                    self.update_failure_with_scope(failure, true, 0, FailureScope::Default);
                    // The password was right: who the caller is, for the
                    // connection window (#673)
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    self.nd_name_password_caller(!lr.password.is_empty(), &lr.nd_caller_secret)
                        .await;
                    if !self.send_logon_response_and_keep_alive().await {
                        return false;
                    }
                    self.try_start_cm(lr.my_id, lr.my_name, self.authorized);
                }
            }
        } else if let Some(message::Union::Auth2fa(tfa)) = msg.union {
            // A 2FA response may arrive after click authorization has completed.
            // Ignore it unless this connection is still waiting for the response.
            if !self.awaiting_2fa {
                return true;
            }
            let (failure, res) = self.check_failure(1).await;
            if !res {
                return true;
            }
            if let Some(totp) = self.require_2fa.as_ref() {
                if let Ok(res) = totp.check_current(&tfa.code) {
                    if res {
                        self.update_failure(failure, true, 1);
                        self.require_2fa.take();
                        self.set_conn_audit_two_factor(ConnAuditTwoFactor::Totp);
                        raii::AuthedConnID::set_session_2fa(self.session_key());
                        if !self.send_logon_response_and_keep_alive().await {
                            return false;
                        }
                        self.try_start_cm(
                            self.lr.my_id.to_owned(),
                            self.lr.my_name.to_owned(),
                            self.authorized,
                        );
                        // Keep the key only over an encrypted session and only
                        // when it is a real trust public key: otherwise someone
                        // who changes the traffic of an unencrypted login could
                        // add their own key and be trusted for 90 days
                        // (neodeskapp/neodesk#1298).
                        if keeps_trusted_key(self.stream.is_secured(), &tfa.nd_trusted_key)
                            && Self::offers_trusted_device()
                        {
                            Config::add_trusted_device(TrustedDevice {
                                key: tfa.nd_trusted_key,
                                time: hbb_common::get_time(),
                                id: self.lr.my_id.clone(),
                                name: self.lr.my_name.clone(),
                                platform: self.lr.my_platform.clone(),
                            });
                        }
                    } else {
                        self.update_failure(failure, false, 1);
                        self.send_login_error(crate::client::LOGIN_MSG_2FA_WRONG)
                            .await;
                    }
                }
            }
        } else if let Some(message::Union::TestDelay(t)) = msg.union {
            if t.from_client {
                let mut msg_out = Message::new();
                msg_out.set_test_delay(t);
                self.inner.send(msg_out.into());
            } else {
                if let Some(tm) = self.last_test_delay {
                    self.last_test_delay = None;
                    let new_delay = tm.elapsed().as_millis() as u32;
                    video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_network_delay(self.inner.id(), new_delay);
                    self.network_delay = new_delay;
                }
            }
        } else if let Some(message::Union::SwitchSidesResponse(_s)) = msg.union {
            #[cfg(feature = "flutter")]
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if let Some(lr) = _s.lr.clone().take() {
                if let Ok(uuid) = uuid::Uuid::from_slice(_s.uuid.to_vec().as_ref()) {
                    if let Some(off) = take_switch_sides_uuid(&lr.my_id, &uuid) {
                        if lr.union.is_some() {
                            log::warn!(
                                "Rejected switch sides response for non-remote-desktop session; closing connection"
                            );
                            self.send_login_error_before_close("Connection not allowed")
                                .await;
                            return false;
                        }
                        self.reset_session_scope_for_login();
                        self.handle_login_request_without_validation(&lr).await;
                        // Switching sides authorizes without a password, so it must not bypass
                        // the whitelist, which can be a locked policy pushed by the server.
                        if !self.check_id_whitelist().await {
                            return false;
                        }
                        self.nd_keep_off(&off).await;
                        self.from_switch = true;
                        // Under the organization's ask_always the person
                        // allows this session too
                        if crate::onboard::policy_login(false).is_some() {
                            self.try_start_cm_ipc();
                            self.nd_ask_person(lr.my_id, lr.my_name, &lr.nd_caller_secret)
                                .await;
                            self.send_login_error(crate::client::LOGIN_MSG_NO_PASSWORD_ACCESS)
                                .await;
                            return true;
                        }
                        self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::SwitchSides);
                        if !self.send_logon_response_and_keep_alive().await {
                            return false;
                        }
                        self.try_start_cm(
                            lr.my_id.clone(),
                            lr.my_name.clone(),
                            self.authorized,
                        );
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        self.try_start_cm_ipc();
                    }
                }
            }
        } else if self.authorized {
            if self.is_port_forward() {
                return true;
            }
            // Input that doesn't reset the auto-disconnect timer but still means someone is
            // working remotely.
            if matches!(
                msg.union,
                Some(message::Union::Clipboard(_))
                    | Some(message::Union::MultiClipboards(_))
                    | Some(message::Union::FileAction(_))
                    | Some(message::Union::FileResponse(_))
                    | Some(message::Union::TerminalAction(_))
            ) {
                self.note_remote_activity();
            }
            match msg.union {
                #[allow(unused_mut)]
                Some(message::Union::MouseEvent(mut me)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    if let Err(e) = call_main_service_pointer_input("mouse", me.mask, me.x, me.y) {
                        log::debug!("call_main_service_pointer_input fail:{}", e);
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.peer_keyboard_enabled() {
                        self.note_input();
                        if is_left_up(&me) {
                            CLICK_TIME.store(get_time(), Ordering::SeqCst);
                        } else {
                            MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                        }
                        #[cfg(target_os = "macos")]
                        self.retina.on_mouse_event(&mut me, self.display_idx);
                        self.input_mouse(
                            me,
                            self.inner.id(),
                            self.lr.my_name.clone(),
                            self.peer_argb,
                            true,
                            self.show_my_cursor,
                        );
                    } else if self.show_my_cursor {
                        #[cfg(target_os = "macos")]
                        self.retina.on_mouse_event(&mut me, self.display_idx);
                        self.input_mouse(
                            me,
                            self.inner.id(),
                            self.lr.my_name.clone(),
                            self.peer_argb,
                            false,
                            true,
                        );
                    }
                    self.update_auto_disconnect_timer();
                }
                Some(message::Union::PointerDeviceEvent(pde)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    if let Err(e) = match pde.union {
                        Some(pointer_device_event::Union::TouchEvent(touch)) => match touch.union {
                            Some(touch_event::Union::PanStart(pan_start)) => {
                                call_main_service_pointer_input(
                                    "touch",
                                    4,
                                    pan_start.x,
                                    pan_start.y,
                                )
                            }
                            Some(touch_event::Union::PanUpdate(pan_update)) => {
                                call_main_service_pointer_input(
                                    "touch",
                                    5,
                                    pan_update.x,
                                    pan_update.y,
                                )
                            }
                            Some(touch_event::Union::PanEnd(pan_end)) => {
                                call_main_service_pointer_input("touch", 6, pan_end.x, pan_end.y)
                            }
                            _ => Ok(()),
                        },
                        _ => Ok(()),
                    } {
                        log::debug!("call_main_service_pointer_input fail:{}", e);
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.peer_keyboard_enabled() {
                        self.note_input();
                        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                        self.input_pointer(pde, self.inner.id());
                    }
                    self.update_auto_disconnect_timer();
                }
                #[cfg(any(target_os = "ios"))]
                Some(message::Union::KeyEvent(..)) => {}
                #[cfg(any(target_os = "android"))]
                Some(message::Union::KeyEvent(mut me)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    let key = match me.mode.enum_value() {
                        Ok(KeyboardMode::Map) => {
                            Some(crate::keyboard::keycode_to_rdev_key(me.chr()))
                        }
                        Ok(KeyboardMode::Translate) => {
                            if let Some(key_event::Union::Chr(code)) = me.union {
                                Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                    .filter(crate::keyboard::is_modifier);

                    let is_press =
                        (me.press || me.down) && !(crate::is_modifier(&me) || key.is_some());

                    if let Some(key) = key {
                        if is_press {
                            self.pressed_modifiers.insert(key);
                        } else {
                            self.pressed_modifiers.remove(&key);
                        }
                    }

                    let mut modifiers = vec![];

                    for key in self.pressed_modifiers.iter() {
                        if let Some(control_key) = map_key_to_control_key(key) {
                            modifiers.push(EnumOrUnknown::new(control_key));
                        }
                    }

                    me.modifiers = modifiers;

                    let encode_result = me.write_to_bytes();

                    match encode_result {
                        Ok(data) => {
                            let result = call_main_service_key_event(&data);
                            if let Err(e) = result {
                                log::debug!("call_main_service_key_event fail: {}", e);
                            }
                        }
                        Err(e) => {
                            log::debug!("encode key event fail: {}", e);
                        }
                    }
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                Some(message::Union::KeyEvent(me)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    if self.peer_keyboard_enabled() {
                        self.note_input();
                        // Every remote key press counts as a click for the
                        // connection manager (checkClickTime), not only
                        // Enter: its controls take keyboard focus, and Space
                        // or any other key from the remote side must not
                        // change them.
                        if is_enter(&me) || me.down || me.press {
                            CLICK_TIME.store(get_time(), Ordering::SeqCst);
                        }
                        // https://github.com/rustdesk/rustdesk/issues/8633
                        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);

                        let key = match me.mode.enum_value() {
                            Ok(KeyboardMode::Map) => {
                                Some(crate::keyboard::keycode_to_rdev_key(me.chr()))
                            }
                            Ok(KeyboardMode::Translate) => {
                                if let Some(key_event::Union::Chr(code)) = me.union {
                                    Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        }
                        .filter(crate::keyboard::is_modifier);

                        // handle all down as press
                        // fix unexpected repeating key on remote linux, seems also fix abnormal alt/shift, which
                        // make sure all key are released
                        // https://github.com/rustdesk/rustdesk/issues/6793
                        let is_press = if cfg!(target_os = "linux") {
                            (me.press || me.down) && !(crate::is_modifier(&me) || key.is_some())
                        } else {
                            me.press
                        };

                        if let Some(key) = key {
                            if is_press {
                                self.pressed_modifiers.insert(key);
                            } else {
                                self.pressed_modifiers.remove(&key);
                            }
                        }

                        if is_press {
                            match me.union {
                                Some(key_event::Union::Unicode(_))
                                | Some(key_event::Union::Seq(_)) => {
                                    self.input_key(me, false);
                                }
                                _ => {
                                    self.input_key(me, true);
                                }
                            }
                        } else {
                            self.input_key(me, false);
                        }
                    }
                    self.update_auto_disconnect_timer();
                }
                Some(message::Union::Clipboard(cb)) => {
                    if self.should_handle_text_clipboard_message() && self.clipboard_enabled() {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(vec![cb], ClipboardSide::Host);
                        // ios as the controlled side is actually not supported for now.
                        // The following code is only used to preserve the logic of handling text clipboard on mobile.
                        #[cfg(target_os = "ios")]
                        {
                            let content = if cb.compress {
                                hbb_common::compress::decompress(&cb.content)
                            } else {
                                cb.content.into()
                            };
                            if let Ok(content) = String::from_utf8(content) {
                                let data =
                                    HashMap::from([("name", "clipboard"), ("content", &content)]);
                                if let Ok(data) = serde_json::to_string(&data) {
                                    let _ = crate::flutter::push_global_event(
                                        crate::flutter::APP_TYPE_MAIN,
                                        data,
                                    );
                                }
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_clipboard(cb);
                    }
                }
                Some(message::Union::MultiClipboards(_mcb)) => {
                    if self.should_handle_text_clipboard_message() && self.clipboard_enabled() {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(_mcb.clipboards, ClipboardSide::Host);
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_multi_clipboards(_mcb);
                    }
                }
                #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                Some(message::Union::OsLogin(login)) => {
                    if self.is_authed_view_camera_conn() {
                        return true;
                    }
                    if self.peer_keyboard_enabled() {
                        self.type_auto_login(login.password).await;
                    }
                    self.update_auto_disconnect_timer();
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                Some(message::Union::Cliprdr(clip)) => {
                    if let Some(cliprdr::Union::Files(files)) = &clip.union {
                        self.post_file_audit(
                            FileAuditType::RemoteReceive,
                            "",
                            files
                                .files
                                .iter()
                                .map(|f| (f.name.clone(), f.size as i64))
                                .collect::<Vec<(String, i64)>>(),
                            json!({}),
                        );
                    } else if let Some(clip) = msg_2_clip(clip) {
                        #[cfg(target_os = "windows")]
                        {
                            self.send_to_cm(ipc::Data::ClipboardFile(clip));
                        }
                        #[cfg(feature = "unix-file-copy-paste")]
                        if crate::is_support_file_copy_paste(&self.lr.version) {
                            let mut out_msgs = vec![];

                            #[cfg(target_os = "macos")]
                            if clipboard::platform::unix::macos::should_handle_msg(&clip) {
                                if let Err(e) = clipboard::ContextSend::make_sure_enabled() {
                                    log::error!("failed to restart clipboard context: {}", e);
                                } else {
                                    let _ =
                                        clipboard::ContextSend::proc(|context| -> ResultType<()> {
                                            context
                                                .server_clip_file(self.inner.id(), clip)
                                                .map_err(|e| e.into())
                                        });
                                }
                            } else {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            #[cfg(not(target_os = "macos"))]
                            {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            for msg in out_msgs.into_iter() {
                                if let Some(message::Union::Cliprdr(cliprdr)) = msg.union.as_ref() {
                                    if let Some(cliprdr::Union::Files(files)) =
                                        cliprdr.union.as_ref()
                                    {
                                        self.post_file_audit(
                                            FileAuditType::RemoteSend,
                                            "",
                                            files
                                                .files
                                                .iter()
                                                .map(|f| (f.name.clone(), f.size as i64))
                                                .collect::<Vec<(String, i64)>>(),
                                            json!({}),
                                        );
                                        continue;
                                    }
                                }
                                self.send(msg).await;
                            }
                        }
                    }
                }
                Some(message::Union::FileAction(fa)) => {
                    let mut handle_fa = self.file_transfer.is_some();
                    if !handle_fa {
                        if let Some(file_action::Union::Send(s)) = fa.union.as_ref() {
                            if JobType::from_proto(s.file_type) == JobType::Printer {
                                handle_fa = true;
                            }
                        }
                    }
                    if handle_fa {
                        if self.delayed_read_dir.is_some() {
                            if let Some(file_action::Union::ReadDir(rd)) = fa.union {
                                self.delayed_read_dir = Some((rd.path, rd.include_hidden, false));
                            }
                            return true;
                        }
                        if crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) == "Y" {
                            let mut job_id = None;
                            match &fa.union {
                                Some(file_action::Union::Send(s)) => {
                                    job_id = Some(s.id);
                                }
                                Some(file_action::Union::RemoveFile(rf)) => {
                                    job_id = Some(rf.id);
                                }
                                Some(file_action::Union::Rename(r)) => {
                                    job_id = Some(r.id);
                                }
                                Some(file_action::Union::Create(c)) => {
                                    job_id = Some(c.id);
                                }
                                Some(file_action::Union::RemoveDir(rd)) => {
                                    job_id = Some(rd.id);
                                }
                                _ => {}
                            }
                            if let Some(job_id) = job_id {
                                self.send(fs::new_error(job_id, "one-way-file-transfer-tip", 0))
                                    .await;
                                return true;
                            }
                        }
                        // Android is scoped-storage only: reject any peer supplied path that
                        // escapes the app workspace before it reaches the filesystem.
                        #[cfg(target_os = "android")]
                        {
                            // (path, job id, allow empty) of the peer supplied path this action
                            // operates on.
                            let checked: Option<(&str, i32, bool)> = match &fa.union {
                                Some(file_action::Union::ReadEmptyDirs(rd)) => {
                                    Some((rd.path.as_str(), -1, false))
                                }
                                Some(file_action::Union::ReadDir(rd)) => {
                                    Some((rd.path.as_str(), 0, true))
                                }
                                Some(file_action::Union::AllFiles(f)) => {
                                    Some((f.path.as_str(), f.id, false))
                                }
                                Some(file_action::Union::Send(s)) => {
                                    // Printer jobs read from memory, `path` is only a lookup key.
                                    if JobType::from_proto(s.file_type) == JobType::Generic {
                                        Some((s.path.as_str(), s.id, false))
                                    } else {
                                        None
                                    }
                                }
                                Some(file_action::Union::Receive(r)) => {
                                    Some((r.path.as_str(), r.id, false))
                                }
                                Some(file_action::Union::RemoveDir(d)) => {
                                    Some((d.path.as_str(), d.id, false))
                                }
                                Some(file_action::Union::RemoveFile(f)) => {
                                    Some((f.path.as_str(), f.id, false))
                                }
                                Some(file_action::Union::Create(c)) => {
                                    Some((c.path.as_str(), c.id, false))
                                }
                                Some(file_action::Union::Rename(r)) => {
                                    Some((r.path.as_str(), r.id, false))
                                }
                                _ => None,
                            };
                            if let Some((path, job_id, allow_empty)) = checked {
                                if !crate::common::is_peer_path_allowed(path, allow_empty) {
                                    log::warn!(
                                        "Reject file action outside the app workspace: {}",
                                        path
                                    );
                                    if job_id >= 0 {
                                        self.send(fs::new_error(job_id, "Permission denied", -1))
                                            .await;
                                    }
                                    return true;
                                }
                            }
                            if let Some(file_action::Union::Rename(r)) = &fa.union {
                                let destination = std::path::Path::new(&r.path)
                                    .parent()
                                    .map(|parent| parent.join(&r.new_name));
                                let allowed = destination
                                    .as_deref()
                                    .and_then(std::path::Path::to_str)
                                    .map_or(false, |path| {
                                        crate::common::is_peer_path_allowed(path, false)
                                    });
                                if !allowed {
                                    log::warn!(
                                        "Reject rename destination outside the app workspace: {:?}",
                                        destination
                                    );
                                    self.send(fs::new_error(r.id, "Permission denied", -1))
                                        .await;
                                    return true;
                                }
                            }
                        }
                        match fa.union {
                            Some(file_action::Union::ReadEmptyDirs(rd)) => {
                                self.read_empty_dirs(&rd.path, rd.include_hidden);
                            }
                            Some(file_action::Union::ReadDir(rd)) => {
                                self.read_dir(&rd.path, rd.include_hidden, false);
                            }
                            Some(file_action::Union::AllFiles(f)) => {
                                if crate::common::need_fs_cm_send_files() {
                                    self.send_fs(ipc::FS::ReadAllFiles {
                                        path: f.path,
                                        id: f.id,
                                        include_hidden: f.include_hidden,
                                        conn_id: self.inner.id(),
                                    });
                                } else {
                                    match fs::get_recursive_files(&f.path, f.include_hidden) {
                                        Err(err) => {
                                            log::error!(
                                                "Failed to get recursive files for {}: {}",
                                                f.path,
                                                err
                                            );
                                            self.send(fs::new_error(f.id, err, -1)).await;
                                        }
                                        Ok(files) => {
                                            if let Err(msg) =
                                                crate::ui_cm_interface::check_file_count_limit(
                                                    files.len(),
                                                )
                                            {
                                                self.send(fs::new_error(f.id, msg, -1)).await;
                                            } else {
                                                self.send(fs::new_dir(f.id, f.path, files)).await;
                                            }
                                        }
                                    }
                                }
                            }
                            Some(file_action::Union::Send(s)) => {
                                // server to client
                                let id = s.id;
                                let path = s.path.clone();
                                let job_type = JobType::from_proto(s.file_type);
                                match job_type {
                                    JobType::Generic => {
                                        // Data protection (#1464): the gate judges each real file
                                        // this computer sends out, by its final name. For a folder
                                        // that is every entry of the read job, not the folder's own
                                        // path — so the gate runs in `process_new_read_job` (one
                                        // entry or many, before the listing goes out) on this side,
                                        // and in `handle_read_job_init_result` where the CM reads.
                                        let od = can_enable_overwrite_detection(
                                            get_version_number(&self.lr.version),
                                        );
                                        if crate::common::need_fs_cm_send_files() {
                                            // Delegate file reading to CM on Windows
                                            self.cm_read_job_ids.insert(id);
                                            self.send_fs(ipc::FS::ReadFile {
                                                path,
                                                id,
                                                file_num: s.file_num,
                                                include_hidden: s.include_hidden,
                                                conn_id: self.inner.id(),
                                                overwrite_detection: od,
                                                pipelined: true,
                                                skip_unreadable: s.skip_unreadable,
                                            });
                                        } else {
                                            // Handle file reading in Connection on non-Windows
                                            let data_source =
                                                fs::DataSource::FilePath(PathBuf::from(&path));
                                            self.create_and_start_read_job(
                                                id,
                                                job_type,
                                                data_source,
                                                s.file_num,
                                                s.include_hidden,
                                                od,
                                                path,
                                                true, // check file count limit
                                            )
                                            .await;
                                            if let Some(job) = fs::get_job(id, &mut self.read_jobs)
                                            {
                                                job.skip_unreadable = s.skip_unreadable;
                                            }
                                        }
                                    }
                                    JobType::Printer => {
                                        #[cfg(all(target_os = "windows", feature = "flutter"))]
                                        let data = {
                                            // It may have been taken back since the offer
                                            let allowed = Self::permission(
                                                keys::OPTION_ENABLE_REMOTE_PRINTER,
                                                &self.control_permissions,
                                            );
                                            if !allowed {
                                                self.send_remote_printing_disallowed().await;
                                            }
                                            self.print_offers.fetch(&path, id, allowed)
                                        };
                                        #[cfg(not(all(target_os = "windows", feature = "flutter")))]
                                        let data: Option<Vec<u8>> = None;
                                        if let Some(data) = data {
                                            let data_source = fs::DataSource::MemoryCursor(
                                                std::io::Cursor::new(data),
                                            );
                                            // Printer jobs don't need file count limit check
                                            self.create_and_start_read_job(
                                                id,
                                                job_type,
                                                data_source,
                                                s.file_num,
                                                s.include_hidden,
                                                true, // always enable overwrite detection for printer
                                                path,
                                                false, // no file count limit for printer
                                            )
                                            .await;
                                        } else {
                                            // Ignore this message if the printer data is not found
                                            return true;
                                        }
                                    }
                                }
                                self.file_transferred = true;
                            }
                            Some(file_action::Union::Receive(r)) => {
                                // client to server
                                // note: 1.1.10 introduced identical file detection, which breaks original logic of send/recv files
                                // whenever got send/recv request, check peer version to ensure old version of rustdesk
                                // Data protection (#1464): judge each incoming file by its
                                // final name before it is written. A blocked file is not
                                // written here — its write blocks are dropped
                                // (dlp_blocked_recv) and the caller is told it failed — so
                                // the rest of a folder still arrive and the person sees which
                                // were left out. The file index is the write block's file_num
                                // (fs::TransferJob::write_block indexes `files` by it).
                                self.dlp_blocked_recv.retain(|(id, _)| *id != r.id);
                                let mut dlp_blocked_nums: Vec<i32> = Vec::new();
                                let mut tally =
                                    crate::hbbs_http::data_protection::Tally::default();
                                // Load the kept policies once for the whole transfer, not per
                                // file of a folder (#1464).
                                crate::hbbs_http::data_protection::load_kept();
                                for (i, f) in r.files.iter().enumerate() {
                                    // Judge the real path written here (base joined with the
                                    // entry name), not the entry name alone — a single file's
                                    // name is often empty and the name is in r.path (#1464).
                                    let judged = crate::dataprotection::final_path(&r.path, &f.name);
                                    match file_receive_gate(&judged) {
                                        FileSendGate::Block(_, hit) => {
                                            self.dlp_blocked_recv.insert((r.id, i as i32));
                                            dlp_blocked_nums.push(i as i32);
                                            tally.add(hit, &judged);
                                        }
                                        FileSendGate::Log(hit) => tally.add(hit, &judged),
                                        FileSendGate::Allow => {}
                                    }
                                }
                                // One event for the whole upload (#1464).
                                tally.report("incoming");
                                tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
                                if crate::dataprotection::blocks_the_whole_job(
                                    r.files.len(),
                                    dlp_blocked_nums.len(),
                                ) {
                                    // Every file is blocked: fail the whole upload and never
                                    // open a write job, like the download direction (#1464).
                                    self.send(fs::new_error(
                                        r.id,
                                        crate::dataprotection::BLOCKED_MESSAGE,
                                        -1,
                                    ))
                                    .await;
                                } else {
                                    let od = can_enable_overwrite_detection(get_version_number(
                                        &self.lr.version,
                                    ));
                                    self.send_fs(ipc::FS::NewWrite {
                                        path: r.path.clone(),
                                        id: r.id,
                                        file_num: r.file_num,
                                        files: r
                                            .files
                                            .to_vec()
                                            .drain(..)
                                            .map(|f| (f.name, f.modified_time))
                                            .collect(),
                                        overwrite_detection: od,
                                        total_size: r.total_size,
                                        conn_id: self.inner.id(),
                                    });
                                    // Skip each blocked file on the caller, so it drops that
                                    // file and the rest of the job goes on. A plain error
                                    // would make the caller remove the whole job (#1464).
                                    for file_num in dlp_blocked_nums {
                                        self.send(fs::new_skip_error(r.id, crate::dataprotection::BLOCKED_MESSAGE.to_string(), file_num))
                                            .await;
                                    }
                                    self.nd_audit_transfer_begins(r.id, true, &r.path, || {
                                        r.files.iter().map(|f| (f.name.clone(), f.size as i64)).collect()
                                    });
                                    self.post_file_audit(
                                        FileAuditType::RemoteReceive,
                                        &r.path,
                                        Self::get_files_for_audit(fs::JobType::Generic, r.files),
                                        json!({}),
                                    );
                                    self.file_transferred = true;
                                }
                            }
                            Some(file_action::Union::RemoveDir(d)) => {
                                self.send_fs(ipc::FS::RemoveDir {
                                    path: d.path.clone(),
                                    id: d.id,
                                    recursive: d.recursive,
                                });
                                self.file_remove_log_control.on_remove_dir(d);
                            }
                            Some(file_action::Union::RemoveFile(f)) => {
                                self.send_fs(ipc::FS::RemoveFile {
                                    path: f.path.clone(),
                                    id: f.id,
                                    file_num: f.file_num,
                                });
                                self.file_remove_log_control.on_remove_file(f);
                            }
                            Some(file_action::Union::Create(c)) => {
                                self.send_fs(ipc::FS::CreateDir {
                                    path: c.path.clone(),
                                    id: c.id,
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "create_dir".to_string(),
                                    serde_json::to_string(&FileActionLog {
                                        id: c.id,
                                        conn_id: self.inner.id(),
                                        path: c.path,
                                        dir: true,
                                    })
                                    .unwrap_or_default(),
                                )));
                            }
                            Some(file_action::Union::Cancel(c)) => {
                                self.dlp_blocked_recv.retain(|(id, _)| *id != c.id);
                                self.dlp_blocked_send.retain(|(id, _)| *id != c.id);
                                self.send_fs(ipc::FS::CancelWrite { id: c.id });
                                if self.cm_read_job_ids.remove(&c.id) {
                                    // The connection manager's read for this
                                    // side stopped: what went out
                                    self.nd_audit_transfer_end(
                                        false,
                                        c.id,
                                        hbb_common::audit::TransferResult::Cancelled,
                                        None,
                                        None,
                                    );
                                }
                                self.send_fs(ipc::FS::CancelRead {
                                    id: c.id,
                                    conn_id: self.inner.id(),
                                });
                                if let Some(job) = fs::remove_job(c.id, &mut self.read_jobs) {
                                    // This side's read job stopped: what it read
                                    self.nd_audit_transfer_end(
                                        false,
                                        c.id,
                                        hbb_common::audit::TransferResult::Cancelled,
                                        None,
                                        Some(job.finished_size()),
                                    );
                                    self.send_to_cm(ipc::Data::FileTransferLog((
                                        "transfer".to_string(),
                                        fs::serialize_transfer_job(&job, false, true, ""),
                                    )));
                                }
                            }
                            Some(file_action::Union::SendConfirm(r)) => {
                                if let Some(job) = fs::get_job(r.id, &mut self.read_jobs) {
                                    job.confirm(&r).await;
                                } else if self.cm_read_job_ids.contains(&r.id) {
                                    // Forward to CM for CM-read jobs
                                    self.send_fs(ipc::FS::SendConfirmForRead {
                                        id: r.id,
                                        file_num: r.file_num,
                                        skip: r.skip(),
                                        offset_blk: r.offset_blk(),
                                        conn_id: self.inner.id(),
                                    });
                                } else {
                                    if let Ok(sc) = r.write_to_bytes() {
                                        self.send_fs(ipc::FS::SendConfirm(sc));
                                    }
                                }
                            }
                            Some(file_action::Union::NdContentHash(r)) => {
                                if let Some(job) = fs::get_job(r.id, &mut self.read_jobs) {
                                    let answer = job.answer_content_hash(&r);
                                    let mut inner = self.inner.clone();
                                    tokio::spawn(
                                        async move { inner.send(Arc::new(answer.await)) },
                                    );
                                } else if self.cm_read_job_ids.contains(&r.id) {
                                    if let Ok(r) = r.write_to_bytes() {
                                        self.send_fs(ipc::FS::ContentHashForRead(r));
                                    }
                                }
                            }
                            Some(file_action::Union::Rename(r)) => {
                                // Data protection (#1464): a rename to or from a
                                // blocked ending counts like a transfer; a block
                                // stops it before the file is touched.
                                let gate = file_rename_gate(&r.path, &r.new_name);
                                tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
                                if let FileSendGate::Block(msg, _) = gate {
                                    self.send(fs::new_error(r.id, msg, -1)).await;
                                    return true;
                                }
                                self.send_fs(ipc::FS::Rename {
                                    id: r.id,
                                    path: r.path.clone(),
                                    new_name: r.new_name.clone(),
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "rename".to_string(),
                                    serde_json::to_string(&FileRenameLog {
                                        conn_id: self.inner.id(),
                                        path: r.path,
                                        new_name: r.new_name,
                                    })
                                    .unwrap_or_default(),
                                )));
                            }
                            _ => {}
                        }
                    }
                }
                Some(message::Union::FileResponse(fr)) => match fr.union {
                    Some(file_response::Union::Block(block)) => {
                        // Data protection (#1464): drop a block of a file a policy
                        // blocked, so not one byte of it is written here. Covers a
                        // resume too — the resumed blocks carry the same file_num.
                        if self.dlp_blocked_recv.contains(&(block.id, block.file_num)) {
                            return true;
                        }
                        self.send_fs(ipc::FS::WriteBlock {
                            id: block.id,
                            file_num: block.file_num,
                            data: block.data,
                            compressed: block.compressed,
                        });
                    }
                    Some(file_response::Union::Done(d)) => {
                        if self.dlp_blocked_recv.contains(&(d.id, d.file_num)) {
                            return true;
                        }
                        self.send_fs(ipc::FS::WriteDone {
                            id: d.id,
                            file_num: d.file_num,
                        });
                    }
                    Some(file_response::Union::Digest(d)) => {
                        // A blocked upload file (#1464): the sender waits for a
                        // SendConfirm after its digest, so answer Skip — the same
                        // message an existing file leads to (ui_cm_interface
                        // upload_answer) — to move its job on. The skipped error
                        // that names the file was already sent once when the job
                        // started; dropping the digest would hang the job.
                        if self.dlp_blocked_recv.contains(&(d.id, d.file_num)) {
                            self.send(fs::new_send_confirm(FileTransferSendConfirmRequest {
                                id: d.id,
                                file_num: d.file_num,
                                union: Some(file_transfer_send_confirm_request::Union::Skip(true)),
                                ..Default::default()
                            }))
                            .await;
                            return true;
                        }
                        self.send_fs(ipc::FS::CheckDigest {
                            id: d.id,
                            file_num: d.file_num,
                            file_size: d.file_size,
                            last_modified: d.last_modified,
                            is_upload: true,
                            is_resume: d.is_resume,
                            content_hash: d.nd_content_hash,
                        })
                    }
                    Some(file_response::Union::NdContentHash(h)) => {
                        if let Ok(h) = h.write_to_bytes() {
                            self.send_fs(ipc::FS::ContentHash(h));
                        }
                    }
                    Some(file_response::Union::Error(e)) => {
                        self.send_fs(ipc::FS::WriteError {
                            id: e.id,
                            file_num: e.file_num,
                            err: e.error,
                        });
                    }
                    _ => {}
                },
                Some(message::Union::Misc(misc)) => match misc.union {
                    Some(misc::Union::SwitchDisplay(s)) => {
                        self.handle_switch_display(s).await;
                    }
                    Some(misc::Union::CaptureDisplays(displays)) => {
                        let add = displays.add.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let sub = displays.sub.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let set = displays.set.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        self.capture_displays(&add, &sub, &set).await;
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ToggleVirtualDisplay(t)) => {
                        if !self.view_camera {
                            self.toggle_virtual_display(t).await;
                        }
                    }
                    Some(misc::Union::TogglePrivacyMode(t)) => {
                        if !self.view_camera {
                            self.toggle_privacy_mode(t).await;
                        }
                    }
                    Some(misc::Union::ChatMessage(c)) => {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        crate::onboard::note_chat(&c.text);
                        self.send_to_cm(ipc::Data::ChatMessage { text: c.text });
                        self.chat_unanswered = true;
                        self.update_auto_disconnect_timer();
                    }
                    Some(misc::Union::Option(o)) => {
                        if self.authed_conn_type() == Some(AuthConnType::Remote) {
                            self.update_options(&o).await;
                        } else if let Some(option) = self.scoped_update_option_message(&o) {
                            self.update_options(&option).await;
                        }
                    }
                    Some(misc::Union::RefreshVideo(r)) => {
                        if self.should_handle_render_broadcast_message() {
                            if r {
                                // Refresh all videos.
                                // Compatibility with old versions and sciter(remote).
                                self.refresh_video_display(None);
                            }
                            self.update_auto_disconnect_timer();
                        }
                    }
                    Some(misc::Union::RefreshVideoDisplay(display)) => {
                        if self.should_handle_render_broadcast_message() {
                            self.refresh_video_display(Some(display as usize));
                            self.update_auto_disconnect_timer();
                        }
                    }
                    Some(misc::Union::VideoReceived(_)) => {
                        video_service::notify_video_frame_fetched_by_conn_id(
                            self.inner.id,
                            Some(Instant::now().into()),
                        );
                    }
                    Some(misc::Union::RestartRemoteDevice(_)) => {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if self.restart {
                            // force_reboot, not work on linux vm and macos 14
                            #[cfg(any(target_os = "linux", target_os = "windows"))]
                            match system_shutdown::force_reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            match system_shutdown::reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                        }
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ElevationRequest(r)) => match r.union {
                        Some(elevation_request::Union::Direct(_)) => {
                            self.handle_elevation_request(portable_client::StartPara::Direct)
                                .await;
                        }
                        Some(elevation_request::Union::Logon(r)) => {
                            self.handle_elevation_request(portable_client::StartPara::Logon(
                                r.username, r.password,
                            ))
                            .await;
                        }
                        _ => {}
                    },
                    Some(misc::Union::AudioFormat(format)) => {
                        if plays_callers_sound(self.disable_audio, self.voice_calling) {
                            // Drop the audio sender previously.
                            drop(std::mem::replace(&mut self.audio_sender, None));
                            self.audio_sender = Some(start_audio_thread());
                            self.audio_sender
                                .as_ref()
                                .map(|a| allow_err!(a.send(MediaData::AudioFormat(format))));
                        }
                    }
                    #[cfg(feature = "flutter")]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::SwitchSidesRequest(s)) => {
                        if let Ok(uuid) = uuid::Uuid::from_slice(&s.uuid.to_vec()[..]) {
                            if let Err(why) = self.nd_switch_sides(uuid).await {
                                // The caller's app closes its window by itself
                                log::warn!("#{} Not switching sides: {why}", self.inner.id);
                            }
                            self.on_close("switch sides", false).await;
                            return false;
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeResolution(r)) => {
                        if !self.view_camera {
                            self.change_resolution(None, &r);
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeDisplayResolution(dr)) => {
                        if !self.view_camera {
                            self.change_resolution(Some(dr.display as _), &dr.resolution);
                        }
                    }
                    Some(misc::Union::AutoAdjustFps(fps)) => video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_auto_adjust_fps(self.inner.id(), fps),
                    Some(misc::Union::ClientRecordStatus(status)) => {
                        video_service::VIDEO_QOS
                            .lock()
                            .unwrap()
                            .user_record(self.inner.id(), status);
                        // The person here sees that the caller records the session
                        self.nd_client_records = status;
                        self.nd_sync_recorded();
                    }
                    #[cfg(windows)]
                    Some(misc::Union::SelectedSid(sid)) => {
                        if let Some(current_process_sid) =
                            crate::platform::get_current_process_session_id()
                        {
                            let sessions = crate::platform::get_available_sessions(false);
                            if crate::platform::is_installed()
                                && crate::platform::is_share_rdp()
                                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                                && sessions.len() > 1
                                && current_process_sid != sid
                                && sessions.iter().any(|e| e.sid == sid)
                            {
                                std::thread::spawn(move || {
                                    let _ = ipc::connect_to_user_session(Some(sid));
                                });
                                return false;
                            }
                            if self.file_transfer.is_some() {
                                if let Some((dir, show_hidden, or_home)) = self.delayed_read_dir.take() {
                                    self.read_dir(&dir, show_hidden, or_home);
                                }
                            } else if self.view_camera {
                                self.try_sub_camera_displays();
                            } else if !self.terminal {
                                self.try_sub_monitor_services();
                            }
                        }
                    }
                    Some(misc::Union::MessageQuery(mq)) => {
                        if let Some(msg_out) = video_service::make_display_changed_msg(
                            mq.switch_display as _,
                            None,
                            self.video_source(),
                        ) {
                            self.send(msg_out).await;
                        }
                    }
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    Some(misc::Union::PluginRequest(p)) => {
                        if p.id == super::nd_signin::ID_SIGNIN {
                            self.on_nd_signin(&p.content, super::nd_signin::FORMAT);
                        } else if p.id == super::nd_signin::ID_SIGNIN2 {
                            self.on_nd_signin(&p.content, crate::nd_packet::FORMAT);
                        }
                    }
                    _ => {}
                },
                Some(message::Union::AudioFrame(frame)) => {
                    if plays_callers_sound(self.disable_audio, self.voice_calling) {
                        if let Some(sender) = &self.audio_sender {
                            allow_err!(sender.send(MediaData::AudioFrame(Box::new(frame))));
                        } else {
                            const MISSING_SENDER_LOG_INTERVAL: Duration = Duration::from_secs(60);
                            hbb_common::throttled_log!(
                                MISSING_SENDER_LOG_INTERVAL,
                                warn,
                                "Processing audio frame without the voice call audio sender."
                            );
                        }
                    }
                }
                Some(message::Union::VoiceCallRequest(request)) => {
                    if request.is_connect {
                        self.voice_call_request_timestamp = Some(
                            NonZeroI64::new(request.req_timestamp)
                                .unwrap_or(NonZeroI64::new(get_time()).unwrap()),
                        );
                        // Notify the connection manager.
                        self.send_to_cm(Data::VoiceCallIncoming);
                    } else {
                        self.close_voice_call().await;
                    }
                }
                Some(message::Union::VoiceCallResponse(_response)) => {
                    // TODO: Maybe we can do a voice call from cm directly.
                }
                Some(message::Union::ScreenshotRequest(request)) => {
                    // Requests are kept until their display is captured, so one that names no
                    // display would stay in the global map for the life of the process.
                    if !is_known_display(
                        request.display,
                        Self::screenshot_source_count(self.video_source()),
                    ) {
                        let mut response = ScreenshotResponse::new();
                        response.sid = request.sid;
                        response.msg =
                            "Failed to take screenshot, please try again later.".to_owned();
                        let mut msg_out = Message::new();
                        msg_out.set_screenshot_response(response);
                        self.send(msg_out).await;
                        return true;
                    }
                    if let Some(tx) = self.inner.tx.clone() {
                        crate::video_service::set_take_screenshot(
                            self.video_source(),
                            request.display as _,
                            request.sid.clone(),
                            tx,
                        );
                        self.refresh_video_display(Some(request.display as usize));
                    }
                }
                Some(message::Union::TerminalAction(action)) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    allow_err!(self.handle_terminal_action(action).await);
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    log::warn!("Terminal action received but not supported on this platform");
                }
                _ => {}
            }
        }
        true
    }

    #[cfg(target_os = "macos")]
    fn fill_terminal_user_token(
        &mut self,
        _username: &str,
        _password: &str,
    ) -> Option<&'static str> {
        // This process is root at the login window, where only a session the
        // server vouched for gets a terminal, as an account of its own
        if crate::common::serves_sign_in_screen() && self.nd_signed_out.is_none() {
            return Some(NOBODY_SIGNED_IN);
        }
        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    /// A terminal runs as this server's account. A root server opens one
    /// only while the root desktop it serves is the active local session
    /// (platform/linux/terminal.rs). NeoDesk Headless runs its terminals as
    /// the shell account its own policy allows (headless.rs).
    #[cfg(target_os = "linux")]
    async fn fill_terminal_user_token(&mut self) -> Option<&'static str> {
        let allowed = if crate::headless::ENABLED {
            Ok(true)
        } else {
            crate::platform::linux::terminal::is_allowed().await
        };
        let error = super::terminal_desktop::session_check_error(&allowed);
        if let Err(err) = &allowed {
            log::warn!("Could not verify the root terminal's desktop session: {err:#}");
        }
        self.terminal_user_token = error.is_none().then_some(TerminalUserToken::SelfUser);
        error
    }

    // Try to fill user token for terminal connection.
    // If username is empty, use the user token of the current session.
    // If username is not empty, try to logon and check if the user is an administrator.
    //    If the user is an administrator, use the user token of current process (SYSTEM).
    //    If the user is not an administrator, return an error message.
    // Note: Only local and domain users are supported, Microsoft account (online account) not supported for now.
    #[cfg(target_os = "windows")]
    fn fill_terminal_user_token(&mut self, username: &str, password: &str) -> Option<&'static str> {
        // NeoDesk Headless (A283): the shell account's own token, whether
        // or not anyone is signed in at the console
        if crate::headless::ENABLED {
            return self.fill_headless_terminal_token();
        }
        // No need to check if the password is empty.
        if !username.is_empty() {
            return self.handle_administrator_check(username, password);
        }

        if crate::platform::is_prelogin() {
            self.terminal_user_token = None;
            return Some(NOBODY_SIGNED_IN);
        }

        if crate::platform::is_installed() {
            return self.handle_installed_user();
        }

        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    /// NeoDesk Headless on Windows: the terminal runs as the account the
    /// server vouched for (else the console's or the join's), with its token
    /// from an S4U logon; SYSTEM only when the device was joined to take it.
    #[cfg(target_os = "windows")]
    fn fill_headless_terminal_token(&mut self) -> Option<&'static str> {
        let user = match self.nd_shell_run_as.clone() {
            Some(user) => user,
            None => match crate::headless::run_as_for(&self.terminal_service_id) {
                Ok(user) => user,
                Err(why) => return Some(why),
            },
        };
        if let Err(why) = crate::headless::resolve_run_as(
            Some(&user),
            "",
            "",
            crate::headless::root_allowed(),
        ) {
            return Some(why);
        }
        match crate::headless::windows::terminal_token(&user) {
            Ok(None) => {
                log::info!("NeoDesk Headless: terminal as SYSTEM");
                self.terminal_user_token = Some(TerminalUserToken::SelfUser);
                None
            }
            Ok(Some(token)) => {
                log::info!("NeoDesk Headless: terminal as {user} (S4U)");
                self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(
                    crate::terminal_service::UserToken::new(token as usize),
                ));
                None
            }
            Err(err) => {
                log::warn!("NeoDesk Headless: no token for {user}: {err}");
                Some("Can't start a shell as the shell account on this computer. The device's log says why.")
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn handle_administrator_check(
        &mut self,
        username: &str,
        password: &str,
    ) -> Option<&'static str> {
        let check_admin_res =
            crate::platform::get_logon_user_token(username, password).map(|token| {
                let is_token_admin = crate::platform::is_user_token_admin(token);
                unsafe {
                    hbb_common::allow_err!(CloseHandle(HANDLE(token as _)));
                };
                is_token_admin
            });
        match check_admin_res {
            Ok(Ok(b)) => {
                if b {
                    self.terminal_user_token = Some(TerminalUserToken::SelfUser);
                    None
                } else {
                    Some(TERMINAL_OS_LOGIN_FAILED_MSG)
                }
            }
            Ok(Err(e)) => {
                log::error!("Failed to check if the user is an administrator: {}", e);
                Some(TERMINAL_OS_LOGIN_FAILED_MSG)
            }
            Err(e) => {
                log::error!("Failed to get logon user token: {}", e);
                Some(TERMINAL_OS_LOGIN_FAILED_MSG)
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn handle_installed_user(&mut self) -> Option<&'static str> {
        let session_id = crate::platform::windows::signed_in_session();
        if session_id == 0xFFFFFFFF {
            return Some("Failed to get current session id.");
        }
        let token = crate::platform::get_user_token(session_id, true);
        if !token.is_null() {
            match crate::platform::ensure_primary_token(token) {
                Ok(t) => {
                    self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(
                        crate::terminal_service::UserToken::new(t as usize),
                    ));
                }
                Err(e) => {
                    log::error!("Failed to ensure primary token: {}", e);
                    self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(
                        crate::terminal_service::UserToken::new(token as usize),
                    ));
                }
            }
            None
        } else {
            log::error!(
                "Failed to get user token for terminal action, {}",
                std::io::Error::last_os_error()
            );
            Some("Failed to get user token.")
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn prepare_terminal_login_for_authorization(&mut self) -> Option<bool> {
        if !self.terminal || self.terminal_user_token.is_some() {
            return None;
        }

        #[derive(Copy, Clone)]
        enum TerminalAuthorizationMode {
            OsLogin {
                failure: ((i32, i32, i32), i32),
                scope: FailureScope,
            },
            SessionUser,
        }

        let normalized_username = self.lr.os_login.username.trim().to_owned();
        let auth_mode = if should_use_terminal_os_login_scope(self.terminal, &normalized_username) {
            // Check failure state
            let failure_scope = FailureScope::TerminalOsLogin;
            let (failure, res) = self.check_failure_with_scope(0, failure_scope).await;
            if !res {
                log::warn!(
                    "OS credential login blocked by failure policy: ip={} conn_id={} scope={:?}",
                    self.ip,
                    self.inner.id(),
                    failure_scope
                );
                // Terminal OS login is sensitive. Close this connection instead of keeping it
                // alive for retries on the same socket after a rate-limit block.
                // check_failure_with_scope sent the error: it is the last message.
                self.sent_final_message = true;
                return Some(false);
            }
            TerminalAuthorizationMode::OsLogin {
                failure,
                scope: failure_scope,
            }
        } else {
            TerminalAuthorizationMode::SessionUser
        };

        let is_terminal_os_login = matches!(auth_mode, TerminalAuthorizationMode::OsLogin { .. });
        let failure_scope = match auth_mode {
            TerminalAuthorizationMode::OsLogin { scope, .. } => scope,
            TerminalAuthorizationMode::SessionUser => FailureScope::Default,
        };

        let username = normalized_username;
        let password = self.lr.os_login.password.clone();
        let terminal_login_error = {
            #[cfg(target_os = "windows")]
            {
                // Concurrency gate for terminal OS login with credentials, to prevent brute-force attacks.
                let _os_login_concurrency_guard = if is_terminal_os_login {
                    let guard = try_acquire_os_credential_login_gate();
                    if guard.is_err() {
                        log::warn!(
                            "OS credential login blocked by concurrency gate: ip={} conn_id={} scope={:?}",
                            self.ip,
                            self.inner.id(),
                            failure_scope
                        );
                        self.send_login_error_before_close("Please try 1 minute later").await;
                        sleep(1.).await;
                        self.post_alarm_audit(
                            AlarmAuditType::TerminalOsLoginConcurrency,
                            json!({
                                "ip": self.ip,
                                "id": self.lr.my_id.clone(),
                                "name": self.lr.my_name.clone(),
                            }),
                        );
                        return Some(false);
                    }
                    guard.ok()
                } else {
                    None
                };
                self.fill_terminal_user_token(&username, &password)
            }
            #[cfg(target_os = "linux")]
            {
                let _ = (&username, &password);
                self.fill_terminal_user_token().await
            }
            #[cfg(target_os = "macos")]
            {
                self.fill_terminal_user_token(&username, &password)
            }
        };
        if let Some(msg) = terminal_login_error {
            if let TerminalAuthorizationMode::OsLogin { failure, scope } = auth_mode {
                self.update_failure_with_scope(failure, false, 0, scope);
            }
            let auth_context = if is_terminal_os_login {
                "OS credential login verification"
            } else {
                "Terminal session-user authorization"
            };
            log::warn!(
                "{} failed: ip={} conn_id={} scope={:?} msg='{}'",
                auth_context,
                self.ip,
                self.inner.id(),
                failure_scope,
                msg
            );
            self.send_login_error(msg).await;
            sleep(1.).await;
            return Some(false);
        }
        if let TerminalAuthorizationMode::OsLogin { failure, scope } = auth_mode {
            self.update_failure_with_scope(failure, true, 0, scope);
        }

        if let Some(is_user) =
            terminal_service::is_service_specified_user(&self.terminal_service_id)
        {
            if let Some(user_token) = &self.terminal_user_token {
                let has_service_token = user_token.to_terminal_service_token().is_some();
                if is_user != has_service_token {
                    log::error!(
                        "Terminal service user mismatch: ip={} conn_id={} service_is_user={} has_service_token={}. The service ID may have been manually changed in the configuration, causing validation to fail.",
                        self.ip,
                        self.inner.id(),
                        is_user,
                        has_service_token
                    );
                    // No need to translate the following message, because it is in an abnormal case.
                    self.send_login_error("Terminal service user mismatch detected.")
                        .await;
                    sleep(1.).await;
                    return Some(false);
                }
            }
        }
        if is_terminal_os_login {
            self.try_start_cm_ipc();
        }
        None
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    async fn prepare_terminal_login_for_authorization(&mut self) -> Option<bool> {
        None
    }

    // Try to parse connection IP as IPv6 address, returning /64, /56, and /48 prefixes.
    // Parsing an IPv4 address just returns None.
    // note: we specifically don't use hbb_common::is_ipv6_str to avoid divergence issues
    // between its regex and the system std::net::Ipv6Addr implementation.
    fn get_ipv6_prefixes(&self) -> Option<(String, String, String)> {
        fn mask_u128(addr: u128, prefix: u8) -> u128 {
            let mask = if prefix == 0 || prefix > 128 {
                0
            } else {
                (!0u128) << (128 - prefix)
            };
            addr & mask
        }
        // eliminate zone-ids like "fe80::1%eth0"
        let ip_only = self.ip.split('%').next().unwrap_or(&self.ip).trim();
        let ip = Ipv6Addr::from_str(ip_only).ok()?;

        let as_u128 = u128::from_be_bytes(ip.octets());

        let p64 = Ipv6Addr::from(mask_u128(as_u128, 64).to_be_bytes()).to_string() + "/64";
        let p56 = Ipv6Addr::from(mask_u128(as_u128, 56).to_be_bytes()).to_string() + "/56";
        let p48 = Ipv6Addr::from(mask_u128(as_u128, 48).to_be_bytes()).to_string() + "/48";

        let key = |prefix: String| super::login_turns::key(&prefix, self.nd_takes_turns);
        Some((key(p64), key(p56), key(p48)))
    }

    fn bump_failure_entry(mut cur: (i32, i32, i32), time: i32) -> (i32, i32, i32) {
        if cur.0 == time {
            cur.1 += 1;
            cur.2 += 1;
        } else {
            cur.0 = time;
            cur.1 = 1;
            cur.2 += 1;
        }
        cur
    }

    fn update_failure(&self, failure: ((i32, i32, i32), i32), remove: bool, i: usize) {
        self.update_failure_with_scope(failure, remove, i, FailureScope::Default);
    }

    fn update_failure_with_scope(
        &self,
        (failure, time): ((i32, i32, i32), i32),
        remove: bool,
        i: usize,
        scope: FailureScope,
    ) {
        let os_credential_scope = matches!(scope, FailureScope::TerminalOsLogin);
        if os_credential_scope {
            if !remove {
                record_os_credential_failure(scope);
            }
            return;
        }

        if self.nd_takes_turns {
            super::login_turns::note(i, !remove);
        }
        let ip = self.failure_ip();
        let map_mutex = &LOGIN_FAILURES[i];
        if remove {
            if failure.0 != 0 {
                if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
                    let mut m = map_mutex.lock().unwrap();
                    m.remove(&p64);
                    m.remove(&p56);
                    m.remove(&p48);
                    m.remove(&ip);
                } else {
                    map_mutex.lock().unwrap().remove(&ip);
                }
            }
            return;
        }
        // Bump the prefixes, fetching existing values
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            let mut m = map_mutex.lock().unwrap();
            for key in [p64, p56, p48] {
                let cur = m.get(&key).copied().unwrap_or((0, 0, 0));
                m.insert(key, Self::bump_failure_entry(cur, time));
            }
            let current_ip = m.get(&ip).copied().unwrap_or((0, 0, 0));
            m.insert(ip, Self::bump_failure_entry(current_ip, time));
        } else {
            // Re-read the full IP bucket in case another failed attempt updated it.
            let mut m = map_mutex.lock().unwrap();
            let current_ip = m.get(&ip).copied().unwrap_or((0, 0, 0));
            m.insert(ip, Self::bump_failure_entry(current_ip, time));
        }
    }

    async fn check_failure_ipv6_prefix(
        &mut self,
        i: usize,
        time: i32,
        prefix: &str,
        prefix_num: i8,
        thresh: i32,
    ) -> Option<(((i32, i32, i32), i32), bool)> {
        let failure_prefix = LOGIN_FAILURES[i]
            .lock()
            .unwrap()
            .get(prefix)
            .copied()
            .unwrap_or((0, 0, 0));

        if failure_prefix.2 > thresh {
            self.send_login_error(format!(
                "Too many wrong attempts for IPv6 prefix /{}",
                prefix_num
            ))
            .await;
            self.post_alarm_audit(
                AlarmAuditType::ExceedIPv6PrefixAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            Some(((failure_prefix, time), false))
        } else {
            None
        }
    }

    async fn check_failure(&mut self, i: usize) -> (((i32, i32, i32), i32), bool) {
        self.check_failure_with_scope(i, FailureScope::Default)
            .await
    }

    async fn check_failure_with_scope(
        &mut self,
        i: usize,
        scope: FailureScope,
    ) -> (((i32, i32, i32), i32), bool) {
        let time = (get_time() / 60_000) as i32;

        if matches!(scope, FailureScope::TerminalOsLogin) {
            let decision = evaluate_os_credential_policy(scope, get_time());
            let res = if decision.allowed {
                true
            } else {
                log::warn!(
                    "OS credential login blocked by policy: ip={} conn_id={} i={} msg='{}'",
                    self.ip,
                    self.inner.id(),
                    i,
                    decision.login_error.as_deref().unwrap_or("")
                );
                if let Some(login_error) = decision.login_error {
                    // Rare branch and currently temporary response copy; translation can be added later if needed.
                    self.send_login_error(login_error).await;
                }
                if let Some(audit) = decision.audit {
                    // For OS blocked/backoff events, we currently emit one alarm report per blocked attempt.
                    // TODO: Add unified cumulative/aggregation fields across alarm producers.
                    self.post_alarm_audit(
                        audit,
                        json!({
                                    "ip": self.ip,
                                    "id": self.lr.my_id.clone(),
                                    "name": self.lr.my_name.clone(),
                        }),
                    );
                }
                false
            };
            return (((0, 0, 0), time), res);
        }

        // IPv6 addresses are cheap to make so we check prefix/netblock as well
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p64, 64, 60).await {
                return res;
            }
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p56, 56, 80).await {
                return res;
            }
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p48, 48, 100).await {
                return res;
            }
        }

        // checks IPv6 and IPv4 direct addresses
        let failure = LOGIN_FAILURES[i]
            .lock()
            .unwrap()
            .get(&self.failure_ip())
            .copied()
            .unwrap_or((0, 0, 0));

        let res = if failure.2 > 30 {
            self.send_login_error("Too many wrong attempts").await;
            self.post_alarm_audit(
                AlarmAuditType::ExceedThirtyAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else if time == failure.0 && failure.1 > 6 {
            self.send_login_error("Please try 1 minute later").await;
            self.post_alarm_audit(
                AlarmAuditType::SixAttemptsWithinOneMinute,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else if self.nd_takes_turns && !super::login_turns::wait_for_turn(i).await {
            self.send_login_error("Please try 1 minute later").await;
            false
        } else {
            true
        };
        ((failure, time), res)
    }

    fn refresh_video_display(&self, display: Option<usize>) {
        video_service::refresh();
        self.server.upgrade().map(|s| {
            s.read().unwrap().set_video_service_opt(
                display.map(|d| (self.video_source(), d)),
                video_service::OPTION_REFRESH,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        });
    }

    async fn handle_switch_display(&mut self, s: SwitchDisplay) {
        let display_idx = s.display as usize;
        if self.display_idx != display_idx {
            if let Some(server) = self.server.upgrade() {
                if !self.switch_display_to(display_idx, server.clone()) {
                    return;
                }

                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if !self.view_camera && s.width != 0 && s.height != 0 {
                    self.change_resolution(
                        None,
                        &Resolution {
                            width: s.width,
                            height: s.height,
                            ..Default::default()
                        },
                    );
                }
            }

            // Send display changed message.
            // 1. For compatibility with old versions ( < 1.2.4 ).
            // 2. Sciter version.
            // 3. Update `SupportedResolutions`.
            if let Some(msg_out) =
                video_service::make_display_changed_msg(self.display_idx, None, self.video_source())
            {
                self.send(msg_out).await;
            }
        }
    }

    fn video_source_count(video_source: VideoSource) -> usize {
        match video_source {
            VideoSource::Monitor => display_service::get_sync_displays().len(),
            VideoSource::Camera => camera::Cameras::get_sync_cameras().len(),
        }
    }

    fn screenshot_source_count(video_source: VideoSource) -> usize {
        #[cfg(all(target_os = "linux", feature = "drm"))]
        if video_source == VideoSource::Monitor && !crate::platform::linux::is_x11() {
            return super::wayland::capture_display_count();
        }
        Self::video_source_count(video_source)
    }

    fn video_source(&self) -> VideoSource {
        if self.view_camera {
            VideoSource::Camera
        } else {
            VideoSource::Monitor
        }
    }

    fn switch_display_to(&mut self, display_idx: usize, server: Arc<RwLock<Server>>) -> bool {
        let source_count = Self::video_source_count(self.video_source());
        if display_idx >= source_count {
            // Do not remap an explicit switch: its resolution belongs to the requested source.
            log::warn!(
                "Ignore switch to invalid {:?} index {}, available source count: {}",
                self.video_source(),
                display_idx,
                source_count
            );
            return false;
        }

        let new_service_name = video_service::get_service_name(self.video_source(), display_idx);
        let old_service_name =
            video_service::get_service_name(self.video_source(), self.display_idx);
        let mut lock = server.write().unwrap();
        if !lock.contains(&new_service_name) {
            lock.add_service(Box::new(video_service::new(
                self.video_source(),
                display_idx,
            )));
        }
        // For versions greater than 1.2.4, a `CaptureDisplays` message will be sent immediately.
        // Unnecessary capturers will be removed then.
        if !crate::common::is_support_multi_ui_session(&self.lr.version) {
            lock.subscribe(&old_service_name, self.inner.clone(), false);
        }
        lock.subscribe(&new_service_name, self.inner.clone(), true);
        self.display_idx = display_idx;
        true
    }

    #[cfg(windows)]
    async fn handle_elevation_request(&mut self, para: portable_client::StartPara) {
        let mut err;
        if !self.keyboard {
            err = "No permission".to_string();
        } else {
            err = "No need to elevate".to_string();
            if !crate::platform::is_installed() && !portable_client::running() {
                err = portable_client::start_portable_service(para)
                    .err()
                    .map_or("".to_string(), |e| e.to_string());
            }
        }

        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        if nd_audit_on() {
            let session = self.nd_audit_session();
            nd_audit_emit(hbb_common::audit::DeviceEvent::Elevation {
                session,
                result: crate::device_audit::elevation_of(&err),
            });
        }
        self.portable.asked_by_peer = err.is_empty();
        self.portable.failure_to_tell = None;
        let mut misc = Misc::new();
        misc.set_elevation_response(err);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(msg).await;
        self.update_auto_disconnect_timer();
    }

    async fn capture_displays(&mut self, add: &[usize], sub: &[usize], set: &[usize]) {
        let video_source = self.video_source();
        let source_count = Self::video_source_count(video_source);
        // Only add/set can create services; sub only narrows existing subscriptions.
        let valid_add = add
            .iter()
            .copied()
            .filter(|display| *display < source_count)
            .collect::<Vec<_>>();
        let valid_sub = sub
            .iter()
            .copied()
            .filter(|display| *display < source_count)
            .collect::<Vec<_>>();
        let valid_set = set
            .iter()
            .copied()
            .filter(|display| *display < source_count)
            .collect::<Vec<_>>();
        let invalid_count =
            add.len() + sub.len() + set.len() - valid_add.len() - valid_sub.len() - valid_set.len();
        if invalid_count != 0 {
            log::warn!(
                "Ignore {} invalid {:?} indices, available source count: {}",
                invalid_count,
                video_source,
                source_count
            );
        }
        // Passing an invalid sub request as an empty exclude list would unsubscribe all services.
        if (!add.is_empty() && valid_add.is_empty())
            || (add.is_empty() && !sub.is_empty() && valid_sub.is_empty())
            || (add.is_empty() && sub.is_empty() && !set.is_empty() && valid_set.is_empty())
        {
            return;
        }

        if let Some(server) = self.server.upgrade() {
            let mut lock = server.write().unwrap();
            for display in valid_add.iter() {
                let service_name = video_service::get_service_name(video_source, *display);
                if !lock.contains(&service_name) {
                    lock.add_service(Box::new(video_service::new(video_source, *display)));
                }
            }
            for display in valid_set.iter() {
                let service_name = video_service::get_service_name(video_source, *display);
                if !lock.contains(&service_name) {
                    lock.add_service(Box::new(video_service::new(video_source, *display)));
                }
            }
            if !add.is_empty() {
                lock.capture_displays(self.inner.clone(), video_source, &valid_add, true, false);
            } else if !sub.is_empty() {
                lock.capture_displays(self.inner.clone(), video_source, &valid_sub, false, true);
            } else {
                lock.capture_displays(self.inner.clone(), video_source, &valid_set, true, true);
            }
            self.multi_ui_session = lock.get_subbed_displays_count(self.inner.id()) > 1;
            if self.follow_remote_window {
                lock.subscribe(
                    NAME_WINDOW_FOCUS,
                    self.inner.clone(),
                    !self.multi_ui_session,
                );
            }
            drop(lock);
        }
    }

    /// The session's permissions, as the peer hears of them.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[cfg_attr(not(feature = "flutter"), allow(dead_code))]
    fn nd_permissions(&mut self) -> [(Permission, &mut bool); 8] {
        [
            (Permission::Keyboard, &mut self.keyboard),
            (Permission::Clipboard, &mut self.clipboard),
            (Permission::Audio, &mut self.audio),
            (Permission::File, &mut self.file),
            (Permission::Restart, &mut self.restart),
            (Permission::Recording, &mut self.recording),
            (Permission::BlockInput, &mut self.block_input),
            (Permission::PrivacyMode, &mut self.privacy_mode),
        ]
    }

    /// Turns off what was off before the sides were switched.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[cfg_attr(not(feature = "flutter"), allow(dead_code))]
    async fn nd_keep_off(&mut self, off: &[Permission]) {
        for permission in super::switch_sides::keep_off(&mut self.nd_permissions(), off) {
            self.send_permission(permission, false).await;
        }
    }

    /// The caller asks to switch sides: this computer connects to it once
    /// the person here agreed, or at once when they asked for it themselves
    /// in the connection window (switch_sides.rs).
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn nd_switch_sides(&mut self, uuid: uuid::Uuid) -> ResultType<()> {
        use super::switch_sides::{self, Step};
        // Neither of them opens a session from here
        if crate::onboard::is_companion_package() || crate::onboard::is_quick_support() {
            bail!("this app only takes connections");
        }
        let id = self.lr.my_id.clone();
        if !is_id_to_connect_to(&id) {
            bail!("the caller's ID is none to connect to");
        }
        let off = self
            .nd_permissions()
            .iter()
            .filter(|(_, on)| !**on)
            .map(|(permission, _)| *permission)
            .collect();
        let asked_here = self
            .nd_switch_asked_here
            .take()
            .map_or(false, |at| at.elapsed() < switch_sides::ASKED_HERE_TIME);
        match switch_sides::step(asked_here, self.peer_keyboard_enabled()) {
            Step::Refuse => bail!("the caller may not use mouse and keyboard"),
            Step::Connect => return start_switched_session(&id, uuid, off),
            Step::AskPerson => {}
        }
        let (Some(shown), Some(server)) = (self.nd_shown.clone(), self.server.upgrade()) else {
            bail!("nobody to ask");
        };
        let asking = switch_sides::Asking::start()?;
        // The question is a request of its own in the window: this session
        // ends now, as the caller's app closes its window after asking
        let question = switch_sides::question(shown, server.write().unwrap().get_new_id());
        let mut window = ipc::connect(1000, "_cm").await?;
        window.send(&ipc::Data::Login(Box::new(question))).await?;
        tokio::spawn(async move {
            let _asking = asking;
            if !switch_sides::person_agrees(
                &mut window,
                switch_sides::answer_time(&uuid),
                remote_click_time,
            )
            .await
            {
                log::info!("Not switching sides: the person didn't agree");
                return;
            }
            if let Err(why) = start_switched_session(&id, uuid, off) {
                log::warn!("Not switching sides: {why}");
            }
        });
        // The window closes with its last session: it has the question first
        sleep(0.5).await;
        Ok(())
    }

    #[cfg(windows)]
    async fn toggle_virtual_display(&mut self, t: ToggleVirtualDisplay) {
        let make_msg = |text: String| {
            let mut msg_out = Message::new();
            let res = MessageBox {
                msgtype: "nook-nocancel-hasclose".to_owned(),
                title: "Virtual display".to_owned(),
                text,
                link: "".to_owned(),
                ..Default::default()
            };
            msg_out.set_message_box(res);
            msg_out
        };

        // Released controllers still offer the menu without keyboard permission: tell them.
        if !self.peer_keyboard_enabled() {
            self.send(make_msg("Peer denied".to_owned())).await;
            return;
        }

        if t.on {
            if !virtual_display_manager::is_virtual_display_supported() {
                self.send(make_msg("idd_not_support_under_win10_2004_tip".to_string()))
                    .await;
            } else {
                if let Err(e) = virtual_display_manager::plug_in_monitor(t.display as _, Vec::new())
                {
                    log::error!("Failed to plug in virtual display: {}", e);
                    self.send(make_msg(format!(
                        "Failed to plug in virtual display: {}",
                        e
                    )))
                    .await;
                }
            }
        } else {
            if let Err(e) = virtual_display_manager::plug_out_monitor(t.display, false, true) {
                log::error!("Failed to plug out virtual display {}: {}", t.display, e);
                self.send(make_msg(format!(
                    "Failed to plug out virtual displays: {}",
                    e
                )))
                .await;
            }
        }
    }

    async fn toggle_privacy_mode(&mut self, t: TogglePrivacyMode) {
        if t.on {
            self.turn_on_privacy(t.impl_key).await;
        } else {
            self.turn_off_privacy(t.impl_key).await;
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn change_resolution(&mut self, d: Option<usize>, r: &Resolution) {
        if self.keyboard {
            if let Ok(displays) = display_service::try_get_displays() {
                let display_idx = d.unwrap_or(self.display_idx);
                if let Some(display) = displays.get(display_idx) {
                    let name = display.name();
                    #[cfg(windows)]
                    if let Some(_ok) =
                        virtual_display_manager::rustdesk_idd::change_resolution_if_is_virtual_display(
                            &name,
                            r.width as _,
                            r.height as _,
                        )
                    {
                        return;
                    }
                    #[allow(unused_mut)]
                    let mut record_changed = true;
                    #[cfg(windows)]
                    if virtual_display_manager::amyuni_idd::is_my_display(&name) {
                        record_changed = false;
                    }
                    #[cfg(not(target_os = "macos"))]
                    let scale = 1.0;
                    #[cfg(target_os = "macos")]
                    let scale = display.scale();
                    let original = (
                        ((display.width() as f64) / scale).round() as _,
                        (display.height() as f64 / scale).round() as _,
                    );
                    if record_changed {
                        display_service::set_last_changed_resolution(
                            &name,
                            original,
                            (r.width, r.height),
                        );
                    }
                    if let Err(e) =
                        crate::platform::change_resolution(&name, r.width as _, r.height as _)
                    {
                        log::error!(
                            "Failed to change resolution '{}' to ({},{}): {:?}",
                            &name,
                            r.width,
                            r.height,
                            e
                        );
                    }
                }
            }
        }
    }

    pub async fn handle_voice_call(&mut self, accepted: bool) {
        if let Some(ts) = self.voice_call_request_timestamp.take() {
            let msg = new_voice_call_response(ts.get(), accepted);
            if accepted {
                crate::audio_service::set_voice_call_input_device(
                    crate::get_default_sound_input(),
                    false,
                );
                self.send_to_cm(Data::StartVoiceCall);
            } else {
                self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
            }
            self.send(msg).await;
            self.voice_calling = accepted;
            if self.is_authed_view_camera_conn() {
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::audio_service::NAME,
                        self.inner.clone(),
                        self.audio_enabled() && accepted,
                    );
                }
            }
        } else {
            log::warn!("Possible a voice call attack.");
        }
    }

    pub async fn close_voice_call(&mut self) {
        crate::audio_service::set_voice_call_input_device(None, true);
        // Notify the connection manager that the voice call has been closed.
        self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
        self.voice_calling = false;
        if self.is_authed_view_camera_conn() {
            if let Some(s) = self.server.upgrade() {
                s.write()
                    .unwrap()
                    .subscribe(super::audio_service::NAME, self.inner.clone(), false);
            }
        }
    }

    async fn update_options(&mut self, o: &OptionMessage) {
        log::info!("Option update: {:?}", o);
        if let Ok(q) = o.image_quality.enum_value() {
            let image_quality;
            if let ImageQuality::NotSet = q {
                if o.custom_image_quality > 0 {
                    image_quality = o.custom_image_quality;
                } else {
                    image_quality = -1;
                }
            } else {
                image_quality = q.value();
            }
            if image_quality > 0 {
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .user_image_quality(self.inner.id(), image_quality);
            }
        }
        if o.custom_fps > 0 {
            video_service::VIDEO_QOS
                .lock()
                .unwrap()
                .user_custom_fps(self.inner.id(), o.custom_fps as _);
        }
        if let Some(q) = o.supported_decoding.clone().take() {
            scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Update(self.inner.id(), q));
        }
        if let Ok(q) = o.lock_after_session_end.enum_value() {
            if q != BoolOption::NotSet {
                self.lock_after_session_end = q == BoolOption::Yes;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.show_remote_cursor = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.peer_keyboard_enabled() || self.show_remote_cursor,
                    );
                    s.write().unwrap().subscribe(
                        NAME_POS,
                        self.inner.clone(),
                        self.show_remote_cursor,
                    );
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.follow_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_cursor = q == BoolOption::Yes;
            }
        }
        if let Ok(q) = o.follow_remote_window.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_window = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_WINDOW_FOCUS,
                        self.inner.clone(),
                        self.follow_remote_window,
                    );
                }
            }
        }
        if let Ok(q) = o.disable_audio.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_audio = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    if self.is_authed_view_camera_conn() {
                        if self.voice_calling || !self.audio_enabled() {
                            s.write().unwrap().subscribe(
                                super::audio_service::NAME,
                                self.inner.clone(),
                                self.audio_enabled(),
                            );
                        }
                    } else {
                        s.write().unwrap().subscribe(
                            super::audio_service::NAME,
                            self.inner.clone(),
                            self.audio_enabled(),
                        );
                    }
                }
            }
        }
        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        if let Ok(q) = o.enable_file_transfer.enum_value() {
            if q != BoolOption::NotSet {
                self.enable_file_transfer = q == BoolOption::Yes;
                #[cfg(target_os = "windows")]
                self.send_to_cm(ipc::Data::ClipboardFileEnabled(
                    self.file_transfer_enabled(),
                ));
                #[cfg(feature = "unix-file-copy-paste")]
                if !self.enable_file_transfer {
                    self.try_empty_file_clipboard();
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_clipboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_clipboard = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_keyboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_keyboard = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                    #[cfg(feature = "unix-file-copy-paste")]
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.peer_keyboard_enabled() || self.show_remote_cursor,
                    );
                }
            }
        }
        // For compatibility with old versions ( < 1.2.4 ).
        if hbb_common::get_version_number(&self.lr.version)
            < hbb_common::get_version_number("1.2.4")
        {
            if let Ok(q) = o.privacy_mode.enum_value() {
                if self.keyboard {
                    match q {
                        BoolOption::Yes => {
                            self.turn_on_privacy("".to_owned()).await;
                        }
                        BoolOption::No => {
                            self.turn_off_privacy("".to_owned()).await;
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Ok(q) = o.block_input.enum_value() {
            if self.keyboard && self.block_input {
                match q {
                    BoolOption::Yes => {
                        self.tx_input.send(MessageInput::BlockOn).ok();
                    }
                    BoolOption::No => {
                        self.tx_input.send(MessageInput::BlockOff).ok();
                    }
                    _ => {}
                }
            } else {
                if q != BoolOption::NotSet {
                    let state = if q == BoolOption::Yes {
                        back_notification::BlockInputState::BlkOnFailed
                    } else {
                        back_notification::BlockInputState::BlkOffFailed
                    };
                    if let Some(tx) = &self.inner.tx {
                        Self::send_block_input_state(tx, state, "No permission".to_string());
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.terminal_persistent.enum_value() {
            if q != BoolOption::NotSet {
                self.update_terminal_persistence(q == BoolOption::Yes).await;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_my_cursor.enum_value() {
            if q != BoolOption::NotSet {
                use crate::whiteboard;
                self.show_my_cursor = q == BoolOption::Yes;
                #[cfg(target_os = "linux")]
                let is_linux_supported = crate::whiteboard::is_supported();
                #[cfg(not(target_os = "linux"))]
                let is_linux_supported = false;
                let not_support_msg = if cfg!(target_os = "linux") && !is_linux_supported {
                    "This feature is not supported on native Wayland, please install XWayland or switch to X11."
                } else {
                    ""
                };
                if q == BoolOption::Yes {
                    let message = |text: &str| {
                        let mut msg_out = Message::new();
                        msg_out.set_message_box(MessageBox {
                            msgtype: "nook-nocancel-hasclose".to_owned(),
                            title: "Show my cursor".to_owned(),
                            text: text.to_owned(),
                            link: "".to_owned(),
                            ..Default::default()
                        });
                        msg_out
                    };
                    if not_support_msg.is_empty() {
                        let mut caller = self.inner.clone();
                        let failed = message(whiteboard::FAILED);
                        whiteboard::register_whiteboard(
                            whiteboard::get_key_cursor(self.inner.id),
                            move || caller.send(Arc::new(failed)),
                        );
                    } else {
                        self.send(message(not_support_msg)).await;
                    }
                } else {
                    if not_support_msg.is_empty() {
                        whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(
                            self.inner.id,
                        ));
                    }
                }
            }
        }
    }

    // Return while pending instead of awaiting here: the connection must keep
    // processing remote input and video while its timer polls for completion.
    #[cfg(windows)]
    fn poll_privacy_preparation(
        &mut self,
        impl_key: &str,
    ) -> ResultType<std::task::Poll<Option<privacy_mode::preparation::PreparedMonitor>>> {
        use hbb_common::tokio::sync::oneshot::error::TryRecvError;
        use std::task::Poll;
        if matches!(&self.privacy_preparation, Some((key, _)) if key != impl_key) {
            self.privacy_preparation = None;
        }
        if let Some((_, receiver)) = self.privacy_preparation.as_mut() {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return Ok(Poll::Pending),
                Err(error) => Err(error.into()),
            };
            self.privacy_preparation = None;
            return result.map(Poll::Ready);
        }
        self.privacy_preparation = privacy_mode::prepare_virtual_display(impl_key, self.inner.id)?
            .map(|receiver| (impl_key.to_owned(), receiver));
        Ok(if self.privacy_preparation.is_some() {
            Poll::Pending
        } else {
            Poll::Ready(None)
        })
    }

    async fn turn_on_privacy(&mut self, impl_key: String) {
        if !self.is_authed_remote_conn() || !self.privacy_mode {
            #[cfg(windows)]
            self.privacy_preparation.take();
            let msg_out = crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvOnFailedDenied,
                privacy_denied_details(self.is_authed_remote_conn()).to_owned(),
                impl_key,
            );
            self.send(msg_out).await;
            return;
        }

        #[cfg(windows)]
        let prepared_display = match self.poll_privacy_preparation(&impl_key) {
            Ok(std::task::Poll::Pending) => return,
            Ok(std::task::Poll::Ready(display)) => display,
            Err(error) => {
                const LOG_INTERVAL: Duration = Duration::from_secs(1);
                hbb_common::throttled_log!(
                    LOG_INTERVAL,
                    error,
                    "Failed to prepare privacy mode: {}",
                    error
                );
                self.send(crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOnFailed,
                    error.to_string(),
                    impl_key,
                ))
                .await;
                return;
            }
        };

        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            #[cfg(windows)]
            if let Some(display) = prepared_display {
                privacy_mode::give_back_prepared_display(display);
            }
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            let is_pre_privacy_on = privacy_mode::is_in_privacy_mode();
            let pre_impl_key = privacy_mode::get_cur_impl_key();

            if is_pre_privacy_on {
                if let Some(pre_impl_key) = pre_impl_key {
                    if !privacy_mode::is_current_privacy_mode_impl(&pre_impl_key) {
                        let off_msg = crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOffSucceeded,
                            pre_impl_key,
                        );
                        self.send(off_msg).await;
                    }
                }
            }

            let turn_on_res = privacy_mode::turn_on_privacy(
                &impl_key,
                self.inner.id,
                #[cfg(windows)]
                prepared_display,
            )
            .await;
            match turn_on_res {
                Some(Ok(res)) => {
                    if res {
                        let err_msg = privacy_mode::check_privacy_mode_err(
                            self.inner.id,
                            self.display_idx,
                            5_000,
                        );
                        if err_msg.is_empty() {
                            privacy_mode::close_other_remote_sessions(self.inner.id);
                            crate::common::make_privacy_mode_msg(
                                back_notification::PrivacyModeState::PrvOnSucceeded,
                                impl_key,
                            )
                        } else {
                            log::error!(
                                "Check privacy mode failed: {}, turn off privacy mode.",
                                &err_msg
                            );
                            let _ = Self::turn_off_privacy_to_msg(self.inner.id, String::new());
                            crate::common::make_privacy_mode_msg_with_details(
                                back_notification::PrivacyModeState::PrvOnFailed,
                                err_msg,
                                impl_key,
                            )
                        }
                    } else {
                        crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOnFailed,
                            impl_key,
                        )
                    }
                }
                Some(Err(e)) => {
                    log::error!("Failed to turn on privacy mode. {}", e);
                    // Only this session's own attempt: a request that found
                    // privacy mode occupied leaves the holder's on
                    let _ = privacy_mode::turn_off_after_failed_turn_on(self.inner.id);
                    crate::common::make_privacy_mode_msg_with_details(
                        back_notification::PrivacyModeState::PrvOnFailed,
                        e.to_string(),
                        impl_key,
                    )
                }
                None => crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    "Not supported".to_string(),
                    impl_key,
                ),
            }
        };
        self.send(msg_out).await;
    }

    async fn turn_off_privacy(&mut self, impl_key: String) {
        #[cfg(windows)]
        if self.privacy_preparation.take().is_some() && !privacy_mode::is_in_privacy_mode() {
            // The worker cleans up preparation. Restoring an inactive Mode 2 here
            // would unplug all virtual displays and race that cleanup.
            self.send(crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOffSucceeded,
                impl_key,
            ))
            .await;
            return;
        }
        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                // This error message is used for magnifier. It is ok to use it here.
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            Self::turn_off_privacy_to_msg(self.inner.id, impl_key)
        };
        self.send(msg_out).await;
    }

    pub fn turn_off_privacy_to_msg(_conn_id: i32, impl_key: String) -> Message {
        Self::turn_off_privacy_result_to_msg(
            privacy_mode::turn_off_privacy(_conn_id, None),
            impl_key,
        )
    }

    fn turn_off_privacy_result_to_msg(
        turn_off_res: Option<hbb_common::ResultType<()>>,
        impl_key: String,
    ) -> Message {
        match turn_off_res {
            Some(Ok(_)) => crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOffSucceeded,
                impl_key,
            ),
            Some(Err(e)) => {
                log::error!("Failed to turn off privacy mode {}", e);
                crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    e.to_string(),
                    impl_key,
                )
            }
            None => crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvOffFailed,
                "Not supported".to_string(),
                impl_key,
            ),
        }
    }

    async fn on_close(&mut self, reason: &str, lock: bool) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.nd_audit_closed(reason);
        #[cfg(target_os = "macos")]
        if let Some(granted) = self.nd_signed_out.take() {
            crate::signed_out::end(&granted);
        }
        #[cfg(windows)]
        self.privacy_preparation.take();
        // If voice A,B -> C, and A,B has voice call
        // B disconnects, C will reset the voice call input.
        //
        // It may be acceptable, because it's not a common case,
        // and it's immediately known when the input device changes.
        // C can change the input device manually in cm interface.
        //
        // We can add a (Vec<conn_id>, input device) to avoid this.
        // But it's not necessary now and we have to consider two audio services(client, server).
        crate::audio_service::set_voice_call_input_device(None, true);
        log::info!("#{} Connection closed: {}", self.inner.id(), reason);
        if lock
            && self.lock_after_session_end
            && self.keyboard
            && !raii::AuthedConnID::session_reconnected(self.inner.id(), &self.session_key())
        {
            #[cfg(target_os = "macos")]
            privacy_mode::macos::turn_off_before_lock(self.inner.id());
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            lock_screen().await;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let data = if self.chat_unanswered || self.file_transferred && cfg!(feature = "flutter") {
            ipc::Data::Disconnected
        } else {
            ipc::Data::Close
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let data = ipc::Data::Close;
        self.tx_to_cm.send(data).ok();
        self.port_forward_socket.take();
        self.port_forward_mux.take();
    }

    // The `reason` should be consistent with `check_if_retry` if not empty
    async fn send_close_reason_no_retry(&mut self, reason: &str) {
        let mut misc = Misc::new();
        if reason.is_empty() {
            misc.set_close_reason("Closed manually by the peer".to_string());
        } else {
            misc.set_close_reason(reason.to_string());
        }
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send_before_close(msg_out).await;
        raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
    }

    async fn handle_read_job_init_result(
        &mut self,
        id: i32,
        _file_num: i32,
        _include_hidden: bool,
        result: Result<Vec<u8>, String>,
    ) {
        // Check if this response is still expected (not stale/cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::warn!(
                "Received ReadJobInitResult for unknown or stale job id={}, ignoring",
                id
            );
            return;
        }

        match result {
            Err(error) => {
                self.cm_read_job_ids.remove(&id);
                self.send(fs::new_error(id, error, 0)).await;
            }
            Ok(dir_bytes) => {
                // Deserialize FileDirectory from protobuf bytes
                let dir = match FileDirectory::parse_from_bytes(&dir_bytes) {
                    Ok(d) => d,
                    Err(e) => {
                        log::error!("Failed to parse FileDirectory: {}", e);
                        self.cm_read_job_ids.remove(&id);
                        self.send(fs::new_error(id, "internal error".to_string(), 0))
                            .await;
                        return;
                    }
                };

                let path_str = dir.path.clone();
                let file_entries: Vec<FileEntry> = dir.entries.into();

                // Data protection (#1464): the CM reads these files with the
                // session account's rights, so this process can't filter the job;
                // judge each real file by its final name (outgoing) and remember
                // the blocked ones by index, so the CM's blocks for them are
                // dropped (handle_file_block_from_cm) and nothing of them leaves.
                // The listing still carries every file, because the CM numbers its
                // blocks by the full list; the caller is told which failed.
                self.dlp_blocked_send.retain(|(jid, _)| *jid != id);
                let mut dlp_blocked_nums: Vec<i32> = Vec::new();
                let mut tally = crate::hbbs_http::data_protection::Tally::default();
                // Load the kept policies once for the whole transfer (#1464).
                crate::hbbs_http::data_protection::load_kept();
                for (i, f) in file_entries.iter().enumerate() {
                    let judged = crate::dataprotection::final_path(&path_str, &f.name);
                    match file_send_gate(&judged) {
                        FileSendGate::Block(_, hit) => {
                            self.dlp_blocked_send.insert((id, i as i32));
                            dlp_blocked_nums.push(i as i32);
                            tally.add(hit, &judged);
                        }
                        FileSendGate::Log(hit) => tally.add(hit, &judged),
                        FileSendGate::Allow => {}
                    }
                }
                // One event for the whole transfer (#1464).
                tally.report("outgoing");
                if !tally.is_empty() {
                    tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
                }

                // Send file directory to client
                self.send(fs::new_dir(id, path_str.clone(), file_entries.clone()))
                    .await;
                // Skip each blocked file on the caller so it drops that file and
                // the rest of the folder goes on. A plain error would make the
                // caller remove the whole job (#1464).
                for file_num in dlp_blocked_nums {
                    self.send(fs::new_skip_error(id, crate::dataprotection::BLOCKED_MESSAGE.to_string(), file_num)).await;
                }

                self.nd_audit_transfer_begins(id, false, &path_str, || {
                    file_entries.iter().map(|f| (f.name.clone(), f.size as i64)).collect()
                });
                // Post audit for file transfer
                self.post_file_audit(
                    FileAuditType::RemoteSend,
                    &path_str,
                    Self::get_files_for_audit(fs::JobType::Generic, file_entries),
                    json!({}),
                );

                // CM will handle the actual file reading and send blocks via IPC
                self.file_transferred = true;
            }
        }
    }

    async fn handle_file_block_from_cm(
        &mut self,
        id: i32,
        file_num: i32,
        data: bytes::Bytes,
        compressed: bool,
    ) {
        // Check if the job is still valid (not cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::debug!(
                "Dropping file block for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }
        // Data protection (#1464): drop a block of an outgoing file a policy
        // blocked, so not a byte of it leaves this computer.
        if self.dlp_blocked_send.contains(&(id, file_num)) {
            return;
        }

        self.nd_audit_transfer_read(id, file_num, data.len());
        // Forward file block to client
        let mut block = FileTransferBlock::new();
        block.id = id;
        block.file_num = file_num;
        block.data = data;
        block.compressed = compressed;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_block(block);
        msg.set_file_response(fr);
        self.send(msg).await;
    }

    async fn handle_file_read_done(&mut self, id: i32, file_num: i32) {
        // Data protection (#1464): a blocked outgoing file sent no bytes and was
        // already failed to the caller, so don't forward its "done".
        if self.dlp_blocked_send.contains(&(id, file_num)) {
            return;
        }
        // Drop stale completions for cancelled/unknown jobs
        if !self.cm_read_job_ids.remove(&id) {
            log::debug!(
                "Dropping FileReadDone for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        self.nd_audit_transfer_end(false, id, hbb_common::audit::TransferResult::Done, None, None);
        // Forward done message to client
        let mut done = FileTransferDone::new();
        done.id = id;
        done.file_num = file_num;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_done(done);
        msg.set_file_response(fr);
        self.send(msg).await;
    }

    async fn handle_file_read_error(&mut self, id: i32, file_num: i32, err: String) {
        // Drop stale errors for cancelled/unknown jobs
        if !self.cm_read_job_ids.remove(&id) {
            log::debug!(
                "Dropping FileReadError for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        self.nd_audit_transfer_end(false, id, hbb_common::audit::TransferResult::Failed, None, None);
        // Forward error to client
        self.send(fs::new_error(id, err, file_num)).await;
    }

    async fn handle_file_digest_from_cm(
        &mut self,
        id: i32,
        file_num: i32,
        last_modified: u64,
        file_size: u64,
        is_resume: bool,
        content_hash: bool,
    ) {
        // Check if the job is still valid (not cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::debug!(
                "Dropping digest for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }
        // Data protection (#1464): a blocked outgoing file. The CM's read job
        // waits for a send-confirm after its digest, so tell it to skip this
        // file and move on; dropping the digest would hang the job. The far side
        // was already told the file is skipped when the job started.
        if self.dlp_blocked_send.contains(&(id, file_num)) {
            self.send_fs(ipc::FS::SendConfirmForRead {
                id,
                file_num,
                skip: true,
                offset_blk: 0,
                conn_id: self.inner.id(),
            });
            return;
        }

        // Forward digest to client for overwrite detection
        let mut digest = FileTransferDigest::new();
        digest.id = id;
        digest.file_num = file_num;
        digest.last_modified = last_modified;
        digest.file_size = file_size;
        digest.is_upload = false; // Server sending to client
        digest.is_resume = is_resume;
        digest.nd_content_hash = content_hash;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_digest(digest);
        msg.set_file_response(fr);
        self.send(msg).await;
    }

    async fn process_new_read_job(&mut self, mut job: fs::TransferJob, path: String) {
        // Data protection (#1464): this computer sends files out, so the gate
        // judges each real file by its final name (outgoing) before the listing
        // goes to the caller. A folder's blocked files are left out so the rest
        // still go; if every file is blocked the job never starts. A printer job
        // carries no file to judge by ending. This is the non-Windows read; the
        // Windows CM read is gated in handle_read_job_init_result.
        if job.r#type == fs::JobType::Generic {
            let entries = job.files().to_vec();
            let mut blocked: std::collections::HashSet<i32> = std::collections::HashSet::new();
            let mut tally = crate::hbbs_http::data_protection::Tally::default();
            // Load the kept policies once for the whole transfer (#1464).
            crate::hbbs_http::data_protection::load_kept();
            for (i, f) in entries.iter().enumerate() {
                let judged = crate::dataprotection::final_path(&path, &f.name);
                match file_send_gate(&judged) {
                    FileSendGate::Block(_, hit) => {
                        blocked.insert(i as i32);
                        tally.add(hit, &judged);
                    }
                    FileSendGate::Log(hit) => tally.add(hit, &judged),
                    FileSendGate::Allow => {}
                }
            }
            // One event for the whole transfer, the strongest action's policy with
            // a count (and the first names when that policy shows them) (#1464).
            tally.report("outgoing");
            if !tally.is_empty() {
                tokio::spawn(crate::hbbs_http::data_protection::hand_events_to_service());
            }
            // Every file blocked (a single blocked file, or a whole folder): the
            // job never starts. An empty folder has nothing blocked, so it is not
            // treated as blocked and goes on.
            if crate::dataprotection::blocks_the_whole_job(entries.len(), blocked.len()) {
                self.send(fs::new_error(job.id, crate::dataprotection::BLOCKED_MESSAGE, -1)).await;
                return;
            }
            // A folder with some blocked files: keep the whole listing (the caller
            // sees every file), but mark the blocked ones so the read job skips
            // them with a notice — the person sees how many were left out and the
            // rest still go.
            if !blocked.is_empty() {
                job.set_dlp_blocked(blocked, crate::dataprotection::BLOCKED_MESSAGE.to_string());
            }
        }
        let files = job.files().to_owned();
        let job_type = job.r#type;
        let audit_name = if job_type == fs::JobType::Printer { "Remote print" } else { path.as_str() };
        self.nd_audit_transfer_begins(job.id, false, audit_name, || {
            files.iter().map(|f| (f.name.clone(), f.size as i64)).collect()
        });
        self.send(fs::new_dir(job.id, path.clone(), files.clone()))
            .await;
        job.is_remote = true;
        job.conn_id = self.inner.id();
        self.read_jobs.push(job);
        self.file_timer = crate::rustdesk_interval(time::interval(MILLI1));
        let audit_path = if job_type == fs::JobType::Printer {
            "Remote print".to_owned()
        } else {
            path
        };
        self.post_file_audit(
            FileAuditType::RemoteSend,
            &audit_path,
            Self::get_files_for_audit(job_type, files),
            json!({}),
        );
    }

    async fn handle_all_files_result(
        &mut self,
        id: i32,
        path: String,
        result: Result<Vec<u8>, String>,
    ) {
        match result {
            Err(err) => {
                self.send(fs::new_error(id, err, -1)).await;
            }
            Ok(bytes) => {
                // Deserialize FileDirectory from protobuf bytes and send as FileResponse
                match FileDirectory::parse_from_bytes(&bytes) {
                    Ok(fd) => {
                        let mut msg = Message::new();
                        let mut fr = FileResponse::new();
                        fr.set_dir(fd);
                        msg.set_file_response(fr);
                        self.send(msg).await;
                    }
                    Err(e) => {
                        self.send(fs::new_error(
                            id,
                            format!("deserialize failed for {}: {}", path, e),
                            -1,
                        ))
                        .await;
                    }
                }
            }
        }
    }

    fn read_empty_dirs(&mut self, dir: &str, include_hidden: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadEmptyDirs {
            dir,
            include_hidden,
        });
    }

    fn read_dir(&mut self, dir: &str, include_hidden: bool, or_home: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadDir {
            dir,
            include_hidden,
            or_home,
        });
    }

    /// Create a new read job and start processing it (Connection-side).
    ///
    /// This is a generic Connection-side read job creation helper used for:
    /// - Generic file transfers on non-Windows platforms
    /// - Printer jobs on all platforms (including Windows)
    ///
    /// On Windows, generic file reads are delegated to CM via `start_read_job()` in
    /// `src/ui_cm_interface.rs` for elevated access. Printer jobs bypass this delegation
    /// since they read from in-memory data (`MemoryCursor`), not the filesystem.
    ///
    /// Both Connection-side and CM-side implementations use `TransferJob::new_read()`
    /// with similar parameters. When modifying job creation logic, ensure both paths
    /// stay in sync.
    async fn create_and_start_read_job(
        &mut self,
        id: i32,
        job_type: fs::JobType,
        data_source: fs::DataSource,
        file_num: i32,
        include_hidden: bool,
        overwrite_detection: bool,
        path: String,
        check_file_limit: bool,
    ) {
        if crate::common::need_fs_cm_send_files() && matches!(data_source, fs::DataSource::FilePath(_)) {
            // The helper's work, with the rights of the session's account
            log::error!("#{} Left out: this process opens no files", self.inner.id());
            self.send(fs::new_error(id, "Permission denied", -1)).await;
            return;
        }
        match fs::TransferJob::new_read(
            id,
            job_type,
            "".to_string(),
            data_source,
            file_num,
            include_hidden,
            false,
            overwrite_detection,
        ) {
            Err(err) => {
                self.send(fs::new_error(id, err, 0)).await;
            }
            Ok(job) => {
                if check_file_limit {
                    if let Err(msg) =
                        crate::ui_cm_interface::check_file_count_limit(job.files().len())
                    {
                        self.send(fs::new_error(id, msg, -1)).await;
                        return;
                    }
                }
                self.process_new_read_job(job, path).await;
            }
        }
    }

    #[inline]
    async fn send(&mut self, msg: Message) {
        allow_err!(self.stream.send(&msg).await);
    }

    pub fn alive_conns() -> Vec<i32> {
        ALIVE_CONNS.lock().unwrap().clone()
    }

    #[cfg(windows)]
    fn portable_check(&mut self) {
        if self.portable.is_installed || !self.is_remote() || !self.keyboard {
            return;
        }
        let failed_starts = portable_client::failed_starts();
        if self.portable.failed_starts != failed_starts {
            self.portable.failed_starts = failed_starts;
            self.send_to_cm(ipc::Data::DataPortableService(
                ipc::DataPortableService::CmElevationFailed,
            ));
            // The caller who asked waits for it
            if std::mem::take(&mut self.portable.asked_by_peer) {
                self.portable.failure_to_tell = Some(Instant::now());
            }
        }
        let running = portable_client::running();
        self.portable.asked_by_peer &= !running;
        if running {
            self.portable.failure_to_tell = None;
        }
        let show_elevation = !running;
        self.send_to_cm(ipc::Data::DataPortableService(
            ipc::DataPortableService::CmShowElevation(show_elevation),
        ));
        if self.authorized {
            let p = &mut self.portable;
            if Some(running) != p.last_running {
                p.last_running = Some(running);
                let mut misc = Misc::new();
                misc.set_portable_service_running(running);
                let mut msg = Message::new();
                msg.set_misc(misc);
                self.inner.send(msg.into());
            }
            let uac = crate::video_service::IS_UAC_RUNNING.lock().unwrap().clone();
            if p.last_uac != uac {
                p.last_uac = uac;
                if !uac || !running {
                    let mut misc = Misc::new();
                    misc.set_uac(uac);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
            let foreground_window_elevated = crate::video_service::IS_FOREGROUND_WINDOW_ELEVATED
                .lock()
                .unwrap()
                .clone();
            if p.last_foreground_window_elevated != foreground_window_elevated {
                p.last_foreground_window_elevated = foreground_window_elevated;
                if !foreground_window_elevated || !running {
                    let mut misc = Misc::new();
                    misc.set_foreground_window_elevated(foreground_window_elevated);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
            // The caller's app closes the failure when it hears that Windows'
            // prompt or the elevated window is gone, so that goes out first
            let prompt_there = uac || foreground_window_elevated;
            if p.failure_to_tell
                .map_or(false, |since| !prompt_there || since.elapsed() > PROMPT_CLOSES_WITHIN)
            {
                p.failure_to_tell = None;
                let mut misc = Misc::new();
                misc.set_elevation_response(ELEVATION_FAILED.to_owned());
                let mut msg = Message::new();
                msg.set_misc(misc);
                self.inner.send(msg.into());
            }
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn release_pressed_modifiers(&mut self) {
        for modifier in self.pressed_modifiers.iter() {
            rdev::simulate(&rdev::EventType::KeyRelease(*modifier)).ok();
        }
        self.pressed_modifiers.clear();
    }

    fn get_auto_disconenct_timer() -> Option<(Instant, u64)> {
        if Config::get_option("allow-auto-disconnect") == "Y" {
            let mut minute: u64 = Config::get_option("auto-disconnect-timeout")
                .parse()
                .unwrap_or(10);
            if minute == 0 {
                minute = 10;
            }
            Some((Instant::now(), minute))
        } else {
            None
        }
    }

    fn update_auto_disconnect_timer(&mut self) {
        self.auto_disconnect_timer
            .as_mut()
            .map(|t| t.0 = Instant::now());
        self.note_remote_activity();
    }

    #[cfg(feature = "hwcodec")]
    fn update_supported_encoding(&mut self) {
        let Some(last) = &self.last_supported_encoding else {
            return;
        };
        let usable = scrap::codec::Encoder::usable_encoding();
        let Some(usable) = usable else {
            return;
        };
        if usable.vp8 != last.vp8
            || usable.av1 != last.av1
            || usable.h264 != last.h264
            || usable.h265 != last.h265
        {
            let mut misc: Misc = Misc::new();
            let supported_encoding = SupportedEncoding {
                vp8: usable.vp8,
                av1: usable.av1,
                h264: usable.h264,
                h265: usable.h265,
                ..last.clone()
            };
            log::info!("update supported encoding: {:?}", supported_encoding);
            self.last_supported_encoding = Some(supported_encoding.clone());
            misc.set_supported_encoding(supported_encoding);
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.inner.send(msg.into());
        };
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_cursor_switch_display(&mut self, pos: CursorPosition) {
        if self.multi_ui_session {
            return;
        }
        let displays = super::display_service::get_sync_displays();
        let d_index = displays.iter().position(|d| {
            let scale = d.scale;
            pos.x >= d.x
                && pos.y >= d.y
                && (pos.x - d.x) as f64 * scale < d.width as f64
                && (pos.y - d.y) as f64 * scale < d.height as f64
        });
        if let Some(d_index) = d_index {
            if self.display_idx != d_index {
                let mut misc = Misc::new();
                misc.set_follow_current_display(d_index as i32);
                let mut msg_out = Message::new();
                msg_out.set_misc(misc);
                self.send(msg_out).await;
            }
        }
    }

    #[inline]
    fn session_key(&self) -> SessionKey {
        SessionKey {
            peer_id: self.lr.my_id.clone(),
            name: self.lr.my_name.clone(),
            session_id: self.lr.session_id,
        }
    }

    fn is_authed_remote_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::Remote;
        }
        false
    }

    fn is_authed_view_camera_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::ViewCamera;
        }
        false
    }

    fn should_handle_render_broadcast_message(&self) -> bool {
        matches!(
            self.authed_conn_type(),
            Some(AuthConnType::Remote | AuthConnType::ViewCamera)
        )
    }

    fn should_handle_text_clipboard_message(&self) -> bool {
        matches!(self.authed_conn_type(), Some(AuthConnType::Remote))
    }

    fn scoped_update_option_message(&self, option: &OptionMessage) -> Option<OptionMessage> {
        match self.authed_conn_type() {
            Some(AuthConnType::ViewCamera) => Self::scoped_view_camera_option(option).0,
            Some(AuthConnType::Terminal) => Self::scoped_terminal_login_option(option).0,
            Some(AuthConnType::Remote | AuthConnType::FileTransfer | AuthConnType::PortForward)
            | None => None,
        }
    }

    fn authed_conn_type(&self) -> Option<AuthConnType> {
        self.authed_conn_id.as_ref().map(|id| id.conn_type())
    }

    async fn handle_authorized_scope_violation(&mut self, message: &'static str) -> bool {
        let conn_type = self
            .authed_conn_type()
            .map(AuthConnType::as_str)
            .unwrap_or("unknown");
        let is_first = self.scope_violation_messages.insert(message);
        if is_first {
            log::warn!(
                "Received out-of-scope message in {} session: {}",
                conn_type,
                message
            );
        } else {
            log::debug!(
                "Received repeated out-of-scope message in {} session: {}",
                conn_type,
                message
            );
        }
        if is_first && Config::get_bool_option(keys::OPTION_ALLOW_SCOPE_VIOLATION_ALARM) {
            self.post_session_scope_violation_alarm(message);
        }
        if Config::get_bool_option(keys::OPTION_ALLOW_SCOPE_VIOLATION_CLOSE) {
            self.send_close_reason_no_retry("Connection not allowed")
                .await;
            self.on_close("Session scope violation", true).await;
            return false;
        }
        true
    }

    fn authorized_scope_violation(&self, msg: &Message) -> Option<&'static str> {
        let Some(conn_type) = self.authed_conn_type() else {
            return (!Self::is_connection_housekeeping_message(msg)).then_some("session.auth_type");
        };
        Self::authorized_message_scope_violation(conn_type, msg)
    }

    async fn update_scoped_login_options(&mut self) {
        let Some(option) = self.options_in_login.take() else {
            return;
        };
        let Some(conn_type) = self.authed_conn_type() else {
            // Unreachable, but just in case, we drop the options if the connection type is unknown.
            log::warn!(
                "Dropping scoped login options because authorized connection type is unknown"
            );
            return;
        };
        let (scoped, violation) = Self::scoped_login_option(conn_type, &option);
        if let Some(message) = violation {
            log::debug!(
                "Filtering {} session login options outside scope: {}",
                conn_type.as_str(),
                message
            );
        }
        if let Some(option) = scoped {
            self.update_options(&option).await;
        }
    }

    fn scoped_login_option(
        conn_type: AuthConnType,
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        match conn_type {
            AuthConnType::Remote => (Some(option.clone()), None),
            AuthConnType::ViewCamera => Self::scoped_view_camera_option(option),
            AuthConnType::Terminal => Self::scoped_terminal_login_option(option),
            AuthConnType::FileTransfer | AuthConnType::PortForward => {
                let violation = Self::option_has_any_field(option).then_some("login.option");
                (None, violation)
            }
        }
    }

    fn scoped_terminal_login_option(
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        let mut scoped = OptionMessage::new();
        let mut violation = false;
        match option.terminal_persistent.enum_value() {
            Ok(value) => scoped.terminal_persistent = value.into(),
            Err(_) => violation = true,
        }
        if Self::option_has_non_terminal_login_field(option) {
            violation = true;
        }
        let scoped = Self::option_has_any_field(&scoped).then_some(scoped);
        (scoped, violation.then_some("login.option"))
    }

    fn authorized_message_scope_violation(
        conn_type: AuthConnType,
        msg: &Message,
    ) -> Option<&'static str> {
        if Self::is_connection_housekeeping_message(msg) {
            return None;
        }
        // Legacy clients can broadcast render-refresh messages to all opened sessions.
        // Clipboard messages may also be broadcast to FileTransfer/Terminal sessions while
        // the client still considers text clipboard sync required, and handlers ignore them.
        let noop_compat = match conn_type {
            AuthConnType::FileTransfer | AuthConnType::Terminal => {
                Self::is_render_broadcast_noop_compat_message(msg)
                    || Self::is_text_clipboard_noop_compat_message(msg)
            }
            AuthConnType::PortForward => Self::is_render_broadcast_noop_compat_message(msg),
            AuthConnType::ViewCamera => Self::is_text_clipboard_noop_compat_message(msg),
            _ => false,
        };
        if noop_compat {
            return None;
        }
        let allowed = match conn_type {
            AuthConnType::Remote => true,
            AuthConnType::FileTransfer => Self::is_file_transfer_scoped_message(msg),
            AuthConnType::PortForward => false,
            AuthConnType::ViewCamera => Self::is_view_camera_scoped_message(msg),
            AuthConnType::Terminal => Self::is_terminal_scoped_message(msg),
        };
        (!allowed).then(|| Self::message_family(msg))
    }

    fn is_render_broadcast_noop_compat_message(msg: &Message) -> bool {
        let Some(message::Union::Misc(misc)) = msg.union.as_ref() else {
            return false;
        };
        match misc.union.as_ref() {
            Some(misc::Union::RefreshVideo(_)) | Some(misc::Union::RefreshVideoDisplay(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_supported_decoding_only_option(option),
            _ => false,
        }
    }

    fn is_text_clipboard_noop_compat_message(msg: &Message) -> bool {
        matches!(
            msg.union.as_ref(),
            Some(message::Union::Clipboard(_)) | Some(message::Union::MultiClipboards(_))
        )
    }

    fn is_supported_decoding_only_option(option: &OptionMessage) -> bool {
        option.supported_decoding.is_some()
            && option.image_quality.enum_value() == Ok(ImageQuality::NotSet)
            && option.custom_image_quality == 0
            && option.custom_fps == 0
            && Self::is_bool_option_not_set(option.lock_after_session_end)
            && Self::is_bool_option_not_set(option.show_remote_cursor)
            && Self::is_bool_option_not_set(option.privacy_mode)
            && Self::is_bool_option_not_set(option.block_input)
            && Self::is_bool_option_not_set(option.disable_audio)
            && Self::is_bool_option_not_set(option.disable_clipboard)
            && Self::is_bool_option_not_set(option.enable_file_transfer)
            && Self::is_bool_option_not_set(option.disable_keyboard)
            && Self::is_bool_option_not_set(option.follow_remote_cursor)
            && Self::is_bool_option_not_set(option.follow_remote_window)
            && Self::is_bool_option_not_set(option.disable_camera)
            && Self::is_bool_option_not_set(option.terminal_persistent)
            && Self::is_bool_option_not_set(option.show_my_cursor)
    }

    fn is_connection_housekeeping_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::LoginRequest(_)) => true,
            Some(message::Union::TestDelay(_)) => true,
            Some(message::Union::Misc(misc)) => {
                matches!(misc.union.as_ref(), Some(misc::Union::CloseReason(_)))
            }
            _ => false,
        }
    }

    fn is_file_transfer_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::FileAction(_)) | Some(message::Union::FileResponse(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_file_transfer_scoped_misc(misc),
            _ => false,
        }
    }

    fn is_file_transfer_scoped_misc(misc: &Misc) -> bool {
        #[cfg(windows)]
        if matches!(misc.union.as_ref(), Some(misc::Union::SelectedSid(_))) {
            return true;
        }
        #[cfg(not(windows))]
        let _ = misc;
        false
    }

    fn is_terminal_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::TerminalAction(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_terminal_scoped_misc(misc),
            _ => false,
        }
    }

    fn is_terminal_scoped_misc(misc: &Misc) -> bool {
        match misc.union.as_ref() {
            Some(misc::Union::ChatMessage(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_terminal_scoped_option(option),
            _ => false,
        }
    }

    fn is_terminal_scoped_option(option: &OptionMessage) -> bool {
        Self::scoped_terminal_login_option(option).1.is_none()
    }

    fn is_view_camera_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::ScreenshotRequest(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_view_camera_scoped_misc(misc),
            // Legacy clients may send auto-login input during view-camera connect.
            // The handlers intentionally ignore these messages for view-camera sessions.
            Some(message::Union::MouseEvent(_))
            | Some(message::Union::PointerDeviceEvent(_))
            | Some(message::Union::KeyEvent(_))
            | Some(message::Union::OsLogin(_)) => true,
            Some(message::Union::AudioFrame(_))
            | Some(message::Union::VoiceCallRequest(_))
            | Some(message::Union::VoiceCallResponse(_)) => true,
            _ => false,
        }
    }

    fn is_view_camera_scoped_misc(misc: &Misc) -> bool {
        match misc.union.as_ref() {
            Some(misc::Union::SwitchDisplay(_))
            | Some(misc::Union::CaptureDisplays(_))
            | Some(misc::Union::RefreshVideo(_))
            | Some(misc::Union::RefreshVideoDisplay(_))
            | Some(misc::Union::VideoReceived(_))
            | Some(misc::Union::ChatMessage(_))
            | Some(misc::Union::AudioFormat(_))
            | Some(misc::Union::ClientRecordStatus(_))
            // Though these messages are not expected in normal view-camera sessions,
            // keep them allowed to avoid breaking existing clients that may send them.
            | Some(misc::Union::MessageQuery(_))
            | Some(misc::Union::TogglePrivacyMode(_))
            | Some(misc::Union::ToggleVirtualDisplay(_))
            | Some(misc::Union::ChangeResolution(_))
            | Some(misc::Union::ChangeDisplayResolution(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_view_camera_scoped_option(option),
            #[cfg(windows)]
            Some(misc::Union::SelectedSid(_)) => true,
            _ => false,
        }
    }

    fn is_view_camera_scoped_option(option: &OptionMessage) -> bool {
        Self::scoped_view_camera_option(option).1.is_none()
    }

    // Keep these OptionMessage field lists in sync with message.proto and update_options().
    // New fields must be classified here before limited session types can receive them.
    fn scoped_view_camera_option(
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        let mut scoped = OptionMessage::new();
        let mut violation = false;
        if option.image_quality.enum_value().is_ok() {
            scoped.image_quality = option.image_quality;
        }
        if option.custom_image_quality >= 0 {
            scoped.custom_image_quality = option.custom_image_quality;
        }
        if option.custom_fps >= 0 {
            scoped.custom_fps = option.custom_fps;
        }
        scoped.supported_decoding = option.supported_decoding.clone();
        if let Ok(value) = option.disable_audio.enum_value() {
            scoped.disable_audio = value.into();
        }
        if Self::option_has_non_view_camera_login_field(option) {
            violation = true;
        }
        let scoped = Self::option_has_any_field(&scoped).then_some(scoped);
        (scoped, violation.then_some("login.option"))
    }

    fn option_has_non_view_camera_login_field(option: &OptionMessage) -> bool {
        !(Self::is_bool_option_not_set(option.lock_after_session_end)
            && Self::is_bool_option_not_set(option.show_remote_cursor)
            && Self::is_bool_option_not_set(option.privacy_mode)
            && Self::is_bool_option_not_set(option.block_input)
            && Self::is_bool_option_not_set(option.disable_clipboard)
            && Self::is_bool_option_not_set(option.enable_file_transfer)
            && Self::is_bool_option_not_set(option.disable_keyboard)
            && Self::is_bool_option_not_set(option.follow_remote_cursor)
            && Self::is_bool_option_not_set(option.follow_remote_window)
            && Self::is_bool_option_not_set(option.disable_camera)
            && Self::is_bool_option_not_set(option.terminal_persistent)
            && Self::is_bool_option_not_set(option.show_my_cursor))
    }

    fn option_has_non_terminal_login_field(option: &OptionMessage) -> bool {
        option.image_quality.enum_value() != Ok(ImageQuality::NotSet)
            || option.custom_image_quality != 0
            || option.custom_fps != 0
            || option.supported_decoding.is_some()
            || !Self::is_bool_option_not_set(option.lock_after_session_end)
            || !Self::is_bool_option_not_set(option.show_remote_cursor)
            || !Self::is_bool_option_not_set(option.privacy_mode)
            || !Self::is_bool_option_not_set(option.block_input)
            || !Self::is_bool_option_not_set(option.disable_audio)
            || !Self::is_bool_option_not_set(option.disable_clipboard)
            || !Self::is_bool_option_not_set(option.enable_file_transfer)
            || !Self::is_bool_option_not_set(option.disable_keyboard)
            || !Self::is_bool_option_not_set(option.follow_remote_cursor)
            || !Self::is_bool_option_not_set(option.follow_remote_window)
            || !Self::is_bool_option_not_set(option.disable_camera)
            || !Self::is_bool_option_not_set(option.show_my_cursor)
    }

    fn option_has_any_field(option: &OptionMessage) -> bool {
        Self::option_has_non_terminal_login_field(option)
            || !Self::is_bool_option_not_set(option.terminal_persistent)
    }

    fn is_bool_option_not_set(option: hbb_common::protobuf::EnumOrUnknown<BoolOption>) -> bool {
        option.enum_value() == Ok(BoolOption::NotSet)
    }

    fn message_family(msg: &Message) -> &'static str {
        match msg.union.as_ref() {
            Some(message::Union::MouseEvent(_)) => "mouse_event",
            Some(message::Union::AudioFrame(_)) => "audio_frame",
            Some(message::Union::PointerDeviceEvent(_)) => "pointer_device_event",
            Some(message::Union::KeyEvent(_)) => "key_event",
            Some(message::Union::Clipboard(_)) => "clipboard",
            Some(message::Union::FileAction(_)) => "file_action",
            Some(message::Union::FileResponse(_)) => "file_response",
            Some(message::Union::VoiceCallRequest(_)) => "voice_call_request",
            Some(message::Union::VoiceCallResponse(_)) => "voice_call_response",
            Some(message::Union::MultiClipboards(_)) => "multi_clipboards",
            Some(message::Union::ScreenshotRequest(_)) => "screenshot_request",
            Some(message::Union::ScreenshotResponse(_)) => "screenshot_response",
            Some(message::Union::TerminalAction(_)) => "terminal_action",
            Some(message::Union::OsLogin(_)) => "os_login",
            Some(message::Union::TerminalResponse(_)) => "terminal_response",
            Some(message::Union::Misc(misc)) => Self::misc_message_family(misc),
            Some(_) => "message.other",
            None => "empty",
        }
    }

    fn misc_message_family(misc: &Misc) -> &'static str {
        match misc.union.as_ref() {
            Some(misc::Union::ChatMessage(_)) => "misc.chat_message",
            Some(misc::Union::SwitchDisplay(_)) => "misc.switch_display",
            Some(misc::Union::Option(_)) => "misc.option",
            Some(misc::Union::AudioFormat(_)) => "misc.audio_format",
            Some(misc::Union::CaptureDisplays(_)) => "misc.capture_displays",
            Some(misc::Union::ClientRecordStatus(_)) => "misc.client_record_status",
            Some(misc::Union::TogglePrivacyMode(_)) => "misc.toggle_privacy_mode",
            Some(misc::Union::ToggleVirtualDisplay(_)) => "misc.toggle_virtual_display",
            Some(misc::Union::SelectedSid(_)) => "misc.selected_sid",
            Some(misc::Union::ChangeResolution(_)) => "misc.change_resolution",
            Some(misc::Union::ChangeDisplayResolution(_)) => "misc.change_display_resolution",
            Some(misc::Union::MessageQuery(_)) => "misc.message_query",
            Some(misc::Union::FollowCurrentDisplay(_)) => "misc.follow_current_display",
            Some(misc::Union::SwitchSidesRequest(_)) => "misc.switch_sides_request",
            Some(_) => "misc.other",
            None => "misc.empty",
        }
    }

    #[cfg(feature = "unix-file-copy-paste")]
    async fn handle_file_clip(&mut self, clip: clipboard::ClipboardFile) {
        let is_stopping_allowed = clip.is_stopping_allowed();
        let file_transfer_enabled = self.file_transfer_enabled();
        let stop = is_stopping_allowed && !file_transfer_enabled;
        log::debug!(
            "Process clipboard message from clip, stop: {}, is_stopping_allowed: {}, file_transfer_enabled: {}",
            stop, is_stopping_allowed, file_transfer_enabled);
        if !stop {
            use hbb_common::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
            // Note: Code will not reach here if `crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"` is true.
            // Because `file-clipboard` service will not be subscribed.
            // But we still check it here to keep the same logic to windows version in `ui_cm_interface.rs`.
            if clip.is_beginning_message()
                && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
            {
                // If one way file transfer is enabled, don't send clipboard file to client
            } else {
                // Maybe we should end the connection, because copy&paste files causes everything to wait.
                allow_err!(
                    self.stream
                        .send(&crate::clipboard_file::clip_2_msg(clip))
                        .await
                );
            }
        }
    }

    #[inline]
    #[cfg(feature = "unix-file-copy-paste")]
    fn try_empty_file_clipboard(&mut self) {
        try_empty_clipboard_files(ClipboardSide::Host, self.inner.id());
    }

    /// The caller controls the computer: what is printed on it now is theirs.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn note_input(&self) {
        #[cfg(all(target_os = "windows", feature = "flutter"))]
        self.print_notes.input(get_time());
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_printer_request(&mut self, data: Vec<u8>) {
        // This path is only used to identify the printer job.
        let path = format!("RustDesk://FsJob//Printer/{}", get_time());

        let msg = fs::new_send(0, fs::JobType::Printer, path.clone(), 1, false);
        self.send(msg).await;
        self.print_offers.add(path, data, std::time::Instant::now());
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_remote_printing_disallowed(&mut self) {
        let mut msg_out = Message::new();
        let res = MessageBox {
            msgtype: "custom-nook-nocancel-hasclose".to_owned(),
            title: "remote-printing-disallowed-tile-tip".to_owned(),
            text: "remote-printing-disallowed-text-tip".to_owned(),
            link: "".to_owned(),
            ..Default::default()
        };
        msg_out.set_message_box(res);
        self.send(msg_out).await;
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn update_terminal_persistence(&mut self, persistent: bool) {
        // A session while nobody is signed in ends with its connection
        #[cfg(target_os = "macos")]
        let persistent = persistent && self.nd_signed_out.is_none();
        self.terminal_persistent = persistent;
        terminal_service::set_persistent(&self.terminal_service_id, persistent).ok();
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn init_terminal_service(&mut self) {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreachable, but keep it for safety
            log::error!("Terminal user token is not set.");
            return;
        };
        if self.terminal_service_id.is_empty() {
            self.terminal_service_id = terminal_service::generate_service_id();
        }
        if let Some(run_as) = self.nd_shell_run_as.as_deref() {
            crate::headless::note_run_as(&self.terminal_service_id, run_as);
        }
        #[cfg(target_os = "macos")]
        if let Some(granted) = self.nd_signed_out.as_ref() {
            crate::signed_out::note(&self.terminal_service_id, granted);
        }
        let s = Box::new(terminal_service::new(
            self.terminal_service_id.clone(),
            self.terminal_persistent,
            user_token.to_terminal_service_token(),
        ));
        s.on_subscribe(self.inner.clone());
        self.terminal_generic_service = Some(s);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_terminal_action(&mut self, action: TerminalAction) -> ResultType<()> {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreacheable, but keep it for safety
            bail!("Terminal user token is not set.");
        };
        let mut proxy = terminal_service::TerminalServiceProxy::new(
            self.terminal_service_id.clone(),
            Some(self.terminal_persistent),
            user_token.to_terminal_service_token(),
        );

        // Shells opened before the organization turned them off go on
        let off = matches!(action.union, Some(terminal_action::Union::Open(_)))
            .then(|| self.nd_shell_off())
            .flatten();
        let handled = match off {
            Some(words) => Err(hbb_common::anyhow::anyhow!(words)),
            None => proxy.handle_action(&action),
        };
        if let Ok(Some(response)) = &handled {
            self.nd_audit_terminal_response(response);
        }
        match handled {
            Ok(Some(response)) => {
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
            Ok(None) => {
                // No response needed
            }
            Err(err) => {
                let mut response = TerminalResponse::new();
                let mut error = TerminalError::new();
                error.message = format!("Failed to handle action: {}", err);
                response.set_error(error);
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
        }

        Ok(())
    }
}

/// Opens the session back to the caller `id` in a window of the person
/// signed in here, with their rights, after they agreed to it. `off` is what
/// was off in the caller's session.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn start_switched_session(id: &str, uuid: uuid::Uuid, off: Vec<Permission>) -> ResultType<()> {
    if !insert_pending_switch_sides_uuid(id.to_owned(), uuid) {
        return Ok(());
    }
    let uuid_text = uuid.to_string();
    let args = vec!["--connect", id, "--switch_uuid", uuid_text.as_str()];
    #[cfg(windows)]
    let started = crate::platform::windows::run_window_as_person(args);
    #[cfg(not(windows))]
    let started = crate::run_me(args).map(|_| ()).map_err(Into::into);
    if started.is_err() {
        // No window takes this request any more
        claim_pending_switch_sides_uuid(id, &uuid);
    } else {
        super::switch_sides::note_agreed(id, uuid, off);
    }
    started
}

/// Lets `id` in once with `uuid`, without what is in `off`.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn insert_switch_sides_uuid(id: String, uuid: uuid::Uuid, off: Vec<Permission>) {
    SWITCH_SIDES_UUID
        .lock()
        .unwrap()
        .insert(id, (tokio::time::Instant::now(), uuid, off));
}

/// The uuid that lets `id` in when it switches back out of the session the
/// person here agreed to with `switched`. None without such a session.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn switch_back_uuid(id: String, switched: &uuid::Uuid) -> Option<uuid::Uuid> {
    let off = super::switch_sides::take_agreed(&id, switched)?;
    let uuid = super::switch_sides::new_uuid();
    insert_switch_sides_uuid(id, uuid, off);
    Some(uuid)
}

/// Whether this computer asked `id` to switch sides with this uuid, once,
/// and what stays off in the session then. The
/// uuid is what proves it. Of the ID only the part before the server counts:
/// the caller typed the server as it liked, and the other computer names its
/// own one, with the port.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn take_switch_sides_uuid(id: &str, uuid: &uuid::Uuid) -> Option<Vec<Permission>> {
    use super::switch_sides::without_server;
    let mut uuids = SWITCH_SIDES_UUID.lock().unwrap();
    uuids.retain(|_, (instant, _, _)| instant.elapsed() < SWITCH_SIDES_ANSWER_TTL);
    let asked = uuids
        .iter()
        .find(|(asked, (_, asked_uuid, _))| {
            asked_uuid == uuid && without_server(asked) == without_server(id)
        })
        .map(|(asked, _)| asked.clone())?;
    uuids.remove(&asked).map(|(_, _, off)| off)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn insert_pending_switch_sides_uuid(id: String, uuid: uuid::Uuid) -> bool {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    uuids.retain(|_, (instant, _, _)| instant.elapsed() < SWITCH_SIDES_UUID_TTL);
    if uuids.get(&id).map(|(_, stored_uuid, _)| stored_uuid) == Some(&uuid) {
        return false;
    }
    uuids.insert(id, (tokio::time::Instant::now(), uuid, false));
    true
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn has_pending_switch_sides_uuid(id: &str, uuid: &uuid::Uuid) -> bool {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    uuids.retain(|_, (instant, _, _)| instant.elapsed() < SWITCH_SIDES_UUID_TTL);
    uuids
        .get(id)
        .map(|(_, stored_uuid, claimed)| stored_uuid == uuid && !*claimed)
        == Some(true)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn claim_pending_switch_sides_uuid(id: &str, uuid: &uuid::Uuid) -> bool {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    uuids.retain(|_, (instant, _, _)| instant.elapsed() < SWITCH_SIDES_UUID_TTL);
    // Keep claimed entries until expiry so replaying a request cannot launch another connection.
    if let Some((_, stored_uuid, claimed)) = uuids.get_mut(id) {
        if stored_uuid == uuid && !*claimed {
            *claimed = true;
            return true;
        }
    }
    false
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
// IPC bootstrap summary:
// - Start CM when missing, then bridge bidirectional messages between this task and CM IPC.
async fn start_ipc(
    mut rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
) -> ResultType<()> {
    use hbb_common::anyhow::anyhow;

    // On the sign-in screen the window waits for someone to sign in, unless
    // the person works over Remote Desktop: then it goes to their session,
    // where they hear about the session (neodesk#821)
    #[cfg(windows)]
    let person_session = loop {
        if !crate::platform::is_prelogin() {
            break None;
        }
        if let Some(session) = crate::platform::windows::person_session_beside_own() {
            log::info!("The sign-in screen is served; the connection window goes to session {session}");
            break Some(session);
        }
        sleep(1.).await;
    };
    #[cfg(not(windows))]
    loop {
        if !crate::platform::is_prelogin() {
            break;
        }
        sleep(1.).await;
    }
    let mut stream = None;
    #[cfg(windows)]
    let mut name = ipc::cm_pipe::name();
    match crate::ipc::connect(1000, "_cm").await {
        Ok(s) => stream = Some(s),
        #[cfg(windows)]
        Err(err) => name = ipc::cm_pipe::name_after(&name, &err),
        #[cfg(not(windows))]
        Err(_) => {}
    }
    if stream.is_none() {
        #[cfg(windows)]
        let args = ipc::cm_pipe::window_args(&name);
        #[cfg(not(windows))]
        let args = vec!["--cm"];
        let run_done;
        if crate::platform::is_root() {
            let mut res = Ok(None);
            for _ in 0..10 {
                #[cfg(windows)]
                {
                    log::debug!("Start cm");
                    res = crate::platform::windows::run_as_person(args.clone(), person_session);
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                {
                    log::debug!("Start cm");
                    res = crate::platform::run_as_user(args.clone());
                }
                #[cfg(target_os = "linux")]
                {
                    log::debug!("Start cm");
                    res = crate::platform::run_as_user(args.clone(), None, None::<(&str, &str)>);
                }
                if res.is_ok() {
                    break;
                }
                log::error!("Failed to run cm: {res:?}");
                sleep(1.).await;
            }
            if let Some(task) = res? {
                super::CHILD_PROCESS.lock().unwrap().push(task);
            }
            run_done = true;
        } else {
            run_done = false;
        }
        if !run_done {
            log::debug!("Start cm");
            super::CHILD_PROCESS
                .lock()
                .unwrap()
                .push(crate::run_me(args)?);
        }
        #[cfg(windows)]
        let mut started_again = false;
        for _ in 0..20 {
            sleep(0.3).await;
            match crate::ipc::connect(1000, "_cm").await {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                // The window couldn't take its name: once more, under the new
                // one
                #[cfg(windows)]
                Err(err) if !started_again => {
                    let next = ipc::cm_pipe::name_after(&name, &err);
                    if next != name {
                        started_again = true;
                        let args = ipc::cm_pipe::window_args(&next);
                        if let Some(task) =
                            crate::platform::windows::run_as_person(args, person_session)?
                        {
                            super::CHILD_PROCESS.lock().unwrap().push(task);
                        }
                    }
                }
                Err(_) => {}
            }
        }
    }
    if stream.is_none() {
        bail!("Failed to connect to connection manager");
    }

    let mut stream = stream.ok_or(anyhow!("none stream"))?;
    loop {
        tokio::select! {
            res = stream.next() => {
                match res {
                    Err(err) => {
                        return Err(err.into());
                    }
                    Ok(Some(data)) => {
                        match data {
                            ipc::Data::ClickTime(_)=> {
                                let ct = remote_click_time();
                                let data = ipc::Data::ClickTime(ct);
                                stream.send(&data).await?;
                            }
                            // FileBlockFromCM: data is always sent separately via send_raw.
                            // The data field has #[serde(skip)], so it's empty after deserialization.
                            // Read the raw data bytes following this message.
                            //
                            // Note: Empty data (for empty files) is correctly handled. BytesCodec with
                            // raw=false adds a length prefix, so next_raw() returns empty BytesMut for
                            // zero-length frames. This mirrors the WriteBlock pattern below.
                            ipc::Data::FileBlockFromCM { id, file_num, data: _, compressed, conn_id } => {
                                let raw_data = stream.next_raw().await?;
                                tx_from_cm.send(ipc::Data::FileBlockFromCM {
                                    id,
                                    file_num,
                                    data: raw_data.into(),
                                    compressed,
                                    conn_id,
                                })?;
                            }
                            _ => {
                                tx_from_cm.send(data)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            res = rx_to_cm.recv() => {
                match res {
                    Some(data) => {
                        if let Data::FS(ipc::FS::WriteBlock{id,
                            file_num,
                            data,
                            compressed}) = data {
                                stream.send(&Data::FS(ipc::FS::WriteBlock{id, file_num, data: Bytes::new(), compressed})).await?;
                                stream.send_raw(data).await?;
                        } else {
                            stream.send(&data).await?;
                        }
                    }
                    None => {
                        bail!("expected");
                    }
                }
            }
        }
    }
}

// in case screen is sleep and blank, here to activate it
fn try_activate_screen() {
    #[cfg(windows)]
    std::thread::spawn(|| {
        mouse_move_relative(-6, -6);
        std::thread::sleep(std::time::Duration::from_millis(30));
        mouse_move_relative(6, 6);
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AlarmAuditType {
    IpWhitelist = 0,
    ExceedThirtyAttempts = 1,
    SixAttemptsWithinOneMinute = 2,
    // ExceedThirtyLoginAttempts = 3,
    // MultipleLoginsAttemptsWithinOneMinute = 4,
    // MultipleLoginsAttemptsWithinOneHour = 5,
    ExceedIPv6PrefixAttempts = 6,
    TerminalOsLoginBackoff = 7,
    TerminalOsLoginConcurrency = 8,
    SessionScopeViolation = 9,
    IdWhitelist = 10,
    IpBlocked = 11,
    // 12 says that an audit record is missing (audit_outbox.rs)
}

pub enum FileAuditType {
    RemoteSend = 0,
    RemoteReceive = 1,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileActionLog {
    id: i32,
    conn_id: i32,
    path: String,
    dir: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileRenameLog {
    conn_id: i32,
    path: String,
    new_name: String,
}

struct FileRemoveLogControl {
    conn_id: i32,
    instant: Instant,
    removed_files: Vec<FileRemoveFile>,
    removed_dirs: Vec<FileRemoveDir>,
}

impl FileRemoveLogControl {
    fn new(conn_id: i32) -> Self {
        FileRemoveLogControl {
            conn_id,
            instant: Instant::now(),
            removed_files: vec![],
            removed_dirs: vec![],
        }
    }

    fn on_remove_file(&mut self, f: FileRemoveFile) -> Option<ipc::Data> {
        self.instant = Instant::now();
        self.removed_files.push(f.clone());
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: f.id,
                conn_id: self.conn_id,
                path: f.path,
                dir: false,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_remove_dir(&mut self, d: FileRemoveDir) -> Option<ipc::Data> {
        self.instant = Instant::now();
        let direct_child = |parent: &str, child: &str| {
            PathBuf::from(child).parent().map(|x| x.to_path_buf()) == Some(PathBuf::from(parent))
        };
        self.removed_files
            .retain(|f| !direct_child(&f.path, &d.path));
        self.removed_dirs
            .retain(|x| !direct_child(&d.path, &x.path));
        if !self
            .removed_dirs
            .iter()
            .any(|x| direct_child(&x.path, &d.path))
        {
            self.removed_dirs.push(d.clone());
        }
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: d.id,
                conn_id: self.conn_id,
                path: d.path,
                dir: true,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_timer(&mut self) -> Vec<ipc::Data> {
        if self.instant.elapsed().as_secs() < 1 {
            return vec![];
        }
        let mut v: Vec<ipc::Data> = vec![];
        self.removed_files
            .drain(..)
            .map(|f| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: f.id,
                        conn_id: self.conn_id,
                        path: f.path,
                        dir: false,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        self.removed_dirs
            .drain(..)
            .map(|d| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: d.id,
                        conn_id: self.conn_id,
                        path: d.path,
                        dir: true,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        v
    }
}

fn start_wakelock_thread() -> std::sync::mpsc::Sender<(usize, usize)> {
    // Check if we should keep awake during incoming sessions
    use crate::platform::{get_wakelock, WakeLock};
    let (tx, rx) = std::sync::mpsc::channel::<(usize, usize)>();
    std::thread::spawn(move || {
        let mut wakelock: Option<WakeLock> = None;
        let mut last_display = false;
        loop {
            match rx.recv() {
                Ok((conn_count, remote_count)) => {
                    let keep_awake = config::Config::get_bool_option(
                        keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS,
                    );
                    *WAKELOCK_KEEP_AWAKE_OPTION.lock().unwrap() = Some(keep_awake);
                    if conn_count == 0 || !keep_awake {
                        if wakelock.is_some() {
                            wakelock = None;
                            log::info!("drop wakelock");
                        }
                    } else {
                        let mut display = remote_count > 0;
                        if let Some(_w) = wakelock.as_mut() {
                            if display != last_display {
                                #[cfg(any(target_os = "windows", target_os = "macos"))]
                                {
                                    log::info!("set wakelock display to {display}");
                                    if let Err(e) = _w.set_display(display) {
                                        log::error!(
                                            "failed to set wakelock display to {display}: {e:?}"
                                        );
                                    }
                                }
                            }
                        } else {
                            if cfg!(target_os = "linux") {
                                display = true;
                            }
                            wakelock = Some(get_wakelock(display));
                        }
                        last_display = display;
                    }
                }
                Err(e) => {
                    log::error!("wakelock receive error: {e:?}");
                    break;
                }
            }
        }
    });
    tx
}

/// The recording of incoming sessions broke off while the rule says every
/// session is recorded: each remote session ends with the reason.
pub fn recording_stopped(reason: &str) {
    for c in crate::server::AUTHED_CONNS
        .lock()
        .unwrap()
        .iter()
        .filter(|c| matches!(c.conn_type, AuthConnType::Remote | AuthConnType::ViewCamera))
    {
        c.sender.send(Data::RecordingStopped(reason.to_owned())).ok();
    }
}

/// The callers who can print: connected, with an app that can, and allowed
/// to by the session's permission, the policy and the setting as they are
/// now. A connection that its controller replaced doesn't count.
#[cfg(all(target_os = "windows", feature = "flutter"))]
pub fn print_callers() -> Vec<remote_printer::callers::Caller> {
    let callers: Vec<_> = {
        let conns = AUTHED_CONNS.lock().unwrap();
        conns
            .iter()
            .filter(|c| c.printer)
            .filter(|c| !conns.iter().any(|n| raii::AuthedConnID::is_newer_session_remote(n, c.conn_id, &c.session_key)))
            .map(|c| c.print_notes.caller(c.conn_id))
            .collect()
    };
    callers
        .into_iter()
        .filter(|caller| {
            let permissions = CONTROL_PERMISSIONS_ARRAY
                .lock()
                .unwrap()
                .iter()
                .find(|(conn, _)| *conn == caller.id)
                .map(|(_, permissions)| permissions.clone());
            Connection::permission(keys::OPTION_ENABLE_REMOTE_PRINTER, &permissions)
        })
        .collect()
}

/// Sends a job to the caller `to`; false when they are gone or may not print
/// any more.
#[cfg(all(target_os = "windows", feature = "flutter"))]
pub fn on_printer_data(to: i32, data: Vec<u8>) -> bool {
    if !print_callers().iter().any(|caller| caller.id == to) {
        return false;
    }
    let conns = AUTHED_CONNS.lock().unwrap();
    let Some(conn) = conns.iter().find(|c| c.conn_id == to) else {
        return false;
    };
    // Before it is sent: the connection counts it off again
    conn.print_notes.wait(data.len());
    conn.sender.send(Data::PrinterData(data)).is_ok()
}

#[cfg(windows)]
pub struct PortableState {
    pub last_uac: bool,
    pub last_foreground_window_elevated: bool,
    pub last_running: Option<bool>,
    pub is_installed: bool,
    /// The failed starts this connection has told about.
    pub failed_starts: u64,
    /// The caller asked for administrator rights and waits for them.
    pub asked_by_peer: bool,
    /// The rights the caller asked for didn't come, and since when it hasn't
    /// been told.
    pub failure_to_tell: Option<Instant>,
}

/// How long the caller's answer waits for Windows' prompt to be gone, which is
/// looked at once a second.
#[cfg(windows)]
const PROMPT_CLOSES_WITHIN: Duration = Duration::from_secs(3);

/// What a caller who asked for administrator rights reads when they didn't
/// come.
#[cfg(windows)]
const ELEVATION_FAILED: &str = "The other computer didn't get administrator rights. Someone there has to choose Yes when Windows asks.";

#[cfg(windows)]
impl Default for PortableState {
    fn default() -> Self {
        Self {
            is_installed: crate::platform::is_installed(),
            last_uac: Default::default(),
            last_foreground_window_elevated: Default::default(),
            last_running: Default::default(),
            failed_starts: portable_client::failed_starts(),
            asked_by_peer: false,
            failure_to_tell: None,
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        crate::onboard::request_gone(self.inner.id());
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        self.release_pressed_modifiers();

        if let Some(s) = self.terminal_generic_service.as_ref() {
            s.join();
        }

        #[cfg(target_os = "windows")]
        if let Some(TerminalUserToken::CurrentLogonUser(token)) = self.terminal_user_token.take() {
            if token.as_raw() != 0 {
                unsafe {
                    hbb_common::allow_err!(CloseHandle(HANDLE(token.as_raw() as _)));
                };
            }
        }
    }
}

extern "C" fn connection_shutdown_hook() {
    // https://stackoverflow.com/questions/35980148/why-does-an-atexit-handler-panic-when-it-accesses-stdout
    // Please make sure there is no print in the call stack
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        *WALLPAPER_REMOVER.lock().unwrap() = None;
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct Retina {
    displays: Vec<DisplayInfo>,
}

#[cfg(target_os = "macos")]
impl Retina {
    #[inline]
    fn set_displays(&mut self, displays: &Vec<DisplayInfo>) {
        self.displays = displays.clone();
    }

    #[inline]
    fn on_mouse_event(&mut self, e: &mut MouseEvent, current: usize) {
        let evt_type = e.mask & crate::input::MOUSE_TYPE_MASK;
        // Delta-based events do not contain absolute coordinates.
        // Avoid applying Retina coordinate scaling to them.
        if evt_type == crate::input::MOUSE_TYPE_WHEEL
            || evt_type == crate::input::MOUSE_TYPE_TRACKPAD
            || evt_type == crate::input::MOUSE_TYPE_MOVE_RELATIVE
        {
            return;
        }
        let Some(d) = self.displays.get(current) else {
            return;
        };
        let s = d.scale;
        if s > 1.0 && e.x >= d.x && e.y >= d.y && e.x < d.x + d.width && e.y < d.y + d.height {
            e.x = d.x + ((e.x - d.x) as f64 / s) as i32;
            e.y = d.y + ((e.y - d.y) as f64 / s) as i32;
        }
    }

    #[inline]
    fn on_cursor_pos(&mut self, pos: &CursorPosition, current: usize) -> Option<Message> {
        let Some(d) = self.displays.get(current) else {
            return None;
        };
        let s = d.scale;
        if s > 1.0
            && pos.x >= d.x
            && pos.y >= d.y
            && (pos.x - d.x) as f64 * s < d.width as f64
            && (pos.y - d.y) as f64 * s < d.height as f64
        {
            let mut pos = pos.clone();
            pos.x = d.x + ((pos.x - d.x) as f64 * s) as i32;
            pos.y = d.y + ((pos.y - d.y) as f64 * s) as i32;
            let mut msg = Message::new();
            msg.set_cursor_position(pos);
            return Some(msg);
        }
        None
    }
}

/// Get control permission state from CONTROL_PERMISSIONS_ARRAY.
/// Returns: Some(false) if any disable, Some(true) if any enable (and no disable), None if not set.
pub fn get_control_permission_state(
    permission: hbb_common::rendezvous_proto::control_permissions::Permission,
    disable_if_has_disabled: bool,
) -> Option<bool> {
    let control_permissions = CONTROL_PERMISSIONS_ARRAY.lock().unwrap();
    let mut has_enable = false;
    let mut has_disable = false;
    for (_, cp) in control_permissions.iter() {
        match crate::get_control_permission(cp.permissions, permission) {
            Some(false) => has_disable = true,
            Some(true) => has_enable = true,
            None => {}
        }
    }
    if disable_if_has_disabled {
        if has_disable {
            Some(false)
        } else if has_enable {
            Some(true)
        } else {
            None
        }
    } else {
        if has_enable {
            Some(true)
        } else if has_disable {
            Some(false)
        } else {
            None
        }
    }
}

pub struct AuthedConn {
    pub conn_id: i32,
    pub conn_type: AuthConnType,
    pub session_key: SessionKey,
    pub sender: mpsc::UnboundedSender<Data>,
    pub printer: bool,
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    pub print_notes: Arc<remote_printer::callers::Notes>,
    /// The permanent password let the session in (`auth:
    /// permanent_password` in its audit line).
    pub by_permanent_password: bool,
}

#[cfg(test)]
pub use raii::ConnectionID;

mod raii {
    // ALIVE_CONNS: all connections, including unauthorized connections
    // AUTHED_CONNS: all authorized connections
    // CONTROL_PERMISSIONS_ARRAY: all non-None control permissions

    use super::*;
    pub struct ConnectionID(i32);

    impl ConnectionID {
        pub fn new(id: i32) -> Self {
            ALIVE_CONNS.lock().unwrap().push(id);
            Self(id)
        }
    }

    impl Drop for ConnectionID {
        fn drop(&mut self) {
            let mut active_conns_lock = ALIVE_CONNS.lock().unwrap();
            active_conns_lock.retain(|&c| c != self.0);
        }
    }

    pub struct AuthedConnID(i32, AuthConnType);

    impl AuthedConnID {
        pub(super) fn is_newer_session_remote(c: &AuthedConn, id: i32, key: &SessionKey) -> bool {
            c.conn_id > id && c.conn_type == AuthConnType::Remote && &c.session_key == key
        }

        /// Whether a newer remote control connection of this session has
        /// taken over from `id`. After a break the controller reconnects while
        /// the connection it left behind runs on until its timeout; locking
        /// for that one would lock the screen somebody works on again.
        pub fn session_reconnected(id: i32, key: &SessionKey) -> bool {
            AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .any(|c| Self::is_newer_session_remote(c, id, key))
        }

        pub fn new(
            conn_id: i32,
            conn_type: AuthConnType,
            session_key: SessionKey,
            sender: mpsc::UnboundedSender<Data>,
            lr: LoginRequest,
            by_permanent_password: bool,
            #[cfg(all(target_os = "windows", feature = "flutter"))] print_notes: Arc<remote_printer::callers::Notes>,
        ) -> Self {
            let printer = conn_type == crate::server::AuthConnType::Remote
                && crate::is_support_remote_print(&lr.version)
                && lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            crate::onboard::request_gone(conn_id);
            AUTHED_CONNS.lock().unwrap().push(AuthedConn {
                conn_id,
                conn_type,
                session_key,
                sender,
                printer,
                #[cfg(all(target_os = "windows", feature = "flutter"))]
                print_notes,
                by_permanent_password,
            });
            Self::check_wake_lock();
            use std::sync::Once;
            static _ONCE: Once = Once::new();
            _ONCE.call_once(|| {
                shutdown_hooks::add_shutdown_hook(connection_shutdown_hook);
            });
            if conn_type == AuthConnType::Remote || conn_type == AuthConnType::ViewCamera {
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .on_connection_open(conn_id);
            }
            Self(conn_id, conn_type)
        }

        fn check_wake_lock() {
            let conn_count = AUTHED_CONNS.lock().unwrap().len();
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            allow_err!(WAKELOCK_SENDER
                .lock()
                .unwrap()
                .send((conn_count, remote_count)));
        }

        pub fn check_wake_lock_on_setting_changed() {
            let current =
                config::Config::get_bool_option(keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS);
            let cached = *WAKELOCK_KEEP_AWAKE_OPTION.lock().unwrap();
            if cached != Some(current) {
                Self::check_wake_lock();
            }
        }

        #[cfg(windows)]
        pub fn non_port_forward_conn_count() -> usize {
            AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type != AuthConnType::PortForward)
                .count()
        }

        pub fn check_remove_session(conn_id: i32, key: SessionKey) {
            let mut lock = SESSIONS.lock().unwrap();
            let contains = lock.contains_key(&key);
            if contains {
                // No two remote connections with the same session key, just for ensure.
                let is_remote = AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|c| c.conn_id == conn_id && c.conn_type == AuthConnType::Remote);
                // If there are 2 connections with the same peer_id and session_id, a remote connection and a file transfer or port forward connection,
                // If any of the connections is closed allowing retry, this will not be called;
                // If the file transfer/port forward connection is closed with no retry, the session should be kept for remote control menu action;
                // If the remote connection is closed with no retry, keep the session is not reasonable in case there is a retry button in the remote side, and ignore network fluctuations.
                let another_remote = AUTHED_CONNS.lock().unwrap().iter().any(|c| {
                    c.conn_id != conn_id
                        && c.session_key == key
                        && c.conn_type == AuthConnType::Remote
                });
                if is_remote || !another_remote {
                    lock.remove(&key);
                    log::info!("remove session");
                } else {
                    // Keep the session if there is another remote connection with same peer_id and session_id.
                    log::info!("skip remove session");
                }
            }
        }

        pub fn update_or_insert_session(
            key: SessionKey,
            password: Option<String>,
            tfa: Option<bool>,
        ) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                if let Some(password) = password {
                    session.random_password = password;
                }
                if let Some(tfa) = tfa {
                    session.tfa = tfa;
                }
            } else {
                lock.insert(
                    key,
                    Session {
                        random_password: password.unwrap_or_default(),
                        tfa: tfa.unwrap_or_default(),
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                    },
                );
            }
        }

        pub fn set_session_2fa(key: SessionKey) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                session.tfa = true;
            } else {
                lock.insert(
                    key,
                    Session {
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                        random_password: "".to_owned(),
                        tfa: true,
                    },
                );
            }
        }

        pub fn conn_type(&self) -> AuthConnType {
            self.1
        }
    }

    impl Drop for AuthedConnID {
        fn drop(&mut self) {
            if self.1 == AuthConnType::Remote || self.1 == AuthConnType::ViewCamera {
                scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Remove(self.0));
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .on_connection_close(self.0);
            }
            // Clear per-connection state to avoid stale behavior if conn ids are reused.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            clear_relative_mouse_active(self.0);
            AUTHED_CONNS.lock().unwrap().retain(|c| c.conn_id != self.0);
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            if remote_count == 0 {
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                {
                    *WALLPAPER_REMOVER.lock().unwrap() = None;
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                display_service::restore_resolutions();
                #[cfg(windows)]
                let _ = virtual_display_manager::reset_all();
                #[cfg(windows)]
                crate::privacy_mode::drain_pending_displays();
                #[cfg(target_os = "linux")]
                scrap::wayland::pipewire::try_close_session();
            }
            Self::check_wake_lock();
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                use crate::whiteboard;
                whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(self.0));
            }
        }
    }

    pub struct ControlPermissionsID {
        id: i32,
        control_permissions: Option<ControlPermissions>,
    }

    impl Drop for ControlPermissionsID {
        fn drop(&mut self) {
            if self.control_permissions.is_some() {
                let mut lock = CONTROL_PERMISSIONS_ARRAY.lock().unwrap();
                lock.retain(|(conn_id, _)| *conn_id != self.id);
            }
        }
    }
    impl ControlPermissionsID {
        pub fn new(id: i32, control_permissions: &Option<ControlPermissions>) -> Self {
            if let Some(s) = control_permissions {
                CONTROL_PERMISSIONS_ARRAY
                    .lock()
                    .unwrap()
                    .push((id, s.clone()));
            }
            Self {
                id,
                control_permissions: control_permissions.clone(),
            }
        }
    }
}

// An empty whitelist allows everyone.
//
// A peer connecting across servers reports `<its id>@<its own server>` (see
// `create_login_msg`), so the bare id is matched as well. That suffix is self-asserted and
// unsigned, so matching only the full form would reject the honest cross-server peer while
// an attacker just reports the bare id: it can produce false rejects but no true ones.
fn id_whitelist_allows(id_whitelist: &[String], my_id: &str) -> bool {
    if id_whitelist.is_empty() {
        return true;
    }
    let bare_id = my_id.split('@').next().unwrap_or(my_id);
    id_whitelist
        .iter()
        .any(|x| wildcard_match(x, my_id) || wildcard_match(x, bare_id))
}

/// The ID in an entry of the allowed IDs, without the server it can name.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn id_of_rule(entry: &str) -> &str {
    entry.split('@').next().unwrap_or(entry)
}

/// Whether an entry of the allowed IDs is an ID, or a pattern of one: with a
/// character in place of each wildcard it is an ID ([`is_id_to_connect_to`]).
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn is_id_rule(entry: &str) -> bool {
    is_id_to_connect_to(&id_of_rule(entry).replace(['*', '?'], "0"))
}

/// Whether an entry of the allowed IDs lets everybody in: its ID has nothing but
/// wildcards.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn is_id_rule_for_everybody(entry: &str) -> bool {
    let id = id_of_rule(entry);
    !id.is_empty() && id.chars().all(|c| matches!(c, '*' | '?'))
}

// Drop `keys` whose last failure (`.0`, in minutes) is at least `window` old. A backwards
// clock gives a negative age and keeps the entry, so it never widens access.
fn decay_stale_failures(
    failures: &mut HashMap<String, (i32, i32, i32)>,
    keys: &[String],
    now: i32,
    window: i32,
) {
    for key in keys {
        if failures
            .get(key)
            .is_some_and(|v| now.saturating_sub(v.0) >= window)
        {
            failures.remove(key);
        }
    }
}

// Unconditionally forget `keys`, unlike `update_failure`'s remove path which requires the
// per-address entry to exist.
fn clear_failures(failures: &mut HashMap<String, (i32, i32, i32)>, keys: &[String]) {
    for key in keys {
        failures.remove(key);
    }
}

// Simple glob matching for the ID whitelist: '*' matches any sequence of characters
// (including the empty one), '?' matches exactly one character. Case-insensitive.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_lowercase().chars().collect();
    let t: Vec<char> = text.trim().to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi + 1, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// What the caller hears when a login by the permanent password is refused
/// because the server switched unattended access off (#1017). The caller's
/// app translates it (a key in src/lang).
const PERMANENT_PASSWORD_REFUSED: &str = "This computer takes no permanent password: its IT switched unattended access off. Use the one-time password, or connect without a password and wait for the person at the computer to accept.";

/// What a caller hears for a password that let nobody in: the server's
/// refusal when it closes a permanent password this computer would take
/// (`permanent_tried`), else "wrong password" as before. It is the same
/// for a right and a wrong permanent password, which is never compared
/// then.
fn wrong_password_answer(refused: bool, permanent_tried: bool) -> &'static str {
    if refused && permanent_tried {
        PERMANENT_PASSWORD_REFUSED
    } else {
        crate::client::LOGIN_MSG_PASSWORD_WRONG
    }
}

/// Whether the server's last sealed decision switched unattended access off
/// for this computer (onboard/unattended_off.rs).
fn permanent_password_refused() -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return crate::onboard::permanent_password_refused();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return false;
}

/// Whether a login may try the permanent password: this computer's
/// settings or the logon screen fallback take it, and the server's decision
/// doesn't refuse it.
fn permanent_password_allowed(logon_fallback: bool) -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return crate::onboard::unattended_off::permanent_allowed(
        permanent_password_refused(),
        password::permanent_enabled(),
        logon_fallback,
    );
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return password::permanent_enabled() || logon_fallback;
}

/// Whether the logon screen fallback (`allow-logon-screen-password`) may take
/// a permanent password: never on the Companion, and never while the
/// server's decision refuses the permanent password (#1017).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn logon_fallback_allowed(option_on: bool, on_logon_screen: bool) -> bool {
    crate::onboard::logon_screen_password_allowed(option_on, on_logon_screen) && !permanent_password_refused()
}

/// Whether some password can let a caller in now
/// (password_security::has_valid_password without a refused permanent one).
fn has_valid_password() -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return crate::onboard::unattended_off::has_valid_password(
        permanent_password_refused(),
        password::temporary_enabled() && !password::temporary_password().is_empty(),
        password::permanent_enabled(),
        Config::has_permanent_password(),
    );
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return password::has_valid_password();
}

/// Registers a login that passed its checks, then asks once more whether it is
/// refused. The server's decision about unattended access may have arrived
/// while the login waited for its terminal, tunnel or recording check:
/// registered, a later decision ends it (the heartbeat's sweep sees it), and an
/// earlier one is seen here (#1040). None for a refused login, whose
/// registration is gone again.
fn register_login<T>(register: impl FnOnce() -> T, refused: impl FnOnce() -> bool) -> Option<T> {
    let registered = register();
    (!refused()).then_some(registered)
}

/// Whether a login about to be let in by the permanent password is refused
/// now, because the server's decision arrived while it waited.
fn permanent_refused_at_authorization(primary: ConnAuditPrimaryAuth) -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return crate::onboard::unattended_off::refused_at_authorization(
        primary == ConnAuditPrimaryAuth::PermanentPassword,
        permanent_password_refused(),
    );
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return {
        let _ = primary;
        false
    };
}

/// Whether the server's "unattended access off" ends a session that got in
/// this way: only the permanent password; the one-time password, the
/// person's Accept and switching sides stay (#1040).
fn ends_when_unattended_off(primary: ConnAuditPrimaryAuth) -> bool {
    primary == ConnAuditPrimaryAuth::PermanentPassword
}

/// What a tunnel needs from its connection.
struct Tunnel<'a> {
    stream: &'a mut super::Stream,
    socket: &'a mut Option<Framed<TcpStream, BytesCodec>>,
    timer: &'a mut crate::RustDeskInterval,
    authorized: bool,
    /// The caller does frames, and heard that this side does (tunnel_frames.rs)
    frames: bool,
    id: i32,
    /// The way in recorded when the session was admitted (#1040)
    admitted_by_permanent_password: bool,
}

/// Why this side ends a tunnel.
struct TunnelEnd {
    /// The reason the connection closes with (device_audit end_reason_of).
    reason: String,
    /// What the caller hears, when this side ends the tunnel on purpose.
    told: Option<&'static str>,
}

impl TunnelEnd {
    fn told(reason: &str, told: &'static str) -> Self {
        Self { reason: reason.to_owned(), told: Some(told) }
    }

    /// The caller only sees the tunnel drop, and may try again.
    fn dropped(reason: impl ToString) -> Self {
        Self { reason: reason.to_string(), told: None }
    }
}

/// The hand-over of a TCP or RDP tunnel to forwarding and the forwarding
/// itself: only an authorized login gets its target socket (a refused one's
/// is dropped here), and the connection's own receiver of session ends goes
/// on into it. A caller that does frames hears why this side ended the
/// tunnel (#1141). `refused_now` reads the server's decision after lost
/// messages.
async fn run_tunnel(
    t: Tunnel<'_>,
    rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
    hbbs_rx: &mut broadcast::Receiver<(Vec<i32>, crate::hbbs_http::sync::EndWhy)>,
    refused_now: impl Fn() -> bool,
) -> ResultType<()> {
    // Only an authorized login forwards: a login refused after its
    // target socket opened drops the socket here (#1040)
    let Some(forward) = socket_for_raw_mode(t.authorized, t.socket) else {
        return Ok(());
    };
    log::info!("Running port forwarding loop");
    let stream = crate::tunnel_frames::TunnelStream::new(t.stream, t.frames);
    let end = forward_until_end(
        &stream,
        forward,
        t.timer,
        (t.id, t.admitted_by_permanent_password),
        rx_from_cm,
        hbbs_rx,
        refused_now,
    )
    .await;
    // The target is closed by now, the caller gets the reason
    if let Some(told) = end.told {
        stream.end(told).await;
    }
    bail!(end.reason)
}

/// Waits for what ends a tunnel from this side: the person, the server, or
/// what `check` finds, which it looks at with every tick of `timer`.
async fn end_by_this_side(
    timer: &mut crate::RustDeskInterval,
    (id, by_permanent_password): (i32, bool),
    rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
    hbbs_rx: &mut broadcast::Receiver<(Vec<i32>, crate::hbbs_http::sync::EndWhy)>,
    refused_now: impl Fn() -> bool,
    check: impl Fn() -> Option<TunnelEnd>,
) -> TunnelEnd {
    let mut hbbs_open = true;
    loop {
        tokio::select! {
            Some(data) = rx_from_cm.recv() => {
                match data {
                    ipc::Data::Close => {
                        return TunnelEnd::told("connection manager", "Closed manually by the peer");
                    }
                    // Same end as above: a tunnel must not outlive the window either.
                    // The caller isn't told, as in a session: it may try again.
                    #[cfg(target_os = "linux")]
                    ipc::Data::CmWindowClosed => {
                        return TunnelEnd::dropped("connection manager window closed");
                    }
                    ipc::Data::CmErr(e) => {
                        log::error!("Connection manager error: {e}");
                        return TunnelEnd::dropped(e);
                    }
                    _ => {}
                }
            }
            _ = timer.tick() => {
                if let Some(end) = check() {
                    return end;
                }
            }
            received = hbbs_rx.recv(), if hbbs_open => {
                if matches!(received, Err(broadcast::error::RecvError::Closed)) {
                    hbbs_open = false;
                }
                if let Some(why) = end_after_receive(received, id, by_permanent_password, refused_now()) {
                    // todo: check reconnect
                    let (told, reason) = end_texts(why);
                    return TunnelEnd::told(reason, told);
                }
            }
        }
    }
}

/// What a tunnel that carries its connections in one session needs.
struct SharedTunnel<'a> {
    stream: &'a mut super::Stream,
    mux: super::port_forward_mux::PortForwardMux,
    queue: crate::port_forward_mux::FrameQueue,
    timer: &'a mut crate::RustDeskInterval,
    /// Its ID and whether the permanent password let it in (#1040)
    session: (i32, bool),
    /// How many connections it carried, for the audit
    connections: &'a mut Option<u64>,
}

/// Runs a tunnel that carries its connections in one session, until either
/// side ends it.
///
/// The login's checks hold for every connection, not only for the first:
/// with each new one `refusal` looks whether the caller would still be let
/// in, and the session ends with the reason when it wouldn't. A session the
/// permanent password let in ends when `password_changed`.
async fn run_shared_tunnel(
    t: SharedTunnel<'_>,
    rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
    hbbs_rx: &mut broadcast::Receiver<(Vec<i32>, crate::hbbs_http::sync::EndWhy)>,
    refused_now: impl Fn() -> bool,
    password_changed: impl Fn() -> bool,
    refusal: impl Fn() -> Option<&'static str>,
) -> ResultType<()> {
    use hbb_common::duplex::Duplex;
    log::info!("Running a tunnel that carries its connections in one session");
    crate::port_forward_mux::cap_packet_size(t.stream);
    let stream = Duplex::new(t.stream);
    let mux = std::sync::Mutex::new(t.mux);
    let mut queue = t.queue;
    let changed = || password_changed()
        .then(|| TunnelEnd::told("the permanent password changed", crate::client::PASSWORD_CHANGED_ENDED));
    // Why no further connection may be opened
    let refused = || {
        if t.session.1 && refused_now() {
            let (told, reason) = end_texts(crate::hbbs_http::sync::EndWhy::UnattendedOff);
            return Some(TunnelEnd::told(reason, told));
        }
        changed().or_else(|| refusal().map(|told| TunnelEnd::told(told, told)))
    };
    let receive = async {
        loop {
            // The caller answers a TestDelay every second
            let bytes = match timeout(SEC30.as_millis() as u64, stream.next()).await {
                Ok(Some(Ok(bytes))) => bytes,
                Ok(Some(Err(err))) => return TunnelEnd::dropped(err),
                Ok(None) => return TunnelEnd::dropped("Stream reset by the peer"),
                Err(_) => return TunnelEnd::dropped("Timeout"),
            };
            let Ok(msg) = Message::parse_from_bytes(&bytes) else { continue };
            let Some(message::Union::PortForwardChannel(frame)) = msg.union else { continue };
            if matches!(frame.union, Some(port_forward_channel::Union::Open(_))) {
                if let Some(end) = refused() {
                    return end;
                }
            }
            mux.lock().unwrap().handle(frame);
        }
    };
    let ask_whether_alive = async {
        let mut every = time::interval(TEST_DELAY_TIMEOUT);
        loop {
            every.tick().await;
            let mut msg = Message::new();
            msg.set_test_delay(TestDelay::default());
            mux.lock().unwrap().send(msg);
        }
    };
    let ended = end_by_this_side(t.timer, t.session, rx_from_cm, hbbs_rx, &refused_now, || {
        if mux.lock().unwrap().idle_for() >= H1 {
            return Some(TunnelEnd::told("Timeout", "Connection failed due to inactivity"));
        }
        changed()
    });
    let end: TunnelEnd = tokio::select! {
        end = ended => end,
        err = queue.send_all(&stream) => TunnelEnd::dropped(err),
        end = receive => end,
        _ = ask_whether_alive => TunnelEnd::dropped("no timer"),
    };
    {
        // The targets are closed at once, the caller gets the reason
        let mut mux = mux.lock().unwrap();
        mux.close_all();
        *t.connections = Some(mux.connections());
    }
    if let Some(told) = end.told {
        let mut misc = Misc::new();
        misc.set_close_reason(told.to_owned());
        let mut msg = Message::new();
        msg.set_misc(misc);
        // As in tunnel_frames.rs: a caller whose network hangs takes nothing
        let told: Result<ResultType<()>, _> = timeout(3_000, async {
            stream.send_raw(msg.write_to_bytes()?).await?;
            while let Some(Ok(_)) = stream.next().await {}
            Ok(())
        })
        .await;
        if let Ok(Err(err)) = told {
            log::debug!("The tunnel's caller didn't get the reason it ended: {err}");
        }
    }
    bail!(end.reason)
}

/// Forwards between the caller and the target until one of them closes or
/// this side ends the tunnel. `session` is its ID and whether the
/// permanent password let it in.
async fn forward_until_end(
    stream: &crate::tunnel_frames::TunnelStream<'_>,
    forward: Framed<TcpStream, BytesCodec>,
    timer: &mut crate::RustDeskInterval,
    (id, by_permanent_password): (i32, bool),
    rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
    hbbs_rx: &mut broadcast::Receiver<(Vec<i32>, crate::hbbs_http::sync::EndWhy)>,
    refused_now: impl Fn() -> bool,
) -> TunnelEnd {
    use crate::tunnel_frames::Received;
    let last_data = std::sync::Mutex::new(Instant::now());
    let had_data = || *last_data.lock().unwrap() = Instant::now();
    let (mut to_target, mut from_target) = forward.split();
    let send = async {
        loop {
            let sent = match from_target.next().await {
                Some(Ok(bytes)) => stream.send(bytes).await,
                Some(Err(err)) => return TunnelEnd::dropped(err),
                None => return TunnelEnd::dropped("Forward reset by the peer"),
            };
            had_data();
            if let Err(err) = sent {
                return TunnelEnd::dropped(err);
            }
        }
    };
    let receive = async {
        loop {
            let bytes = match stream.next().await {
                Some(Ok(Received::Data(bytes))) => bytes,
                // Only this side ends a tunnel with a reason
                Some(Ok(Received::Ended(_))) => continue,
                Some(Err(err)) => return TunnelEnd::dropped(err),
                None => return TunnelEnd::dropped("Stream reset by the peer"),
            };
            had_data();
            match timeout(SEND_TIMEOUT_OTHER, to_target.send(bytes)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return TunnelEnd::dropped(err),
                Err(err) => return TunnelEnd::dropped(err),
            }
        }
    };
    let ended = end_by_this_side(
        timer,
        (id, by_permanent_password),
        rx_from_cm,
        hbbs_rx,
        refused_now,
        || {
            let idle = last_data.lock().unwrap().elapsed() >= H1;
            idle.then(|| TunnelEnd::told("Timeout", "Connection failed due to inactivity"))
        },
    );
    tokio::select! {
        end = ended => end,
        end = send => end,
        end = receive => end,
    }
}

/// The tunnel's target socket for raw forwarding: only for an authorized
/// login; otherwise it is taken and dropped, which closes it.
fn socket_for_raw_mode<S>(authorized: bool, socket: &mut Option<S>) -> Option<S> {
    let socket = socket.take();
    if authorized {
        socket
    } else {
        None
    }
}

/// Whether the session `id` ends after a receive on the device's channel of
/// session ends, and why: a message that names it; or, when messages were
/// lost because the session fell behind (`Lagged`), the server's decision
/// when the permanent password let it in and is refused now (#1040).
fn end_after_receive(
    received: Result<(Vec<i32>, crate::hbbs_http::sync::EndWhy), broadcast::error::RecvError>,
    id: i32,
    by_permanent_password: bool,
    refused_now: bool,
) -> Option<crate::hbbs_http::sync::EndWhy> {
    match received {
        Ok((conns, why)) => conns.contains(&id).then_some(why),
        Err(broadcast::error::RecvError::Lagged(_)) => {
            (by_permanent_password && refused_now).then_some(crate::hbbs_http::sync::EndWhy::UnattendedOff)
        }
        Err(broadcast::error::RecvError::Closed) => None,
    }
}

/// Whether the session `id` was admitted by the permanent password, as
/// recorded when it was let in: the same record the heartbeat's sweep
/// reads, so a later change of the session's way in (a late Accept) can't
/// make it stay (#1040). False for a session not admitted (yet).
fn admitted_by_permanent_password(id: i32) -> bool {
    AUTHED_CONNS
        .lock()
        .map(|conns| conns.iter().any(|c| c.conn_id == id && c.by_permanent_password))
        .unwrap_or(false)
}

/// The open sessions, each with whether the permanent password let it in.
pub fn sessions_by_permanent_password() -> Vec<(i32, bool)> {
    AUTHED_CONNS
        .lock()
        .map(|conns| conns.iter().map(|c| (c.conn_id, c.by_permanent_password)).collect())
        .unwrap_or_default()
}

/// What the caller of a session the device ends for `why` hears, and the
/// reason its connection closes with (device_audit end_reason_of).
fn end_texts(why: crate::hbbs_http::sync::EndWhy) -> (&'static str, &'static str) {
    match why {
        crate::hbbs_http::sync::EndWhy::Server => ("Closed manually by web console", "web console"),
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        crate::hbbs_http::sync::EndWhy::UnattendedOff => (
            crate::onboard::unattended_off::ENDED_TEXT,
            crate::onboard::unattended_off::CLOSE_REASON,
        ),
        #[cfg(any(target_os = "android", target_os = "ios"))]
        crate::hbbs_http::sync::EndWhy::UnattendedOff => ("Closed manually by web console", "web console"),
    }
}

/// Why a login that is about to be let in is refused now: a login that
/// waited for a second factor or for the person's click while the device's
/// IT blocked new sessions isn't let in either.
fn refusal_at_authorization() -> Option<&'static str> {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if crate::response::sessions_blocked() {
        return Some(crate::response::BLOCKED_TEXT);
    }
    #[cfg(any(target_os = "linux", windows))]
    if crate::updater::headless::sessions_held() {
        return Some(crate::updater::headless::UPDATING_TEXT);
    }
    None
}

/// Data protection (#1464): what the Send handler does with an outgoing file,
/// decided in one place so the test drives the same gate the connection runs.
/// `Block` carries the message the caller is shown; the handler turns it into an
/// `fs` error that stops the job before a byte is read. `Log` and `Allow` let
/// the send proceed; a log has already been queued.
#[derive(Debug, PartialEq, Eq)]
enum FileSendGate {
    Allow,
    Log(crate::dataprotection::Hit),
    Block(&'static str, crate::dataprotection::Hit),
}

/// Runs the SendFile gate for one outgoing file and returns the policy it hit.
/// It does not queue the event: the caller sums a whole transfer (a file or a
/// folder's files) with a [`Tally`] and reports one event (#1464). Reads the
/// kept policy first so the rules hold offline and before this run's first
/// fetch. The session's file-transfer permission is not an input: a session
/// without it never reaches this (the login refuses the transfer), so a missing
/// permission is never reported as a data protection block.
fn file_send_gate(path: &str) -> FileSendGate {
    file_transfer_gate(
        crate::dataprotection::GateSite::SendFile,
        path,
        crate::dataprotection::Direction::Outgoing,
    )
}

/// The ReceiveFile gate: one incoming file (an upload to this computer), judged
/// by its final name the Incoming way. A block stops that file being written.
fn file_receive_gate(path: &str) -> FileSendGate {
    file_transfer_gate(
        crate::dataprotection::GateSite::ReceiveFile,
        path,
        crate::dataprotection::Direction::Incoming,
    )
}

/// The one gate every file-start on this (controlled) side calls, for a named
/// file going one way. It queues the (nameless) event for a block or a log and
/// reads the kept policy first so the rules hold offline and before this run's
/// first fetch. The session's file-transfer permission is not an input: a
/// session without it never reaches this (the login refuses the transfer), so a
/// missing permission is never reported as a data protection block.
fn file_transfer_gate(
    site: crate::dataprotection::GateSite,
    path: &str,
    dir: crate::dataprotection::Direction,
) -> FileSendGate {
    // The caller loads the kept policies once per transfer (load_kept_for_gate),
    // so this per-file gate does not re-read and re-parse them for every file of
    // a folder (#1464).
    match crate::dataprotection::gate_hit(site, path, dir) {
        Some(hit) => match hit.action {
            // A full English sentence the viewer localises (desktop from its
            // lang files, the browser viewer from web-ui); #1464.
            crate::dataprotection::decision::Action::Block => {
                FileSendGate::Block(crate::dataprotection::BLOCKED_MESSAGE, hit)
            }
            crate::dataprotection::decision::Action::Log => FileSendGate::Log(hit),
            crate::dataprotection::decision::Action::Allow => FileSendGate::Allow,
        },
        None => FileSendGate::Allow,
    }
}

/// The Rename gate: a rename through NeoDesk to or from a blocked ending counts
/// as a transfer, judged both ways (it has no direction). A rename is one file,
/// so it queues its own one event here; a block stops the rename.
fn file_rename_gate(old_path: &str, new_path: &str) -> FileSendGate {
    crate::hbbs_http::data_protection::load_kept();
    let Some(hit) = crate::dataprotection::gate_rename_hit(old_path, new_path) else {
        return FileSendGate::Allow;
    };
    let show_name = hit.show_names;
    let name = new_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(new_path)
        .to_string();
    let details = |event: &str, action: &str| {
        let mut d = json!({ "count": 1 });
        if show_name {
            d["files"] = json!([name]);
        }
        crate::hbbs_http::data_protection::queue_file_event(
            event,
            action,
            hit.policy_id,
            &hit.policy_name,
            d,
        );
    };
    match hit.action {
        crate::dataprotection::decision::Action::Block => {
            details("file_rename_blocked", "block");
            FileSendGate::Block(crate::dataprotection::BLOCKED_MESSAGE, hit)
        }
        crate::dataprotection::decision::Action::Log => {
            details("file_rename_logged", "log");
            FileSendGate::Log(hit)
        }
        crate::dataprotection::decision::Action::Allow => FileSendGate::Allow,
    }
}

#[cfg(test)]
mod test {
    #[allow(unused)]
    use super::*;

    /// Data protection (#1464): the Send handler's gate, driven through
    /// `file_send_gate` (the same function the connection runs). A blocked
    /// ending stops the send before a read job starts and queues a nameless
    /// event; an allowed ending proceeds; the session's own file-transfer
    /// permission, when off, blocks everything (the stricter wins). The event
    /// never carries the file name.
    /// The gate tests write the one process-wide kept copy, so they run one at
    /// a time.
    static GATE_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn the_send_gate_blocks_a_blocked_ending_and_logs_without_a_name() {
        let _g = GATE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        use crate::dataprotection::{forget, parse, set_file_policies};
        // A real GET /api/nd/dlp-policies answer: block .exe/.bat going out.
        let answer = serde_json::json!([{
            "policy_type": "file_transfer",
            "action": "block",
            "scope": "",
            "rules": [
                {"key": "file_ext", "value": ".exe,.bat"},
                {"key": "direction", "value": "outgoing"}
            ]
        }]);
        // The gate re-reads the kept copy each send (load_kept), so write it;
        // set_file_policies alone would be wiped by load_kept finding no file.
        set_file_policies(parse(&answer).expect("a policy list").file_policies);
        crate::dataprotection::write_kept(answer.to_string().as_bytes()).unwrap();
        let _queue = crate::hbbs_http::data_protection::queue_for_test();

        // A blocked ending: blocked, so the read job is never created.
        assert!(matches!(
            file_send_gate("/home/u/payroll.exe"),
            FileSendGate::Block(_, _)
        ));
        // The final name is judged: a ".download" part-file is seen as the
        // name underneath it, so an in-progress .exe is still blocked.
        assert!(matches!(
            file_send_gate("/home/u/payroll.exe.download"),
            FileSendGate::Block(_, _)
        ));
        // An allowed ending goes through.
        assert_eq!(file_send_gate("/home/u/report.pdf"), FileSendGate::Allow);

        // The gate names the policy but queues nothing itself: the caller sums a
        // transfer and reports one event. Build it from the hit — it carries the
        // action and a count, and no file name (this policy doesn't show them).
        let _ = crate::hbbs_http::data_protection::take_queued_for_test();
        let FileSendGate::Block(_, hit) = file_send_gate("/home/u/payroll.exe") else {
            panic!("a blocked ending should return Block");
        };
        let mut tally = crate::hbbs_http::data_protection::Tally::default();
        tally.add(hit, "/home/u/payroll.exe");
        tally.report("outgoing");
        let events = crate::hbbs_http::data_protection::take_queued_for_test();
        assert!(
            events.iter().any(|e| e["action"] == "block"
                && e["event_source"] == "file"
                && e["details"]["count"] == 1),
            "one block event with a count was reported: {events:?}"
        );
        let blob = serde_json::to_string(&events).unwrap();
        for leak in ["payroll", "report", ".exe", ".pdf"] {
            assert!(!blob.contains(leak), "the event leaked the file name: {blob}");
        }
        let _ = std::fs::remove_file(crate::dataprotection::kept_path());
        forget();
    }

    /// Data protection (#1464): the ReceiveFile and Rename gates on the
    /// controlled side, driven through the same functions the handlers run. A
    /// blocked ending coming in is blocked (its write blocks are then dropped);
    /// a rename to or from a blocked ending is blocked; allowed ones proceed;
    /// and neither event carries the file name. A policy with no direction
    /// covers both ways, so it catches an incoming file.
    #[test]
    fn the_receive_and_rename_gates_block_a_blocked_ending_without_a_name() {
        let _g = GATE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        use crate::dataprotection::{forget, parse, set_file_policies};
        // Block .exe either way (no direction rule), so it covers incoming too.
        let answer = serde_json::json!([{
            "policy_type": "file_transfer",
            "action": "block",
            "scope": "",
            "rules": [{"key": "file_ext", "value": ".exe"}]
        }]);
        set_file_policies(parse(&answer).expect("a policy list").file_policies);
        crate::dataprotection::write_kept(answer.to_string().as_bytes()).unwrap();
        let _queue = crate::hbbs_http::data_protection::queue_for_test();

        // An incoming .exe is blocked; its folder-mate .pdf still comes through.
        assert!(matches!(
            file_receive_gate("/upload/setup.exe"),
            FileSendGate::Block(_, _)
        ));
        assert_eq!(file_receive_gate("/upload/notes.pdf"), FileSendGate::Allow);
        // A rename to a blocked ending, or away from one, is blocked; a rename
        // between allowed endings goes through.
        assert!(matches!(
            file_rename_gate("/home/u/notes.pdf", "notes.exe"),
            FileSendGate::Block(_, _)
        ));
        assert!(matches!(
            file_rename_gate("/home/u/payroll.exe", "payroll.txt"),
            FileSendGate::Block(_, _)
        ));
        assert_eq!(
            file_rename_gate("/home/u/a.txt", "b.txt"),
            FileSendGate::Allow
        );

        // The events carry the action and no file name.
        let events = crate::hbbs_http::data_protection::take_queued_for_test();
        assert!(
            events.iter().any(|e| e["action"] == "block" && e["event_source"] == "file"),
            "a block was reported: {events:?}"
        );
        let blob = serde_json::to_string(&events).unwrap();
        for leak in ["setup", "notes", "payroll", ".exe", ".pdf", ".txt"] {
            assert!(!blob.contains(leak), "the event leaked the file name: {blob}");
        }
        let _ = std::fs::remove_file(crate::dataprotection::kept_path());
        forget();
    }

    #[test]
    fn offers_a_trust_only_when_on_and_not_at_the_login_window() {
        // Turned on: offered on a desktop, never at the login window, where
        // no person is there to decide (neo-stk/neodesk#1298).
        assert!(Connection::offers_trusted_device_when(true, false));
        assert!(
            !Connection::offers_trusted_device_when(true, true),
            "no trust is offered at the login window"
        );
        // Turned off: never offered.
        assert!(!Connection::offers_trusted_device_when(false, false));
        assert!(!Connection::offers_trusted_device_when(false, true));
    }

    #[test]
    fn a_callers_id_can_only_be_an_id() {
        for id in ["123456789", "anna-pc_2", "123456789@desk.example.com:21116", "123456789@[2001:db8::1]:21116"] {
            assert!(is_id_to_connect_to(id), "{id}");
        }
        for id in ["", "--install", "1 --x", "1\"2", "1?key=a", "1/r", "1@", "1@a/b", "1@a b", &"1".repeat(65)] {
            assert!(!is_id_to_connect_to(id), "{id}");
        }
    }

    #[test]
    fn at_the_sign_in_screen_only_the_screen_and_a_tunnel_are_left() {
        use login_request::Union as Kind;
        assert!(login_needs_person(Some(&Kind::FileTransfer(Default::default()))));
        assert!(login_needs_person(Some(&Kind::Terminal(Default::default()))));
        assert!(!login_needs_person(None));
        assert!(!login_needs_person(Some(&Kind::PortForward(Default::default()))));

        let needs = |union: message::Union| {
            let mut msg = Message::new();
            msg.union = Some(union);
            message_needs_person(&msg)
        };
        let misc = |union: misc::Union| {
            let mut misc = Misc::new();
            misc.union = Some(union);
            message::Union::Misc(misc)
        };
        assert!(needs(message::Union::FileAction(Default::default())));
        assert!(needs(message::Union::Cliprdr(Default::default())));
        assert!(needs(message::Union::TerminalAction(Default::default())));
        assert!(needs(misc(misc::Union::SwitchSidesRequest(Default::default()))));
        assert!(!needs(message::Union::MouseEvent(Default::default())));
        assert!(!needs(message::Union::KeyEvent(Default::default())));
        assert!(!needs(message::Union::Clipboard(Default::default())));
        assert!(!needs(misc(misc::Union::RestartRemoteDevice(true))));
    }

    /// A trusted-device key is kept only over an encrypted session and only
    /// when it is a real 32-byte key, so a changed unencrypted login can't
    /// register one (neodeskapp/neodesk#1298).
    #[test]
    fn a_trust_key_is_kept_only_over_an_encrypted_session() {
        let key = vec![7u8; crate::trusted_device::PUBLIC_KEY_LEN];
        assert!(keeps_trusted_key(true, &key));
        assert!(!keeps_trusted_key(false, &key), "an unencrypted connection");
        assert!(!keeps_trusted_key(true, &key[..key.len() - 1]), "a short key");
        assert!(!keeps_trusted_key(true, &[7u8; 33]), "a long key");
        assert!(!keeps_trusted_key(true, &[]), "an empty key");
    }

    #[test]
    fn a_refused_block_says_needs_admin_only_when_no_admin() {
        // No administrator rights: a whole sentence the viewer shows as-is,
        // even an old one that doesn't know the key.
        assert_eq!(
            block_on_refused_details("Error: Access is denied.".to_owned(), false),
            BLOCK_INPUT_NEEDS_ADMIN,
        );
        // Has administrator rights but still failed: keep the raw OS error,
        // the cause is something else.
        assert_eq!(
            block_on_refused_details("Error: Access is denied.".to_owned(), true),
            "Error: Access is denied.",
        );
    }

    #[test]
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn the_55_rule_hides_a_control_only_when_it_was_on_and_now_refused() {
        // Was on, the rule refuses it: tell the caller permission=false.
        assert!(guard_hides(true, false));
        // Was on and still allowed, or already off: nothing to tell.
        assert!(!guard_hides(true, true));
        assert!(!guard_hides(false, false));
        assert!(!guard_hides(false, true));
    }

    #[test]
    fn a_callers_sound_plays_only_during_an_accepted_call() {
        assert!(plays_callers_sound(false, true));
        assert!(!plays_callers_sound(false, false), "nobody accepted a call");
        assert!(!plays_callers_sound(true, true), "sound is off for this session");
    }

    #[test]
    fn a_display_that_is_not_there_is_unknown() {
        assert!(is_known_display(0, 1));
        assert!(is_known_display(1, 2));
        for display in [-1, 1, i32::MIN, i32::MAX] {
            assert!(!is_known_display(display, 1), "{display}");
        }
        assert!(!is_known_display(0, 0));
    }

    /// neodeskapp/neodesk#1017: the server's decision closes the permanent
    /// password at each place the login reads it, and leaves the one-time
    /// password and the person's Allow alone.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_servers_refusal_closes_the_permanent_password_where_a_login_reads_it() {
        let _off = crate::onboard::test_refused(true);
        assert!(permanent_password_refused());
        assert!(!permanent_password_allowed(false), "the permanent password");
        assert!(!permanent_password_allowed(true), "the logon screen fallback");
        assert!(!logon_fallback_allowed(true, true), "the logon screen fallback is off");
        assert!(permanent_refused_at_authorization(ConnAuditPrimaryAuth::PermanentPassword),
            "a login that waited for its second factor");
        assert!(!permanent_refused_at_authorization(ConnAuditPrimaryAuth::TemporaryPassword));
        assert!(!permanent_refused_at_authorization(ConnAuditPrimaryAuth::Click));
        // The caller hears the refusal, for a right and a wrong one alike
        assert_eq!(wrong_password_answer(true, true), PERMANENT_PASSWORD_REFUSED);
        assert_eq!(wrong_password_answer(true, false), crate::client::LOGIN_MSG_PASSWORD_WRONG,
            "a computer that takes the one-time password only");
        drop(_off);
        let _on = crate::onboard::test_refused(false);
        assert!(!permanent_password_refused());
        assert_eq!(permanent_password_allowed(true), true, "the logon screen fallback as before");
        assert_eq!(logon_fallback_allowed(true, true), !crate::onboard::is_companion_package());
        assert!(!permanent_refused_at_authorization(ConnAuditPrimaryAuth::PermanentPassword));
        assert_eq!(wrong_password_answer(false, true), crate::client::LOGIN_MSG_PASSWORD_WRONG);
    }

    /// A connection's client side and a tunnel target, over loopback: the
    /// connection's stream, the target socket the login opened, the target
    /// end and the client end.
    async fn tunnel_ends() -> (super::Stream, Option<Framed<TcpStream, BytesCodec>>, TcpStream, TcpStream) {
        let clients = hbb_common::tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let targets = hbb_common::tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(clients.local_addr().unwrap()).await.unwrap();
        let (served, addr) = clients.accept().await.unwrap();
        let socket = TcpStream::connect(targets.local_addr().unwrap()).await.unwrap();
        let (target, _) = targets.accept().await.unwrap();
        let stream = super::Stream::Tcp(hbb_common::tcp::FramedStream::from(served, addr));
        (stream, Some(Framed::new(socket, BytesCodec::new())), target, client)
    }

    /// neodeskapp/neodesk#1040: the real hand-over of a tunnel. A login the
    /// second check refused never forwards: its target sees the close at
    /// once. An authorized one forwards until the server's end reaches it
    /// through the connection's own receiver.
    #[tokio::test]
    async fn a_tunnel_forwards_only_for_an_authorized_login_until_its_end() {
        use crate::hbbs_http::sync::EndWhy;
        use hbb_common::tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (tx, mut rx) = broadcast::channel::<(Vec<i32>, EndWhy)>(16);
        let (_cm_tx, mut cm_rx) = mpsc::unbounded_channel::<Data>();
        let mut timer = crate::rustdesk_interval(time::interval(Duration::from_secs(30)));

        // Refused: the hand-over drops the socket and forwards nothing
        let (mut stream, mut socket, mut target, _client) = tunnel_ends().await;
        let t = Tunnel { stream: &mut stream, socket: &mut socket, timer: &mut timer, authorized: false, frames: false, id: 41, admitted_by_permanent_password: true };
        time::timeout(Duration::from_secs(2), run_tunnel(t, &mut cm_rx, &mut rx, || true)).await.expect("no forwarding").unwrap();
        assert!(socket.is_none());
        let mut buf = [0u8; 16];
        let read = time::timeout(Duration::from_millis(500), target.read(&mut buf)).await;
        assert_eq!(read.expect("the target sees the close at once").unwrap(), 0);

        // Authorized: bytes go through, then the server's end stops it
        let (mut stream, mut socket, mut target, mut client) = tunnel_ends().await;
        let forwarding = async {
            let t = Tunnel { stream: &mut stream, socket: &mut socket, timer: &mut timer, authorized: true, frames: false, id: 42, admitted_by_permanent_password: true };
            run_tunnel(t, &mut cm_rx, &mut rx, || true).await
        };
        let driver = async {
            client.write_all(b"ping").await.unwrap();
            let mut got = [0u8; 4];
            time::timeout(Duration::from_secs(2), target.read_exact(&mut got)).await.expect("forwarded").unwrap();
            assert_eq!(&got, b"ping");
            tx.send((vec![42], EndWhy::UnattendedOff)).unwrap();
        };
        let (ended, ()) = hbb_common::tokio::join!(time::timeout(Duration::from_secs(5), forwarding), driver);
        let err = ended.expect("the end reached the tunnel").unwrap_err();
        assert!(err.to_string().contains(end_texts(EndWhy::UnattendedOff).1), "{err}");
    }

    /// A caller that does frames hears why the device ended its tunnel: the
    /// console's disconnect, unattended access switched off, the person's
    /// Stop. The target closes at once and the device doesn't wait for a
    /// caller that closed (#1141).
    #[tokio::test]
    async fn a_tunnels_caller_hears_why_the_device_ended_it() {
        use crate::hbbs_http::sync::EndWhy;
        use crate::tunnel_frames::{Received, TunnelStream};
        use hbb_common::tokio::io::AsyncReadExt;
        let mut timer = crate::rustdesk_interval(time::interval(Duration::from_secs(30)));
        for (why, told, reason) in [
            (Some(EndWhy::Server), "Closed manually by web console", "web console"),
            (Some(EndWhy::UnattendedOff), end_texts(EndWhy::UnattendedOff).0, end_texts(EndWhy::UnattendedOff).1),
            (None, "Closed manually by the peer", "connection manager"),
        ] {
            let (tx, mut rx) = broadcast::channel::<(Vec<i32>, EndWhy)>(16);
            let (cm_tx, mut cm_rx) = mpsc::unbounded_channel::<Data>();
            let (_, mut socket, mut target, _) = tunnel_ends().await;
            let (mut caller, mut device) = crate::tunnel_frames::tests::encrypted_ends().await;
            let t = Tunnel { stream: &mut device, socket: &mut socket, timer: &mut timer, authorized: true, frames: true, id: 44, admitted_by_permanent_password: true };
            let started = Instant::now();
            let caller = async move {
                let tunnel = TunnelStream::new(&mut caller, true);
                tunnel.send(b"ping"[..].into()).await.unwrap();
                let mut got = [0u8; 4];
                time::timeout(Duration::from_secs(2), target.read_exact(&mut got)).await.expect("forwarded").unwrap();
                match why {
                    Some(why) => tx.send((vec![44], why)).map(|_| ()).unwrap(),
                    None => cm_tx.send(Data::Close).unwrap(),
                }
                let ended = time::timeout(Duration::from_secs(2), tunnel.next()).await.expect("told");
                assert_eq!(ended.unwrap().unwrap(), Received::Ended(told.to_owned()));
                assert_eq!(target.read(&mut got).await.unwrap(), 0, "the target closed");
                // Keeps the channels until the end was read
                drop((tx, cm_tx));
            };
            let (ended, ()) = hbb_common::tokio::join!(run_tunnel(t, &mut cm_rx, &mut rx, || true), caller);
            assert_eq!(ended.unwrap_err().to_string(), reason);
            assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        }
    }

    /// The checks of the login hold for every connection of a session that
    /// carries them all: one that isn't allowed any more ends the session,
    /// with the connections in it, and the caller hears why.
    #[tokio::test]
    async fn a_shared_tunnel_ends_when_a_new_connection_is_not_allowed_any_more() {
        use crate::port_forward_mux::{Report, TunnelSession};
        use hbb_common::tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = target.accept().await {
                tokio::spawn(async move {
                    let (mut rd, mut wr) = socket.split();
                    hbb_common::tokio::io::copy(&mut rd, &mut wr).await.ok();
                });
            }
        });
        let program = || async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ours = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            (ours, listener.accept().await.unwrap().0)
        };
        let (caller, mut device) = crate::tunnel_frames::tests::encrypted_ends().await;
        let (reports, mut reported) = mpsc::unbounded_channel();
        let session = TunnelSession::start(caller, None, move |report| reports.send(report).unwrap());
        let allowed = std::sync::atomic::AtomicBool::new(true);
        let (_tx, mut rx) = broadcast::channel(2);
        let (_cm_tx, mut cm_rx) = mpsc::unbounded_channel::<Data>();
        let mut timer = crate::rustdesk_interval(time::interval(Duration::from_secs(30)));
        let (mux, queue) = crate::server::port_forward_mux::PortForwardMux::new(format!("127.0.0.1:{port}"));
        let mut connections = None;
        let t = SharedTunnel { stream: &mut device, mux, queue, timer: &mut timer, session: (45, false), connections: &mut connections };
        let caller = async {
            let mut open = Vec::new();
            for i in 0..2u8 {
                let (mut ours, socket) = program().await;
                session.open("127.0.0.1", port as i32, socket, vec![i]).unwrap();
                ours.write_all(b"more").await.unwrap();
                let mut got = [0; 5];
                time::timeout(Duration::from_secs(5), ours.read_exact(&mut got)).await.expect("forwarded").unwrap();
                assert_eq!(got, [i, b'm', b'o', b'r', b'e']);
                open.push(ours);
            }
            allowed.store(false, Ordering::SeqCst);
            let (_ours, socket) = program().await;
            session.open("127.0.0.1", port as i32, socket, vec![]).unwrap();
            for mut ours in open {
                assert_eq!(ours.read(&mut [0; 1]).await.unwrap(), 0, "closed with the session");
            }
            let why = time::timeout(Duration::from_secs(5), reported.recv()).await.expect("told");
            assert_eq!(why, Some(Report::Ended("No permission of IP tunneling".to_owned())));
        };
        let refusal = || (!allowed.load(Ordering::SeqCst)).then(|| "No permission of IP tunneling");
        let run = run_shared_tunnel(t, &mut cm_rx, &mut rx, || false, || false, refusal);
        let (ended, ()) = time::timeout(Duration::from_secs(20), async { hbb_common::tokio::join!(run, caller) }).await.expect("ended");
        assert_eq!(ended.unwrap_err().to_string(), "No permission of IP tunneling");
        assert_eq!(connections, Some(2));
    }

    /// A tunnel that lost messages reads the decision for the way in
    /// recorded at admission: the permanent password's ends, one admitted
    /// another way goes on.
    #[tokio::test]
    async fn a_tunnel_behind_on_messages_ends_by_its_admission() {
        use crate::hbbs_http::sync::EndWhy;
        let mut timer = crate::rustdesk_interval(time::interval(Duration::from_secs(30)));
        for admitted in [true, false] {
            let (tx, mut rx) = broadcast::channel::<(Vec<i32>, EndWhy)>(2);
            for other in [7, 8, 9] {
                tx.send((vec![other], EndWhy::Server)).unwrap();
            }
            let (cm_tx, mut cm_rx) = mpsc::unbounded_channel::<Data>();
            let (mut stream, mut socket, _target, _client) = tunnel_ends().await;
            let t = Tunnel { stream: &mut stream, socket: &mut socket, timer: &mut timer, authorized: true, frames: false, id: 43, admitted_by_permanent_password: admitted };
            let run = time::timeout(Duration::from_secs(2), run_tunnel(t, &mut cm_rx, &mut rx, || true));
            if admitted {
                let err = run.await.expect("ended").unwrap_err();
                assert!(err.to_string().contains(end_texts(EndWhy::UnattendedOff).1), "{err}");
            } else {
                // Still forwarding after the lost messages; the window's
                // close ends it
                let closer = async {
                    time::sleep(Duration::from_millis(300)).await;
                    cm_tx.send(Data::Close).unwrap();
                };
                let (ended, ()) = hbb_common::tokio::join!(run, closer);
                let err = ended.expect("ended by the window").unwrap_err();
                assert!(err.to_string().contains("connection manager"), "{err}");
            }
        }
    }

    /// Privacy mode of one session ends the other remote desktops. Files,
    /// terminals and tunnels don't show the screen and stay.
    #[test]
    fn privacy_mode_ends_the_other_remote_sessions() {
        let mut told = Vec::new();
        let conns: Vec<_> = [
            (1, AuthConnType::Remote),
            (2, AuthConnType::Remote),
            (3, AuthConnType::FileTransfer),
            (4, AuthConnType::Terminal),
        ]
        .into_iter()
        .map(|(conn_id, conn_type)| {
            let (sender, receiver) = mpsc::unbounded_channel();
            told.push((conn_id, receiver));
            AuthedConn {
                conn_id,
                conn_type,
                session_key: SessionKey { peer_id: "900200003".into(), name: "test".into(), session_id: conn_id as _ },
                sender,
                printer: false,
                #[cfg(all(target_os = "windows", feature = "flutter"))]
                print_notes: Default::default(),
                by_permanent_password: false,
            }
        })
        .collect();
        privacy_mode::close_other_remote_sessions_of(&conns, 1);
        let ended: Vec<i32> = told
            .iter_mut()
            .filter_map(|(id, r)| matches!(r.try_recv(), Ok(Data::Close)).then_some(*id))
            .collect();
        assert_eq!(ended, [2]);
    }

    /// The lag decision and the sweep read one record: the way in the
    /// session was admitted by (AUTHED_CONNS), not the session's current
    /// one, which a late Accept could change.
    #[test]
    fn the_way_in_is_the_one_recorded_at_admission() {
        let id = i32::MAX - 1040;
        assert!(!admitted_by_permanent_password(id), "not admitted");
        AUTHED_CONNS.lock().unwrap().push(AuthedConn {
            conn_id: id,
            conn_type: AuthConnType::Remote,
            session_key: SessionKey { peer_id: "900200002".into(), name: "test".into(), session_id: 1040 },
            sender: mpsc::unbounded_channel().0,
            printer: false,
            #[cfg(all(target_os = "windows", feature = "flutter"))]
            print_notes: Default::default(),
            by_permanent_password: true,
        });
        assert!(admitted_by_permanent_password(id));
        assert!(sessions_by_permanent_password().contains(&(id, true)), "the sweep reads the same record");
        AUTHED_CONNS.lock().unwrap().retain(|c| c.conn_id != id);
        assert!(!admitted_by_permanent_password(id));
    }

    /// The server switches unattended access off while a login that passed its
    /// check is registered (#1040). Wherever the decision lands, a login by the
    /// permanent password doesn't stay in: the second check refuses it, or the
    /// sweep that comes with the decision finds it. One by the one-time password
    /// stays.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_login_registered_while_unattended_access_goes_off_doesnt_stay_in() {
        use crate::onboard::unattended_off;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Arrives {
            BeforeTheRegistration,
            BeforeTheSecondCheck,
            AfterTheSecondCheck,
        }
        struct Registered(i32);
        impl Drop for Registered {
            fn drop(&mut self) {
                AUTHED_CONNS.lock().unwrap().retain(|c| c.conn_id != self.0);
            }
        }
        // NeoDesk Headless takes no decision (W108)
        if crate::headless::ENABLED {
            return;
        }
        // Tests under this lock put the whole config back at their end
        let _config = crate::ipc::device_key_tests::lock();
        let before = Config::get_option(unattended_off::OPTION);
        let id = i32::MAX - 1041;
        for primary in [ConnAuditPrimaryAuth::PermanentPassword, ConnAuditPrimaryAuth::TemporaryPassword] {
            for arrives in [Arrives::BeforeTheRegistration, Arrives::BeforeTheSecondCheck, Arrives::AfterTheSecondCheck] {
                Config::set_option(unattended_off::OPTION.to_owned(), "on".to_owned());
                let swept = std::cell::Cell::new(false);
                // As note_unattended_access: store the decision, then end the
                // sessions the list has
                let decision = |now: Arrives| {
                    if now == arrives {
                        Config::set_option(unattended_off::OPTION.to_owned(), "off".to_owned());
                        swept.set(unattended_off::sessions_to_end("off", false, &sessions_by_permanent_password()).contains(&id));
                    }
                };
                assert!(!permanent_refused_at_authorization(primary), "the first check lets it pass");
                let registered = register_login(
                    || {
                        decision(Arrives::BeforeTheRegistration);
                        AUTHED_CONNS.lock().unwrap().push(AuthedConn {
                            conn_id: id,
                            conn_type: AuthConnType::Remote,
                            session_key: SessionKey { peer_id: "900200004".into(), name: "test".into(), session_id: 1041 },
                            sender: mpsc::unbounded_channel().0,
                            printer: false,
                            #[cfg(all(target_os = "windows", feature = "flutter"))]
                            print_notes: Default::default(),
                            by_permanent_password: ends_when_unattended_off(primary),
                        });
                        Registered(id)
                    },
                    || {
                        decision(Arrives::BeforeTheSecondCheck);
                        permanent_refused_at_authorization(primary)
                    },
                );
                decision(Arrives::AfterTheSecondCheck);
                let stays = registered.is_some() && !swept.get();
                assert_eq!(stays, primary == ConnAuditPrimaryAuth::TemporaryPassword, "{primary:?}, {arrives:?}");
                let listed = AUTHED_CONNS.lock().unwrap().iter().any(|c| c.conn_id == id);
                assert_eq!(listed, registered.is_some(), "a refused login leaves the list");
            }
        }
        Config::set_option(unattended_off::OPTION.to_owned(), before);
    }

    /// The tunnel keeps the connection's receiver of session ends: an end
    /// sent during the switch to raw mode reaches it, where a new
    /// subscription would miss it. A receiver that fell behind (Lagged)
    /// reads the server's decision for a session the permanent password let
    /// in (#1040).
    #[tokio::test]
    async fn the_end_of_a_session_reaches_it_through_the_hand_over_and_after_lost_messages() {
        use crate::hbbs_http::sync::EndWhy;
        let (tx, mut rx) = broadcast::channel::<(Vec<i32>, EndWhy)>(2);
        // The main loop ended; the end is sent before the raw loop waits
        tx.send((vec![7], EndWhy::UnattendedOff)).unwrap();
        let mut fresh = tx.subscribe();
        assert!(fresh.try_recv().is_err(), "a new subscription misses it");
        assert_eq!(end_after_receive(rx.recv().await, 7, true, true), Some(EndWhy::UnattendedOff));
        // Another session's end ends nothing here
        tx.send((vec![8], EndWhy::Server)).unwrap();
        assert_eq!(end_after_receive(rx.recv().await, 7, false, false), None);
        // Three ends for others into a channel of two: this session lags
        for other in [9, 10, 11] {
            tx.send((vec![other], EndWhy::Server)).unwrap();
        }
        let lagged = rx.recv().await;
        assert!(matches!(lagged, Err(broadcast::error::RecvError::Lagged(_))));
        assert_eq!(end_after_receive(lagged.clone(), 7, true, true), Some(EndWhy::UnattendedOff));
        assert_eq!(end_after_receive(lagged.clone(), 7, true, false), None, "unattended access is on");
        assert_eq!(end_after_receive(lagged, 7, false, true), None, "the one-time password or Accept let it in");
        assert_eq!(end_after_receive(Err(broadcast::error::RecvError::Closed), 7, true, true), None);
    }

    /// neodeskapp/neodesk#1040: only a session the permanent password let
    /// in ends; the one-time password, the person's Accept (also under the
    /// unattended rule), switching sides and an unknown way stay.
    #[test]
    fn only_permanent_password_sessions_end_when_unattended_access_goes_off() {
        use ConnAuditPrimaryAuth::*;
        for (primary, ends) in [
            (PermanentPassword, true),
            (TemporaryPassword, false),
            (Click, false),
            (SwitchSides, false),
            (None, false),
        ] {
            assert_eq!(ends_when_unattended_off(primary), ends, "{primary:?}");
        }
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        {
            let open: Vec<(i32, bool)> = [PermanentPassword, TemporaryPassword, Click, SwitchSides]
                .iter()
                .enumerate()
                .map(|(i, p)| (i as i32, ends_when_unattended_off(*p)))
                .collect();
            assert_eq!(crate::onboard::unattended_off::sessions_to_end("off", false, &open), vec![0]);
        }
    }

    /// neodeskapp/neodesk#1040: a session the device ends because the server
    /// switched unattended access off tells its caller why, as a session
    /// ended on this side, and the device audit file says a rule ended it.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_session_ended_for_unattended_off_says_why() {
        use crate::hbbs_http::sync::EndWhy;
        let (text, reason) = end_texts(EndWhy::UnattendedOff);
        assert_eq!(text, crate::client::UNATTENDED_OFF_ENDED);
        assert_eq!(crate::client::close_reason_msgbox(text), ("info-nocancel", "nd-session-ended"));
        assert_eq!(crate::device_audit::end_reason_of(reason), hbb_common::audit::EndReason::Policy);
        let (text, reason) = end_texts(EndWhy::Server);
        assert_eq!(text, "Closed manually by web console");
        assert_eq!(crate::device_audit::end_reason_of(reason), hbb_common::audit::EndReason::ServerDisconnect);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_login_let_in_while_sessions_are_blocked_is_refused() {
        let _block = crate::response::block_for_test();
        assert_eq!(refusal_at_authorization(), Some(crate::response::BLOCKED_TEXT));
        drop(_block);
        assert_eq!(refusal_at_authorization(), None);
    }

    // The registry is process-global and the harness runs tests in parallel threads, so every
    // test that admits connections holds this first; a poisoned lock is still a lock. One that
    // runs the handshake reads the device key and takes that lock second.
    static UNAUTHORIZED_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn unauthorized_count() -> usize {
        UNAUTHORIZED_CONNS.lock().unwrap().len()
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_audit_names_the_helper_at_the_login_window() {
        let grant = crate::signed_out::Granted {
            helper: "Alex".into(),
            run_as: "local-user".into(),
            mark: String::new(),
            sign_ins: 0,
        };
        assert_eq!(nd_audit_operator(None, None, Some(&grant)), (false, "Alex".into()));
    }

    #[test]
    fn the_device_audit_file_names_how_a_session_got_in() {
        use hbb_common::audit::LetIn;
        use ConnAuditPrimaryAuth::*;
        assert_eq!(PermanentPassword.let_in(false, false), LetIn::PermanentPassword);
        assert_eq!(TemporaryPassword.let_in(false, false), LetIn::OneTimePassword);
        assert_eq!(SwitchSides.let_in(false, false), LetIn::SwitchSides);
        assert_eq!(Click.let_in(false, false), LetIn::Click);
        // A click the server vouched for under the device's unattended rule
        assert_eq!(Click.let_in(true, false), LetIn::Unattended);
        // NeoDesk Headless: the server vouched for the shell account
        assert_eq!(Click.let_in(false, true), LetIn::ServerVouched);
        assert_eq!(ConnAuditPrimaryAuth::None.let_in(false, false), LetIn::Unknown);
        assert_eq!(LetIn::Unattended.unattended(), Some(true));
        assert_eq!(LetIn::Click.unattended(), Some(false));
    }

    #[test]
    fn test_unauthorized_admission_is_per_address() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let a: IpAddr = "203.0.113.1".parse().unwrap();
        let b: IpAddr = "203.0.113.2".parse().unwrap();
        let held: Vec<_> = (0..MAX_UNAUTHORIZED_CONNS_PER_ADDR as i32)
            .map(|i| admit_unauthorized(1_000_000 + i, a).unwrap())
            .collect();
        assert!(admit_unauthorized(1_000_100, a).is_none());
        assert!(
            held.iter().all(|u| !u.is_evicted()),
            "a refusal evicts nobody"
        );
        let other = admit_unauthorized(1_000_101, b).unwrap();
        assert!(!other.is_evicted());
        drop(held);
        assert!(admit_unauthorized(1_000_102, a).is_some());
    }

    #[tokio::test]
    async fn test_unauthorized_full_tells_the_oldest_to_go_and_frees_its_place_only_when_it_has() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut held: Vec<_> = (0..MAX_UNAUTHORIZED_CONNS as i32)
            .map(|i| {
                let ip: IpAddr = format!("198.51.100.{}", i + 1).parse().unwrap();
                admit_unauthorized(2_000_000 + i, ip).unwrap()
            })
            .collect();
        assert!(admit_unauthorized(2_000_999, "198.51.100.250".parse().unwrap()).is_none());
        assert!(held[0].is_evicted());
        assert!(held[1..].iter().all(|u| !u.is_evicted()));
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS);
        hbb_common::timeout(1000, held[0].evicted()).await.unwrap();
        assert!(admit_unauthorized(2_001_000, "198.51.100.251".parse().unwrap()).is_none());
        assert!(held[1..].iter().all(|u| !u.is_evicted()));
        drop(held.remove(0));
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS - 1);
        let newcomer = admit_unauthorized(2_001_001, "198.51.100.252".parse().unwrap()).unwrap();
        assert!(!newcomer.is_evicted());
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS);
        assert!(admit_unauthorized(2_001_002, "198.51.100.253".parse().unwrap()).is_none());
        assert!(held[0].is_evicted());
        assert!(held[1..].iter().all(|u| !u.is_evicted()));
        assert!(!newcomer.is_evicted());
    }

    #[test]
    fn callers_that_take_turns_leave_room_for_the_others() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let address = |i: i32| -> IpAddr { format!("203.0.113.{i}").parse().unwrap() };
        let there = admit_unauthorized(4_000_000, address(1)).unwrap();
        let in_turn: Vec<_> = (0..MAX_UNAUTHORIZED_TURN_CONNS as i32)
            .map(|i| admit_in_turn(4_000_001 + i, address(i + 1)).unwrap())
            .collect();
        // One more, from yet another address: the oldest of them goes
        assert!(admit_in_turn(4_000_100, address(200)).is_none());
        assert!(in_turn[0].is_evicted() && !there.is_evicted());
        assert!(admit_unauthorized(4_000_101, address(1)).is_some());
    }

    #[test]
    fn test_unauthorized_full_one_address_turns_out_at_most_its_share() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut held: Vec<_> = (0..MAX_UNAUTHORIZED_CONNS as i32)
            .map(|i| {
                let ip: IpAddr = format!("198.51.100.{}", i + 1).parse().unwrap();
                admit_unauthorized(3_000_000 + i, ip).unwrap()
            })
            .collect();
        let flooder: IpAddr = "203.0.113.9".parse().unwrap();
        let mut taken = Vec::new();
        for i in 0..MAX_UNAUTHORIZED_CONNS_PER_ADDR as i32 {
            assert!(admit_unauthorized(3_001_000 + i, flooder).is_none());
            assert!(held[0].is_evicted());
            drop(held.remove(0));
            taken.push(admit_unauthorized(3_002_000 + i, flooder).unwrap());
        }
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS);
        assert!(admit_unauthorized(3_003_000, flooder).is_none());
        assert!(held.iter().all(|u| !u.is_evicted()));
        assert!(taken.iter().all(|u| !u.is_evicted()));
    }

    /// The end of `start`: after the last message the transport stays until
    /// the peer closes, at most the wait's time. Fails with the wait removed
    /// or set to zero: the stream would be gone at once.
    #[tokio::test]
    async fn the_transport_stays_until_the_peer_closes_after_the_last_message() {
        let (mut controlled, mut controller, _) = stalled_incoming().await;
        let reason = "Closed manually by the peer";
        controlled
            .send(&misc_msg(|m| m.set_close_reason(reason.into())))
            .await
            .unwrap();
        let timeout = super::super::close_wait::peer_close_timeout(true, false, true, true);
        let started = Instant::now();
        let closing = tokio::spawn(Connection::wait_then_close(Some(controlled), timeout, None));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!closing.is_finished(), "the transport went before the peer closed");
        let frame = controller.next_timeout(3_000).await.expect("close reason").unwrap();
        assert_eq!(Message::parse_from_bytes(&frame).unwrap().misc().close_reason(), reason);
        drop(controller);
        hbb_common::timeout(3_000, closing).await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(9), "the wait didn't end with the peer");
    }

    /// Over KCP the reason goes out with the loopback stream unless the
    /// transport waits for the peer (upstream's KCP case).
    #[tokio::test]
    async fn kcp_controller_receives_manual_disconnect_reason() {
        let ((_controller_guard, mut controller), (controlled_guard, mut controlled)) =
            crate::kcp_stream::tests::establish().await;
        let reason = "Closed manually by the peer";
        let sender = tokio::spawn(async move {
            controlled
                .send(&misc_msg(|m| m.set_close_reason(reason.into())))
                .await
                .unwrap();
            let timeout = super::super::close_wait::peer_close_timeout(true, true, false, true);
            Connection::wait_then_close(Some(controlled), timeout, None).await;
            drop(controlled_guard);
        });
        let frame = controller.next_timeout(3_000).await.expect("close reason").unwrap();
        assert_eq!(Message::parse_from_bytes(&frame).unwrap().misc().close_reason(), reason);
        drop(controller);
        sender.await.unwrap();
    }

    /// The controller keeps uploading while the controlled side sends file
    /// data and then the close reason: with the wait the reason arrives
    /// instead of a reset.
    #[tokio::test]
    async fn tcp_upload_receives_manual_disconnect_reason() {
        use hbb_common::{bytes::Bytes, futures::stream};

        let reason = "Closed manually by the peer";
        let block = fs::new_block(FileTransferBlock {
            data: vec![0; 128 * 1024].into(),
            ..Default::default()
        });
        let upload_block = Bytes::from(block.write_to_bytes().unwrap());
        for _ in 0..4 {
            let (mut controlled, mut controller, _) = stalled_incoming().await;
            let block = &block;
            let host = async move {
                controlled.next().await.unwrap().unwrap();
                controlled.send(block).await.unwrap();
                let close = misc_msg(|m| m.set_close_reason(reason.into()));
                controlled.send(&close).await.unwrap();
                let timeout = super::super::close_wait::peer_close_timeout(true, false, true, true)
                    .expect("a manual disconnect waits");
                wait_for_peer_close(&mut controlled, timeout).await;
            };
            let upload_block = upload_block.clone();
            let client = async move {
                let Stream::Tcp(tcp) = &mut controller else {
                    unreachable!("expected loopback TCP");
                };
                let (writer, mut reader) = (&mut tcp.0).split();
                let upload = stream::repeat(upload_block).map(Ok).forward(writer);
                let receive = async {
                    reader.next().await.unwrap().unwrap();
                    let frame = reader
                        .next()
                        .await
                        .expect("EOF before CloseReason")
                        .unwrap();
                    let message = Message::parse_from_bytes(&frame).unwrap();
                    assert_eq!(message.misc().close_reason(), reason);
                };
                tokio::select! {
                    result = upload => panic!("upload ended before CloseReason: {result:?}"),
                    () = receive => {}
                }
            };
            // Only for a hang: a round takes seconds on a busy computer
            hbb_common::timeout(60_000, async { tokio::join!(host, client) })
                .await
                .unwrap();
        }
    }

    /// Of a session's connections only the last one locks the screen.
    #[test]
    fn a_connection_the_controller_replaced_does_not_lock_the_screen() {
        let replaced_by = super::raii::AuthedConnID::is_newer_session_remote;
        let key = |session_id, peer: &str| SessionKey {
            peer_id: peer.to_owned(),
            name: "".to_owned(),
            session_id,
        };
        let conn = |conn_id, conn_type, session_key| AuthedConn {
            conn_id,
            conn_type,
            session_key,
            sender: mpsc::unbounded_channel().0,
            printer: false,
            #[cfg(all(target_os = "windows", feature = "flutter"))]
            print_notes: Default::default(),
            by_permanent_password: false,
        };
        let (mine, remote) = (key(7, "peer"), AuthConnType::Remote);
        assert!(replaced_by(&conn(3, remote, mine.clone()), 2, &mine));
        for other in [
            conn(1, remote, mine.clone()),
            conn(2, remote, mine.clone()),
            conn(3, AuthConnType::Terminal, mine.clone()),
            conn(3, remote, key(8, "peer")),
            conn(3, remote, key(7, "other")),
        ] {
            assert!(!replaced_by(&other, 2, &mine), "{} {:?}", other.conn_id, other.session_key);
        }
    }

    #[test]
    fn files_terminals_and_tunnels_get_the_long_send_limit() {
        let mut lr = LoginRequest::new();
        assert_eq!(send_timeout_of(&lr), SEND_TIMEOUT_VIDEO);
        lr.set_view_camera(Default::default());
        assert_eq!(send_timeout_of(&lr), SEND_TIMEOUT_VIDEO);
        lr.set_file_transfer(Default::default());
        assert_eq!(send_timeout_of(&lr), SEND_TIMEOUT_OTHER);
        lr.set_terminal(Default::default());
        assert_eq!(send_timeout_of(&lr), SEND_TIMEOUT_OTHER);
        lr.set_port_forward(Default::default());
        assert_eq!(send_timeout_of(&lr), SEND_TIMEOUT_OTHER);
    }

    /// A session that may control this computer hears why privacy mode was
    /// turned down and where the person here allows it; others hear only
    /// the decline.
    #[test]
    fn a_privacy_decline_says_where_to_allow_it() {
        assert_eq!(privacy_denied_details(true), "nd-privacy-mode-off-there");
        assert_eq!(privacy_denied_details(false), "");
    }

    // The click tests share the click time and the typing count.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    static CLICK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// No local click counts while remote input is being typed, and one
    /// that was typed counts from when it was typed.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn remote_input_in_progress_blocks_the_click_check() {
        let _serial = CLICK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(click_time_answer(100, 5_000, false), 100);
        assert_eq!(click_time_answer(100, 5_000, true), 5_000);
        assert_eq!(click_time_answer(9_000, 5_000, true), 9_000);

        let before = get_time();
        let typing = RemoteInputGuard::new();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let during = remote_click_time();
        assert!(during >= before + 200, "a click counted while remote input was being typed");
        drop(typing);
        assert!(
            CLICK_TIME.load(Ordering::SeqCst) >= before + 200,
            "remote input counted only from when it arrived"
        );
    }

    /// A key a session holds down, or left held when it dropped, doesn't
    /// keep the person at the computer from Disconnect, Decline or Allow: a
    /// local click 120 ms after the last remote input counts
    /// (checkClickTime).
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn a_held_remote_key_leaves_a_local_click_counting() {
        let _serial = CLICK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        set_input_conn(9_101);
        hold_key_for_test(0x7f11);
        CLICK_TIME.store(get_time() - 10_000, Ordering::SeqCst);
        let local_click = get_time();
        assert!(
            local_click - remote_click_time() > 120,
            "a held remote key kept a local click from counting"
        );
        // The session drops with the key still down: nothing of it is left
        assert_eq!(forget_conn_keys_for_test(9_101), 1);
        set_input_conn(0);
        assert!(get_time() - remote_click_time() > 120);
    }

    async fn stalled_incoming() -> (Stream, Stream, SocketAddr) {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let controller = hbb_common::socket_client::connect_tcp(host, 3000)
            .await
            .unwrap();
        let (accepted, addr) = listener.accept().await.unwrap();
        let served = Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr));
        (served, controller, addr)
    }

    #[tokio::test]
    async fn test_unauthorized_limit_bounds_live_handshakes() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _key = crate::ipc::device_key_tests::lock();
        let server = crate::server::new_for_test();
        let mut controllers = Vec::new();
        let mut handshakes = Vec::new();
        for i in 0..MAX_UNAUTHORIZED_CONNS {
            let (served, controller, _) = stalled_incoming().await;
            controllers.push(controller);
            let addr: SocketAddr = format!("192.0.2.{}:1", i + 1).parse().unwrap();
            let server = server.clone();
            handshakes.push(tokio::spawn(async move {
                crate::server::create_tcp_connection(server, served, addr, true, Default::default())
                    .await
            }));
        }
        for _ in 0..200 {
            if unauthorized_count() == MAX_UNAUTHORIZED_CONNS {
                break;
            }
            hbb_common::sleep(0.02).await;
        }
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS);
        assert!(handshakes.iter().all(|h| !h.is_finished()));

        let (served, _controller, _) = stalled_incoming().await;
        let addr: SocketAddr = "192.0.2.200:1".parse().unwrap();
        let refused = crate::server::create_tcp_connection(
            server.clone(),
            served,
            addr,
            true,
            Default::default(),
        )
        .await;
        assert!(refused.is_err());
        let ended = hbb_common::timeout(2000, handshakes.remove(0)).await;
        assert!(
            matches!(ended, Ok(Ok(Err(_)))),
            "the oldest handshake ends on eviction"
        );
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS - 1);
        assert!(
            handshakes.iter().all(|h| !h.is_finished()),
            "only the oldest was ended"
        );

        drop(controllers);
        for h in handshakes {
            assert!(
                matches!(hbb_common::timeout(3000, h).await, Ok(Ok(Err(_)))),
                "a stalled handshake ends when its controller goes"
            );
        }
        assert_eq!(unauthorized_count(), 0, "no handshake outlives the test");
    }

    /// An accept prompt nobody answers ends at the login deadline. The controller hears why:
    /// a close reason it shows as "The connection timed out". Before, the socket only closed
    /// and the controller showed "Connection reset by peer (os error 104)" and offered the
    /// relay, while the request vanished on this computer.
    #[tokio::test]
    async fn test_login_deadline_tells_the_controller_it_timed_out() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _key = crate::ipc::device_key_tests::lock();
        let server = crate::server::new_for_test();
        let (served, mut controller, _) = stalled_incoming().await;
        let addr: SocketAddr = "192.0.2.77:1".parse().unwrap();
        let connection = tokio::spawn(async move {
            crate::server::create_tcp_connection(server, served, addr, false, Default::default())
                .await
        });
        let mut reasons = Vec::new();
        // The deadline is 2 s in tests; read until the connection goes
        while let Some(Ok(bytes)) = controller.next_timeout(10_000).await {
            if let Ok(msg) = Message::parse_from_bytes(&bytes) {
                if let Some(message::Union::Misc(misc)) = msg.union {
                    if let Some(misc::Union::CloseReason(reason)) = misc.union {
                        reasons.push(reason);
                    }
                }
            }
        }
        assert_eq!(reasons, vec!["Timeout".to_owned()]);
        let _ = hbb_common::timeout(3000, connection).await;
        assert_eq!(unauthorized_count(), 0);
    }

    /// Only the permanent password counts and the computer has none: a sign-in with an empty
    /// password is refused, sent as no password or as the hash of an empty one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn an_empty_password_is_refused_where_no_permanent_one_is_set() {
        use crate::client::{LOGIN_MSG_NO_PASSWORD_ACCESS, LOGIN_MSG_PASSWORD_EMPTY, LOGIN_MSG_PASSWORD_WRONG};
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _key = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        Config::set_permanent_password("");
        Config::set_option("verification-method".to_owned(), "use-permanent-password".to_owned());
        assert!(password::permanent_enabled() && !password::temporary_enabled());
        assert!(!Config::has_permanent_password());
        for (approve_mode, hashed, answer) in [
            ("", false, LOGIN_MSG_NO_PASSWORD_ACCESS),
            ("", true, LOGIN_MSG_NO_PASSWORD_ACCESS),
            ("password", false, LOGIN_MSG_PASSWORD_EMPTY),
            ("password", true, LOGIN_MSG_PASSWORD_WRONG),
        ] {
            Config::set_option("approve-mode".to_owned(), approve_mode.to_owned());
            let server = crate::server::new_for_test();
            let (served, mut controller, _) = stalled_incoming().await;
            let addr: SocketAddr = "192.0.2.81:1".parse().unwrap();
            let connection = tokio::spawn(async move {
                crate::server::create_tcp_connection(server, served, addr, false, Default::default()).await
            });
            let mut answers = Vec::new();
            // The deadline is 2 s in tests; read until the connection goes
            while let Some(Ok(bytes)) = controller.next_timeout(10_000).await {
                match Message::parse_from_bytes(&bytes).ok().and_then(|msg| msg.union) {
                    Some(message::Union::Hash(hash)) => {
                        let mut lr = LoginRequest::new();
                        lr.my_id = "123456789".to_owned();
                        lr.version = crate::VERSION.to_owned();
                        lr.username = Config::get_id();
                        if hashed {
                            let salted = Sha256::digest(hash.salt.as_bytes());
                            let login = Sha256::new().chain_update(salted).chain_update(hash.challenge.as_bytes());
                            lr.password = login.finalize().to_vec().into();
                        }
                        let mut msg = Message::new();
                        msg.set_login_request(lr);
                        controller.send(&msg).await.unwrap();
                    }
                    Some(message::Union::LoginResponse(response)) => answers.push(match response.union {
                        Some(login_response::Union::Error(why)) => why,
                        other => panic!("{approve_mode:?}, hashed {hashed}: signed in, {other:?}"),
                    }),
                    _ => {}
                }
            }
            assert_eq!(answers, vec![answer.to_owned()], "{approve_mode:?}, hashed {hashed}");
            let _ = hbb_common::timeout(3000, connection).await;
        }
        assert_eq!(unauthorized_count(), 0);
    }

    /// An app that takes encrypted connections only (here the Companion's package; an
    /// installed app too since neodeskapp/neodesk#786) ends an unencrypted one and tells the
    /// controller why. Before, the socket only closed and the controller showed a reset.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::test]
    async fn test_an_unencrypted_connection_refused_tells_the_controller_why() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _key = crate::ipc::device_key_tests::lock();
        crate::onboard::GENERIC_BUILD_FOR_TEST.with(|g| g.set(Some(true)));
        assert!(crate::onboard::refuses_unencrypted(false));
        let server = crate::server::new_for_test();
        let (served, mut controller, _) = stalled_incoming().await;
        let addr: SocketAddr = "192.0.2.78:1".parse().unwrap();
        // Direct IP access: no handshake, so the connection stays unencrypted. The runtime of
        // tokio::test runs this on the test's thread, which has the generic build set.
        let refused =
            crate::server::create_tcp_connection(server, served, addr, false, Default::default())
                .await;
        crate::onboard::GENERIC_BUILD_FOR_TEST.with(|g| g.set(None));
        assert!(refused.is_err());
        let mut reasons = Vec::new();
        while let Some(Ok(bytes)) = controller.next_timeout(3_000).await {
            if let Ok(msg) = Message::parse_from_bytes(&bytes) {
                if let Some(message::Union::Misc(misc)) = msg.union {
                    if let Some(misc::Union::CloseReason(reason)) = misc.union {
                        reasons.push(reason);
                    }
                }
            }
        }
        assert_eq!(
            reasons,
            vec![crate::kx_minimum::UNENCRYPTED_REFUSED_REASON.to_owned()]
        );
        assert!(!crate::client::check_if_retry(
            "error",
            "Connection Error",
            &reasons[0],
            true
        ));
        assert_eq!(unauthorized_count(), 0);
    }

    /// An app that isn't installed ends an unencrypted connection when its server has a minimum
    /// key exchange version (kx_minimum.rs), and says that the encryption is missing: the
    /// controller's app may be the newest. At minimum 0, which is also an app no NeoDesk server
    /// ever answered, the login goes on.
    #[tokio::test]
    async fn test_an_unencrypted_connection_is_below_every_minimum_version() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _key = crate::ipc::device_key_tests::lock();
        assert!(!crate::platform::is_installed());
        assert_eq!(hbb_common::config::Config::get_option(crate::kx_minimum::OPTION), "");
        for (minimum, told) in [
            (1, crate::kx_minimum::UNENCRYPTED_REFUSED_REASON.to_owned()),
            (2, crate::kx_minimum::UNENCRYPTED_REFUSED_REASON.to_owned()),
            (0, "Timeout".to_owned()),
        ] {
            let _min = crate::kx_minimum::test_minimum(minimum);
            let server = crate::server::new_for_test();
            let (served, mut controller, _) = stalled_incoming().await;
            // What a controller without a server key sends in place of its key
            controller.send(&Message::new()).await.unwrap();
            let addr: SocketAddr = "192.0.2.79:1".parse().unwrap();
            // Runs on the test's thread, which has the minimum set
            let ended =
                crate::server::create_tcp_connection(server, served, addr, true, Default::default())
                    .await;
            assert_eq!(ended.is_err(), minimum > 0);
            let mut reasons = Vec::new();
            while let Some(Ok(bytes)) = controller.next_timeout(3_000).await {
                if let Some(message::Union::Misc(misc)) =
                    Message::parse_from_bytes(&bytes).ok().and_then(|m| m.union)
                {
                    if let Some(misc::Union::CloseReason(reason)) = misc.union {
                        reasons.push(reason);
                    }
                }
            }
            // At minimum 0 only the login's deadline ends it (2 s in tests)
            assert_eq!(reasons, vec![told], "minimum {minimum}");
            assert_eq!(unauthorized_count(), 0);
        }
        // The controller doesn't try again by itself
        for refusal in [
            crate::kx_minimum::controller_told(0, 1),
            crate::kx_minimum::refusal_under(0, 1).unwrap(),
        ] {
            assert!(!crate::client::check_if_retry("error", "Connection Error", &refusal, true));
        }
    }

    #[tokio::test]
    async fn test_unauthorized_frame_is_refused_on_its_header() {
        use hbb_common::tokio::io::AsyncWriteExt;
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _key = crate::ipc::device_key_tests::lock();
        let server = crate::server::new_for_test();
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let (controller, accepted) = tokio::join!(
            tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let (mut controller, (accepted, addr)) = (controller.unwrap(), accepted.unwrap());
        let served = Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr));
        let handshake = tokio::spawn(async move {
            crate::server::create_tcp_connection(server, served, addr, true, Default::default())
                .await
        });
        let n = MAX_UNAUTHORIZED_MESSAGE + 1;
        controller
            .write_all(&(((n << 2) | 0x3) as u32).to_le_bytes())
            .await
            .unwrap();
        match hbb_common::timeout(2000, handshake).await {
            Ok(Ok(Err(e))) => assert!(e.to_string().contains("Too big packet"), "{}", e),
            Ok(Ok(Ok(_))) => panic!("a frame over the cap was accepted"),
            Ok(Err(e)) => panic!("the handshake task panicked: {}", e),
            Err(_) => panic!("the handshake waited for a payload the header should have refused"),
        }
        assert_eq!(unauthorized_count(), 0);
    }

    /// The other computer names itself with its own server, however the
    /// caller typed it.
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn a_switch_is_answered_once_by_the_computer_that_was_asked() {
        let uuid = uuid::Uuid::new_v4();
        insert_switch_sides_uuid("switch-1@desk.example".to_owned(), uuid.clone(), Vec::new());
        assert!(take_switch_sides_uuid("switch-1@10.0.0.1:21116", &uuid::Uuid::new_v4()).is_none());
        assert!(take_switch_sides_uuid("switch-2@desk.example", &uuid).is_none());
        assert!(take_switch_sides_uuid("switch-1@10.0.0.1:21116", &uuid).is_some());
        assert!(take_switch_sides_uuid("switch-1@10.0.0.1:21116", &uuid).is_none());
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn a_switch_back_keeps_what_was_off_in_the_session_before() {
        let (id, switched) = ("switch-3".to_owned(), uuid::Uuid::new_v4());
        assert!(switch_back_uuid(id.clone(), &switched).is_none(), "nobody agreed");
        let off = vec![Permission::Clipboard, Permission::File];
        super::switch_sides::note_agreed(&id, switched, off.clone());
        let uuid = switch_back_uuid(id.clone(), &switched).unwrap();
        assert_eq!(take_switch_sides_uuid(&id, &uuid), Some(off));
        assert!(switch_back_uuid(id, &switched).is_none(), "it counts once");
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn test_pending_switch_sides_uuid_is_claimed_once() {
        let id = uuid::Uuid::new_v4().to_string();
        let uuid = uuid::Uuid::new_v4();
        let other_uuid = uuid::Uuid::new_v4();
        assert!(insert_pending_switch_sides_uuid(id.clone(), uuid.clone()));

        assert!(!insert_pending_switch_sides_uuid(id.clone(), uuid.clone()));
        assert!(has_pending_switch_sides_uuid(&id, &uuid));
        assert!(!has_pending_switch_sides_uuid(&id, &other_uuid));
        assert!(!claim_pending_switch_sides_uuid("other-peer", &uuid));
        assert!(!claim_pending_switch_sides_uuid(&id, &other_uuid));
        assert!(claim_pending_switch_sides_uuid(&id, &uuid));
        assert!(!has_pending_switch_sides_uuid(&id, &uuid));
        assert!(!claim_pending_switch_sides_uuid(&id, &uuid));
        assert!(!insert_pending_switch_sides_uuid(id, uuid));
    }

    #[test]
    fn login_scope_latches_session_scope_across_login_retries() {
        let port_forward = |host: &str| {
            let mut lr = LoginRequest::new();
            lr.my_id = "peer".to_owned();
            lr.set_port_forward(PortForward {
                host: host.to_owned(),
                port: 3389,
                ..Default::default()
            });
            lr
        };
        let first = port_forward("localhost");
        let scope = |lr: &LoginRequest| Connection::login_scope_digest(lr);

        // A retry may carry new credentials, profile data, options, and unknown fields.
        let mut retry = port_forward("localhost");
        retry.password = "secret".into();
        retry.hwid = "hwid".into();
        retry.os_login = Some(OSLogin {
            username: "admin".to_owned(),
            ..Default::default()
        })
        .into();
        retry.my_name = "New Display Name".to_owned();
        retry.avatar = "data:image/png;base64,AAAA".to_owned();
        retry
            .special_fields
            .mut_unknown_fields()
            .add_varint(9999, 1);
        assert_eq!(scope(&first), scope(&retry));

        // It may not change the controller identity, move the target, or switch type.
        let mut rotated_id = first.clone();
        rotated_id.my_id = "rotated-id".to_owned();
        assert_ne!(scope(&first), scope(&rotated_id));
        assert_ne!(scope(&first), scope(&port_forward("10.0.0.5")));
        let mut moved_port = port_forward("localhost");
        moved_port.mut_port_forward().port = 22;
        assert_ne!(scope(&first), scope(&moved_port));
        let terminal = |service_id: &str| {
            let mut lr = LoginRequest::new();
            lr.my_id = "peer".to_owned();
            lr.set_terminal(Terminal {
                service_id: service_id.to_owned(),
                ..Default::default()
            });
            lr
        };
        assert_ne!(scope(&first), scope(&terminal("")));
        assert_ne!(scope(&terminal("a")), scope(&terminal("b")));
    }

    #[test]
    fn test_wildcard_match() {
        // Exact match.
        assert!(wildcard_match("123456789", "123456789"));
        assert!(!wildcard_match("123456789", "123456780"));
        assert!(!wildcard_match("12345678", "123456789"));
        assert!(!wildcard_match("123456789", "12345678"));
        // Case-insensitive.
        assert!(wildcard_match("MyCustomId", "mycustomid"));
        // '*' matches any sequence.
        assert!(wildcard_match("*", "123456789"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("*", "*abc"));
        assert!(wildcard_match("123*", "123456789"));
        assert!(wildcard_match("123*", "123"));
        assert!(wildcard_match("12*", "12*9"));
        assert!(!wildcard_match("123*", "124456789"));
        assert!(wildcard_match("*789", "123456789"));
        assert!(wildcard_match("1*9", "123456789"));
        assert!(wildcard_match("1*4*9", "123456789"));
        assert!(!wildcard_match("1*4*9", "123456780"));
        assert!(wildcard_match("*456*", "123456789"));
        // '?' matches exactly one character.
        assert!(wildcard_match("12345678?", "123456789"));
        assert!(!wildcard_match("123456789?", "123456789"));
        assert!(wildcard_match("???456???", "123456789"));
        assert!(wildcard_match("1?3*7?9", "123456789"));
        // Whitespace around entries is ignored.
        assert!(wildcard_match(" 123456789 ", "123456789"));
    }

    #[test]
    fn test_decay_stale_failures() {
        let entry = |minute: i32| (minute, 1, 40);
        let keys = ["ip".to_string(), "p64".to_string(), "absent".to_string()];
        let mut m: HashMap<String, (i32, i32, i32)> = HashMap::new();
        m.insert("ip".to_string(), entry(100));
        m.insert("p64".to_string(), entry(160));
        m.insert("untouched".to_string(), entry(100));

        // Exactly at the window: forgotten. Still inside it: kept.
        decay_stale_failures(&mut m, &keys, 160, 60);
        assert!(!m.contains_key("ip"));
        assert!(m.contains_key("p64"));
        // Keys that were not passed in are never visited, absent ones are a no-op.
        assert!(m.contains_key("untouched"));

        // One minute short of the window keeps the entry.
        decay_stale_failures(&mut m, &keys, 219, 60);
        assert!(m.contains_key("p64"));
        decay_stale_failures(&mut m, &keys, 220, 60);
        assert!(!m.contains_key("p64"));

        // A clock that jumped backwards must not drop anything.
        m.insert("ip".to_string(), entry(500));
        decay_stale_failures(&mut m, &keys, 0, 60);
        assert!(m.contains_key("ip"));
    }

    #[test]
    fn test_clear_failures_drops_shared_prefixes() {
        // On IPv6 a whitelisted peer usually has no entry of its own, while the shared
        // prefixes that block it do. Clearing must not depend on the per-address entry.
        let mut m: HashMap<String, (i32, i32, i32)> = HashMap::new();
        m.insert("p64".to_string(), (100, 1, 55));
        m.insert("p56".to_string(), (100, 1, 75));
        m.insert("p48".to_string(), (100, 1, 95));
        m.insert("someone-else".to_string(), (100, 1, 95));
        let keys = ["ip", "p64", "p56", "p48"].map(|k| k.to_string());

        clear_failures(&mut m, &keys);

        for key in ["p64", "p56", "p48"] {
            assert!(!m.contains_key(key), "{key} should have been cleared");
        }
        // Keys belonging to other peers are left alone.
        assert!(m.contains_key("someone-else"));
    }

    #[test]
    fn test_id_whitelist_allows() {
        let list = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // An empty whitelist allows everyone.
        assert!(id_whitelist_allows(&[], "123456789"));

        // Same server: the peer reports a bare id.
        assert!(id_whitelist_allows(&list(&["123456789"]), "123456789"));
        assert!(!id_whitelist_allows(&list(&["123456789"]), "987654321"));

        // Cross server: the peer appends its own server, which must not reject it.
        assert!(id_whitelist_allows(
            &list(&["123456789"]),
            "123456789@example.com:21116"
        ));
        // Cross server from web, whose server is a WebSocket URI.
        assert!(id_whitelist_allows(
            &list(&["123456789"]),
            "123456789@wss://example.com:21118/ws/id"
        ));
        // A different id is still rejected, suffix or not.
        assert!(!id_whitelist_allows(
            &list(&["123456789"]),
            "987654321@example.com:21116"
        ));

        // An entry pinned to one server keeps matching that exact form.
        assert!(id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789@example.com:21116"
        ));
        assert!(!id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789@other.com:21116"
        ));
        // ... and no longer matches the bare id, which is the point of pinning.
        assert!(!id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789"
        ));

        // Wildcards keep working on both forms.
        assert!(id_whitelist_allows(&list(&["abc*"]), "abcdef"));
        assert!(id_whitelist_allows(
            &list(&["abc*"]),
            "abcdef@example.com:21116"
        ));
        assert!(id_whitelist_allows(
            &list(&["*"]),
            "123456789@example.com:21116"
        ));

        // Any entry of the list is enough.
        assert!(id_whitelist_allows(
            &list(&["111111111", "123456789", "222222222"]),
            "123456789@example.com:21116"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn retina() {
        let mut retina = Retina {
            displays: vec![DisplayInfo {
                x: 10,
                y: 10,
                width: 1000,
                height: 1000,
                scale: 2.0,
                ..Default::default()
            }],
        };
        let mut mouse: MouseEvent = MouseEvent {
            x: 510,
            y: 510,
            ..Default::default()
        };
        retina.on_mouse_event(&mut mouse, 0);
        assert_eq!(mouse.x, 260);
        assert_eq!(mouse.y, 260);
        let pos = CursorPosition {
            x: 260,
            y: 260,
            ..Default::default()
        };
        let msg = retina.on_cursor_pos(&pos, 0).unwrap();
        let pos = msg.cursor_position();
        assert_eq!(pos.x, 510);
        assert_eq!(pos.y, 510);
    }

    #[test]
    fn ipv6() {
        assert!(Ipv6Addr::from_str("::1").is_ok());
        assert!(Ipv6Addr::from_str("127.0.0.1").is_err());
        assert!(Ipv6Addr::from_str("0").is_err());
    }

    fn msg(set: impl FnOnce(&mut Message)) -> Message {
        let mut msg = Message::new();
        set(&mut msg);
        msg
    }

    fn misc_msg(set: impl FnOnce(&mut Misc)) -> Message {
        msg(|msg| {
            let mut misc = Misc::new();
            set(&mut misc);
            msg.set_misc(misc);
        })
    }

    fn option_msg(set: impl FnOnce(&mut OptionMessage)) -> Message {
        misc_msg(|misc| {
            let mut option = OptionMessage::new();
            set(&mut option);
            misc.set_option(option);
        })
    }

    fn set_supported_decoding(option: &mut OptionMessage) {
        option.supported_decoding = hbb_common::protobuf::MessageField::some(Default::default());
    }

    fn assert_scopes(
        conn_type: AuthConnType,
        cases: impl IntoIterator<Item = (Message, Option<&'static str>)>,
    ) {
        for (msg, expected) in cases {
            assert_eq!(
                Connection::authorized_message_scope_violation(conn_type, &msg),
                expected
            );
        }
    }

    #[test]
    fn session_scope_allows_only_messages_for_authenticated_session_type() {
        let cases = [
            (
                AuthConnType::FileTransfer,
                vec![
                    (msg(|m| m.set_file_action(FileAction::new())), None),
                    (msg(|m| m.set_file_response(FileResponse::new())), None),
                    (msg(|m| m.set_login_request(LoginRequest::new())), None),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        misc_msg(|m| m.set_capture_displays(CaptureDisplays::new())),
                        Some("misc.capture_displays"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                    (msg(|m| m.set_clipboard(Clipboard::new())), None),
                    (
                        msg(|m| m.set_multi_clipboards(MultiClipboards::new())),
                        None,
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default());
                            o.disable_audio = BoolOption::Yes.into();
                        }),
                        Some("misc.option"),
                    ),
                ],
            ),
            (
                AuthConnType::Terminal,
                vec![
                    (msg(|m| m.set_terminal_action(TerminalAction::new())), None),
                    (
                        option_msg(|o| o.terminal_persistent = BoolOption::Yes.into()),
                        None,
                    ),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        msg(|m| m.set_file_action(FileAction::new())),
                        Some("file_action"),
                    ),
                    (
                        misc_msg(|m| m.set_toggle_privacy_mode(TogglePrivacyMode::new())),
                        Some("misc.toggle_privacy_mode"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                    (misc_msg(|m| m.set_chat_message(ChatMessage::new())), None),
                    (msg(|m| m.set_clipboard(Clipboard::new())), None),
                    (
                        msg(|m| m.set_multi_clipboards(MultiClipboards::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_virtual_display(ToggleVirtualDisplay::new())),
                        Some("misc.toggle_virtual_display"),
                    ),
                    (
                        misc_msg(|m| m.set_change_resolution(Resolution::new())),
                        Some("misc.change_resolution"),
                    ),
                    (
                        misc_msg(|m| m.set_change_display_resolution(DisplayResolution::new())),
                        Some("misc.change_display_resolution"),
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default());
                            o.disable_audio = BoolOption::Yes.into();
                        }),
                        Some("misc.option"),
                    ),
                ],
            ),
            (
                AuthConnType::ViewCamera,
                vec![
                    (
                        misc_msg(|m| m.set_switch_display(SwitchDisplay::new())),
                        None,
                    ),
                    (misc_msg(|m| m.set_chat_message(ChatMessage::new())), None),
                    (
                        msg(|m| m.set_voice_call_request(VoiceCallRequest::new())),
                        None,
                    ),
                    (msg(|m| m.set_audio_frame(AudioFrame::new())), None),
                    (
                        option_msg(|o| o.image_quality = ImageQuality::Balanced.into()),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_privacy_mode(TogglePrivacyMode::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_virtual_display(ToggleVirtualDisplay::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_change_resolution(Resolution::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_change_display_resolution(DisplayResolution::new())),
                        None,
                    ),
                    (msg(|m| m.set_mouse_event(MouseEvent::new())), None),
                    (
                        msg(|m| m.set_pointer_device_event(PointerDeviceEvent::new())),
                        None,
                    ),
                    (msg(|m| m.set_key_event(KeyEvent::new())), None),
                    (misc_msg(|m| m.set_client_record_status(true)), None),
                    (
                        msg(|m| m.set_file_response(FileResponse::new())),
                        Some("file_response"),
                    ),
                    (
                        msg(|m| m.set_terminal_action(TerminalAction::new())),
                        Some("terminal_action"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                ],
            ),
            (
                AuthConnType::Remote,
                vec![
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        None,
                    ),
                    (msg(|m| m.set_terminal_action(TerminalAction::new())), None),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        None,
                    ),
                ],
            ),
            (
                AuthConnType::PortForward,
                vec![
                    (msg(|m| m.set_test_delay(TestDelay::new())), None),
                    (misc_msg(|m| m.set_close_reason("closed".to_owned())), None),
                    (
                        msg(|m| m.set_file_action(FileAction::new())),
                        Some("file_action"),
                    ),
                    (
                        msg(|m| m.set_terminal_action(TerminalAction::new())),
                        Some("terminal_action"),
                    ),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                ],
            ),
        ];

        for (conn_type, messages) in cases {
            assert_scopes(conn_type, messages);
        }
    }

    #[test]
    fn session_scope_login_options_are_limited_to_authenticated_session_type() {
        let mut option = OptionMessage::new();
        option.image_quality = ImageQuality::Balanced.into();
        option.disable_audio = BoolOption::Yes.into();
        option.block_input = BoolOption::Yes.into();
        option.privacy_mode = BoolOption::Yes.into();

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::ViewCamera, &option);
        let scoped = scoped.unwrap();
        assert_eq!(violation, Some("login.option"));
        assert_eq!(
            scoped.image_quality.enum_value(),
            Ok(ImageQuality::Balanced)
        );
        assert_eq!(scoped.disable_audio.enum_value(), Ok(BoolOption::Yes));
        assert_eq!(scoped.block_input.enum_value(), Ok(BoolOption::NotSet));
        assert_eq!(scoped.privacy_mode.enum_value(), Ok(BoolOption::NotSet));

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::FileTransfer, &option);
        assert!(scoped.is_none());
        assert_eq!(violation, Some("login.option"));
    }

    #[test]
    fn session_scope_limited_render_noop_options_reject_mixed_fields() {
        for conn_type in [
            AuthConnType::FileTransfer,
            AuthConnType::Terminal,
            AuthConnType::PortForward,
        ] {
            let supported_decoding_only = option_msg(set_supported_decoding);
            assert_eq!(
                Connection::authorized_message_scope_violation(conn_type, &supported_decoding_only),
                None
            );

            let mixed_option = option_msg(|o| {
                set_supported_decoding(o);
                o.disable_audio = BoolOption::Yes.into();
            });
            assert_eq!(
                Connection::authorized_message_scope_violation(conn_type, &mixed_option),
                Some("misc.option")
            );
        }
    }

    #[test]
    fn session_scope_view_camera_options_keep_only_camera_fields() {
        let mut option = OptionMessage::new();
        option.image_quality = ImageQuality::Balanced.into();
        option.custom_image_quality = 80;
        option.custom_fps = 24;
        set_supported_decoding(&mut option);
        option.disable_audio = BoolOption::Yes.into();
        option.block_input = BoolOption::Yes.into();
        option.disable_clipboard = BoolOption::Yes.into();
        option.enable_file_transfer = BoolOption::Yes.into();
        option.terminal_persistent = BoolOption::Yes.into();

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::ViewCamera, &option);
        let scoped = scoped.unwrap();
        assert_eq!(violation, Some("login.option"));
        assert_eq!(
            scoped.image_quality.enum_value(),
            Ok(ImageQuality::Balanced)
        );
        assert_eq!(scoped.custom_image_quality, 80);
        assert_eq!(scoped.custom_fps, 24);
        assert!(scoped.supported_decoding.is_some());
        assert_eq!(scoped.disable_audio.enum_value(), Ok(BoolOption::Yes));
        assert_eq!(scoped.block_input.enum_value(), Ok(BoolOption::NotSet));
        assert_eq!(
            scoped.disable_clipboard.enum_value(),
            Ok(BoolOption::NotSet)
        );
        assert_eq!(
            scoped.enable_file_transfer.enum_value(),
            Ok(BoolOption::NotSet)
        );
        assert_eq!(
            scoped.terminal_persistent.enum_value(),
            Ok(BoolOption::NotSet)
        );
    }
}
