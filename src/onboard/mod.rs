//! Add a computer and quick support, the client half.
//!
//! An invite reaches the client as the name of the downloaded file
//! (Windows), as a `neodesk://join|support/...` link, as
//! `--join <link or code>` on the command line, or typed into the first
//! start screen. A join code makes this client a member of the server for
//! good (see [`join`]). A support code starts quick support mode: one
//! session, incoming only, nothing installed, with its own config folder and
//! its own IPC names, so an installed NeoDesk on the same computer is left
//! alone (see [`support`]).
//!
//! The UI reads [`state_json`] and calls [`redeem_join`], [`redeem_support`],
//! [`consent`] and [`end_support`]. In quick support a supporter's session
//! gets only what the person allowed ([`quick_support_allows`]), and the
//! files they send or take show in the state as it happens.

// Only the Flutter FFI calls the UI part of this module.
#![cfg_attr(not(feature = "flutter"), allow(dead_code))]

mod caller;
#[cfg_attr(not(windows), allow(dead_code))]
mod cli_output;
mod device_key;
mod feedback;
mod grants;
mod http;
pub(crate) mod install_file;
mod join;
pub(crate) mod join_rights;
mod link;
pub mod named_caller;
mod password_caller;
pub mod companion;
pub(crate) mod companion_id;
#[cfg(any(windows, test))]
pub(crate) mod companion_move;
pub(crate) mod companion_policy;
pub(crate) mod session_policy;
pub mod scam_guard;
mod support;
pub(crate) mod unattended;
pub(crate) mod unattended_off;
#[cfg(any(windows, test))]
pub mod update_file;

pub use caller::{caller_check_of, CallerCheck, Helper};
pub use unattended::{Outcome as UnattendedOutcome, Unattended};
pub use named_caller::NamedCaller;

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

use hbb_common::{
    config::{self, Config},
    log, password_security,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::core_main::CoreMainAction;
pub use grants::Grants;
pub use http::OnboardError;
pub use join::{DeviceIdentity, Joined, ServerSettings};
pub use link::{Console, Invite, Kind};

/// An HTTP client for the console, for the other modules of the crate.
pub(crate) async fn http_for(console: Console) -> Option<http::Http> {
    http::Http::new(console).await.ok()
}

/// Inherited by the processes a quick support process starts (connection
/// manager and the like), so they run in the same mode.
pub(crate) const QUICK_SUPPORT_ENV: &str = "NEODESK_QUICK_SUPPORT";
/// Names the config folder and the windows of quick support mode.
const QUICK_SUPPORT_APP_NAME: &str = "NeoDesk Quick Support";
/// Set once a quick support config folder has an ID of its own.
const OPTION_OWN_ID: &str = "neodesk-quick-support-id";
/// Config option with the console a join came from; a bare code goes there.
const OPTION_CONSOLE: &str = "neodesk-console";
/// How long after the last input event a supporter counts as using the computer.
const INPUT_ACTIVE_FOR_MS: i64 = 2_000;
/// The chat lines the state keeps.
const CHAT_LINES_KEPT: usize = 200;
/// The file lines the state keeps.
const FILE_LINES_KEPT: usize = 200;

static QUICK_SUPPORT: AtomicBool = AtomicBool::new(false);
static LAST_INPUT_MS: AtomicI64 = AtomicI64::new(0);
/// The offer to keep the app runs its install (A277).
static COMPANION_INSTALLING: AtomicBool = AtomicBool::new(false);
/// The client's own name, before quick support mode renames the app.
static FULL_APP_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// The argument the offer's install starts this program with.
const INSTALL_COMPANION_ARG: &str = "--install-companion";
/// The same argument of a version before the rename.
const INSTALL_COMPANION_ARG_OLD: &str = "--install-receiver";
/// After its request: the install asks the administrator about the server.
#[cfg_attr(not(windows), allow(dead_code))]
const ASK_ARG: &str = "--ask";
/// The exit code of [`INSTALL_COMPANION_ARG`] after a No to Windows' prompt.
#[cfg_attr(not(windows), allow(dead_code))]
const INSTALL_DECLINED: i32 = 2;
/// The one after a No to the question about the server.
#[cfg(windows)]
const INSTALL_SERVER_DECLINED: i32 = 3;

/// Where onboarding stands, as the UI shows it. The names are the ones of
/// the UI's `OnboardingPhase`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    #[default]
    NotSetUp,
    Joining,
    Joined,
    JoinFailed,
    SupportWaiting,
    SupportConsent,
    SupportConnecting,
    SupportInSession,
    SupportEnded,
    SupportExpired,
}

/// The state the UI reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub phase: Phase,
    /// The console's host.
    pub server: Option<String>,
    pub supporter_name: Option<String>,
    pub company: Option<String>,
    /// An [`OnboardError::code`], or "declined".
    pub error: Option<String>,
    /// The error in plain words, with the server's reason when it gave one.
    pub error_text: Option<String>,
    /// The server's own words when it refused this computer.
    pub error_reason: Option<String>,
    /// While joining: 0 checks the invite, 1 takes over the settings, 2 hands
    /// the device token to the service.
    pub join_step: u8,
    /// After a join: this computer's ID, and the name and folder the invite
    /// gave it.
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub folder_id: Option<i64>,
    /// The link or code being redeemed, for Try again.
    pub link: Option<String>,
    /// The quick support file this app was started from (Windows).
    pub file_name: Option<String>,
    /// The chat with the supporter in a quick support session, oldest first.
    pub messages: Vec<ChatLine>,
    /// While the supporter's connection waits for the person to accept in
    /// the connection manager: the name it gave. The quick support window
    /// then says so instead of "has not connected yet".
    pub asking: Option<String>,
    /// What the supporter sent to this computer or took from it in a quick
    /// support session, oldest first.
    pub files: Vec<FileLine>,
    /// When the supporter's first session in this quick support began, and
    /// when quick support ended after it. Milliseconds since 1970.
    pub session_started: Option<i64>,
    pub session_ended: Option<i64>,
    /// The console's feedback questions for the end screen, empty when it
    /// asks none (see [`feedback`]).
    pub feedback: Vec<Value>,
    /// "sending", "sent" or "failed" once the person sent their answers.
    pub feedback_state: Option<String>,
}

/// A file transfer of a quick support session, as it started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileLine {
    /// The supporter sent it to this computer; otherwise they took it.
    pub to_this_computer: bool,
    /// The file or folder on this computer.
    pub path: String,
    /// The file's name when it is one file, else empty.
    pub name: String,
    pub count: usize,
    /// Bytes in all.
    pub size: i64,
    /// Milliseconds since 1970.
    pub time: i64,
}

impl FileLine {
    fn of(to_this_computer: bool, path: &str, files: &[(String, i64)]) -> Self {
        let name = match files {
            [(name, _)] if !name.is_empty() => name.clone(),
            [_] => path
                .rsplit(['/', '\\'])
                .find(|part| !part.is_empty())
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        };
        Self {
            to_this_computer,
            path: path.to_owned(),
            name,
            count: files.len(),
            size: files.iter().map(|(_, size)| (*size).max(0)).sum(),
            time: hbb_common::get_time(),
        }
    }
}

/// A chat line of a quick support session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatLine {
    pub from_supporter: bool,
    pub text: String,
    /// Milliseconds since 1970.
    pub time: i64,
}

impl State {
    fn add_chat(&mut self, from_supporter: bool, text: String) {
        self.messages.push(ChatLine {
            from_supporter,
            text,
            time: hbb_common::get_time(),
        });
        if self.messages.len() > CHAT_LINES_KEPT {
            self.messages.remove(0);
        }
    }

    fn add_file(&mut self, line: FileLine) {
        self.files.push(line);
        if self.files.len() > FILE_LINES_KEPT {
            self.files.remove(0);
        }
    }

    /// Records `err` as the error, in code and words.
    pub fn fail(&mut self, err: &OnboardError) {
        let server = self.server.clone().unwrap_or_default();
        self.error = Some(err.code().to_owned());
        self.error_text = Some(err.message(&server));
        self.error_reason = match err {
            OnboardError::Refused(reason) if !reason.trim().is_empty() => {
                Some(reason.trim().to_owned())
            }
            _ => None,
        };
    }

    pub fn clear_error(&mut self) {
        self.error = None;
        self.error_text = None;
        self.error_reason = None;
    }
}

/// The state shared between a running flow and the UI.
#[derive(Clone, Default)]
pub struct SharedState(Arc<Mutex<State>>);

impl SharedState {
    pub fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.0.lock().unwrap());
    }

    pub fn get(&self) -> State {
        self.0.lock().unwrap().clone()
    }
}

lazy_static::lazy_static! {
    static ref STATE: SharedState = SharedState::default();
    static ref PENDING: Mutex<Option<Invite>> = Mutex::new(None);
    static ref SUPPORT: Mutex<Option<mpsc::Sender<support::Command>>> = Mutex::new(None);
    static ref JOINING: Mutex<Option<String>> = Mutex::new(None);
    static ref GRANTS: Mutex<Grants> = Mutex::new(Grants::default());
    /// What the app installs when the person keeps it after quick support:
    /// the Companion of the session's server with the session's admission.
    static ref OFFER: Mutex<Option<Offer>> = Mutex::new(None);
    /// Why the last Install didn't, in the person's language; empty otherwise.
    static ref COMPANION_NOT_INSTALLED: Mutex<String> = Mutex::new(String::new());
}

/// True in a quick support process.
pub fn is_quick_support() -> bool {
    QUICK_SUPPORT.load(Ordering::Relaxed)
}

/// True while a supporter's session follows quick support's rules: in a
/// quick support process, and while the installed Companion's service runs
/// a support session ([`companion`]).
pub fn in_support_session() -> bool {
    is_quick_support() || companion::SESSION.load(Ordering::Relaxed)
}

/// The key of the signed client config (custom.txt or the config compiled
/// in) that makes this client the Companion: the app on a supported
/// computer with one home window (Get help, Messages, My tickets) and no
/// settings or outgoing connections. The Companion MSI writes it too
/// (lead/receiver-app/MSI-CONTRACT.md).
const COMPANION_KEY: &str = "companion";
/// The same key before the rename. Still read: configs and install-time
/// files written before carry it, and the server writes both.
const COMPANION_KEY_OLD: &str = "receiver";
/// A debug build turns Companion mode on with NEODESK_COMPANION=1, to run
/// and test it without a signed config.
const COMPANION_ENV: &str = "NEODESK_COMPANION";
/// The same variable before the rename.
const COMPANION_ENV_OLD: &str = "NEODESK_RECEIVER";

/// True in the installed Companion: `companion=Y` of its install-time file
/// ([`install_file`]), which only the Companion's MSI and its Install write,
/// into the app's folder under Program Files, and on a Mac the background
/// service's install, where only root writes (platform/macos/managed_file.rs),
/// or of a signed config. The
/// rules of a computer its organization manages follow this, not
/// [`is_companion_package`]: the relay-only rule, unattended access (A279),
/// the device policy and the uninstall block, the support sessions in the
/// service. A quick support process started from it (Get help) is quick
/// support, not the Companion.
pub fn is_installed_companion() -> bool {
    let hard = config::HARD_SETTINGS.read().unwrap();
    companion_mode(
        companion_value(&hard),
        companion_env().as_deref(),
        cfg!(debug_assertions),
        is_quick_support(),
    )
}

/// The installed Companion while its server waits for the word of an
/// administrator of this computer (server_rights.rs): a setup file's invite
/// made it, and its rules, Get help and the support links are there. What the
/// server may do without the person isn't: unattended access, a password of the
/// console, tasks and commands.
pub fn waits_for_administrator() -> bool {
    waits_in(&Config::get_options())
}

/// [`waits_for_administrator`] by the service's `options`, as the window has
/// them.
pub fn waits_in(options: &HashMap<String, String>) -> bool {
    is_installed_companion() && companion::invited().is_some() && !crate::server_rights::granted_in(options)
}

/// The installed Companion whose server may do all it is there for
/// ([`waits_for_administrator`]). [`is_installed_companion`] asks for the rules
/// alone.
pub fn is_allowed_companion() -> bool {
    is_installed_companion() && !waits_for_administrator()
}

/// True when this program is the Companion's package: the installed
/// Companion, and the generic Companion build or an embedded build of the
/// console started without installing it (the program .exe, the portable
/// zip, the app from the dmg, the Linux tar.gz), or installed on Linux,
/// where nothing adds `companion=Y`, and on a Mac nobody lets a server
/// manage. It opens the Companion's home window and its tray menu, and
/// gives no way in but the person's click. What only an installed,
/// managed computer does follows [`is_installed_companion`]. A quick
/// support process started from it is quick support, not the Companion.
pub fn is_companion_package() -> bool {
    companion_package(is_installed_companion(), companion_build(), is_quick_support())
}

/// Whether this build is the Companion's package by itself
/// ([`companion_policy::companion_build`]): the generic Companion build or
/// an embedded build of the console. A test sets it for its own thread
/// ([`GENERIC_BUILD_FOR_TEST`]).
fn companion_build() -> bool {
    #[cfg(test)]
    if let Some(generic) = GENERIC_BUILD_FOR_TEST.with(std::cell::Cell::get) {
        return generic;
    }
    companion_policy::companion_build(
        crate::common::is_generic_support_client(),
        crate::common::has_embedded_support_config(),
    )
}

#[cfg(test)]
thread_local! {
    /// The generic build for the tests on this thread; None is the build's.
    pub(crate) static GENERIC_BUILD_FOR_TEST: std::cell::Cell<Option<bool>> =
        std::cell::Cell::new(None);
}

/// [`is_companion_package`] for whether this is the installed Companion,
/// a Companion build ([`companion_build`]), and quick support.
fn companion_package(installed: bool, companion_build: bool, quick: bool) -> bool {
    !quick && (installed || companion_build)
}

/// The config's Companion value: `companion`, or `receiver` of a config
/// from before the rename.
fn companion_value(hard: &std::collections::HashMap<String, String>) -> Option<&str> {
    let new = hard.get(COMPANION_KEY).map(String::as_str);
    let old = hard.get(COMPANION_KEY_OLD).map(String::as_str);
    if is_yes(new) {
        new
    } else {
        old.or(new)
    }
}

/// NEODESK_COMPANION, or NEODESK_RECEIVER when it is not set.
fn companion_env() -> Option<String> {
    std::env::var(COMPANION_ENV)
        .or_else(|_| std::env::var(COMPANION_ENV_OLD))
        .ok()
}

fn is_yes(value: Option<&str>) -> bool {
    value.map_or(false, |v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("y") || v == "1"
    })
}

/// Companion mode for the config's Companion value, the NEODESK_COMPANION
/// variable, whether this is a debug build and whether this process is
/// quick support.
fn companion_mode(config: Option<&str>, env: Option<&str>, debug: bool, quick: bool) -> bool {
    if quick {
        return false;
    }
    is_yes(config) || (debug && is_yes(env))
}

/// What a process of this app starts as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartMode {
    /// NeoDesk Desktop: makes connections and takes them.
    Desktop,
    /// Desktop's outgoing-only mode (`conn-type` outgoing).
    OutgoingOnly,
    /// An app that only takes connections, without the Companion's home
    /// window (`conn-type` incoming): incoming-only bundles, such as the
    /// console's embedded builds before an MSI installed them.
    IncomingOnly,
    /// The Companion's home window: the generic Companion build, installed
    /// or not, and the installed Companion (`companion=Y`, or `receiver=Y`
    /// of a config from before the rename).
    Companion,
    /// A quick support session: started from a quick support file or link.
    QuickSupport,
}

/// What decides the mode a process starts in.
pub(crate) struct StartFacts<'a> {
    /// The program's path as it was started (argv[0]).
    pub exe: Option<&'a str>,
    /// The file name the portable packer passes on (Windows).
    pub packed: Option<&'a str>,
    /// The arguments after the program.
    pub args: &'a [String],
    /// NEODESK_QUICK_SUPPORT=1: a quick support process started this one.
    pub quick_env: bool,
    /// The hard settings of the signed config and the install-time file.
    pub hard: &'a std::collections::HashMap<String, String>,
    /// NEODESK_COMPANION (debug builds only).
    pub companion_env: Option<&'a str>,
    pub debug: bool,
    /// A Companion build ([`companion_build`]): the generic build or an
    /// embedded build of the console, the Companion's package also before
    /// anything installed it.
    pub companion_build: bool,
    /// File names carry invites on Windows only.
    pub windows: bool,
    /// Whether the installed Companion runs this support invite itself: a
    /// link of its own server.
    pub companion_takes: &'a dyn Fn(&Invite) -> bool,
}

/// The mode a process starts in, with the invite it was started with and
/// the name of the invite's file.
pub(crate) fn start_mode(facts: &StartFacts) -> (StartMode, Option<Invite>, Option<String>) {
    let config_mode = |quick: bool| {
        if quick {
            return StartMode::QuickSupport;
        }
        let companion_value = companion_value(facts.hard);
        if companion_mode(companion_value, facts.companion_env, facts.debug, false)
            || facts.companion_build
        {
            return StartMode::Companion;
        }
        match facts.hard.get("conn-type").map(|v| v.trim()) {
            Some("incoming") => StartMode::IncomingOnly,
            Some("outgoing") => StartMode::OutgoingOnly,
            _ => StartMode::Desktop,
        }
    };
    // The offer's install runs as the app itself, not as quick support
    if matches!(
        facts.args.first().map(String::as_str),
        Some(INSTALL_COMPANION_ARG | INSTALL_COMPANION_ARG_OLD)
    ) {
        return (config_mode(false), None, None);
    }
    let started = started_file(facts.exe, facts.packed);
    let mut pending = None;
    if facts.windows {
        if let Some(exe) = started {
            pending = link::parse_file_name(exe);
        }
    }
    let file_name = pending
        .as_ref()
        .and(started)
        .map(|exe| exe.rsplit(['/', '\\']).next().unwrap_or(exe).to_owned());
    if let Some(text) = invite_argument(facts.args) {
        match link::parse(text) {
            Ok(invite) if facts.args[0] == "--join" || invite.kind == Some(Kind::Support) => {
                pending = Some(invite)
            }
            _ => {}
        }
    }
    // The installed Companion runs a support link of its own server with
    // its own ID, in its service (companion.rs)
    let companion_link = pending.as_ref().map_or(false, |invite| {
        invite.kind == Some(Kind::Support) && (facts.companion_takes)(invite)
    });
    let quick = (facts.quick_env && !started_by_the_person(facts.args, facts.windows))
        || (!companion_link
            && pending.as_ref().map_or(false, |invite| invite.kind == Some(Kind::Support)));
    (config_mode(quick), pending, file_name)
}

/// Whether the person or another program started this process, and not quick
/// support: quick support gives its processes a switch such as `--cm`, never a
/// link alone, and on Windows never nothing. A browser that quick support
/// opened passes NEODESK_QUICK_SUPPORT on to what is started from it.
fn started_by_the_person(args: &[String], windows: bool) -> bool {
    match args {
        [] => windows,
        [arg] => crate::common::is_supported_uni_link(arg),
        _ => false,
    }
}

/// The IPC path a quick support process uses instead of `path`: the same
/// name under `neodesk-qs` instead of `neodesk`.
pub fn namespaced_ipc_path(path: &str) -> String {
    path.replacen(config::EXE_NAME, &format!("{}-qs", config::EXE_NAME), 1)
}

/// The `--join` value, or a support link as the only argument.
fn invite_argument(args: &[String]) -> Option<&str> {
    match args {
        [flag, value, ..] if flag == "--join" => Some(value.as_str()),
        [value] if crate::common::is_supported_uni_link(value) => Some(value.as_str()),
        _ => None,
    }
}

/// The file the person started: the packed exe whose name the portable
/// packer passes on, or else this exe.
fn started_file<'a>(exe: Option<&'a str>, packed: Option<&'a str>) -> Option<&'a str> {
    packed.filter(|name| !name.trim().is_empty()).or(exe)
}

fn packed_file_name() -> Option<String> {
    #[cfg(windows)]
    return std::env::var(crate::common::PORTABLE_APPNAME_RUNTIME_ENV_KEY).ok();
    #[cfg(not(windows))]
    None
}

/// Decides the mode of this process from its file name, its arguments and
/// what its parent passed on. Runs before anything reads the config, since
/// quick support mode has its own config folder.
pub fn init_process_mode() {
    let args: Vec<String> = std::env::args().collect();
    // The offer's install runs as the client itself, not as quick support
    if matches!(
        args.get(1).map(String::as_str),
        Some(INSTALL_COMPANION_ARG | INSTALL_COMPANION_ARG_OLD)
    ) {
        return;
    }
    let packed = packed_file_name();
    let hard = config::HARD_SETTINGS.read().unwrap().clone();
    let env = companion_env();
    let companion_takes = |invite: &Invite| {
        companion::installed()
            && invite
                .console
                .as_ref()
                .map_or(false, |c| companion::takes_link_of(&c.host_port()))
    };
    let (mode, pending, file_name) = start_mode(&StartFacts {
        exe: args.first().map(String::as_str),
        packed: packed.as_deref(),
        args: args.get(1..).unwrap_or(&[]),
        quick_env: std::env::var(QUICK_SUPPORT_ENV).map_or(false, |v| v == "1"),
        hard: &hard,
        companion_env: env.as_deref(),
        debug: cfg!(debug_assertions),
        companion_build: companion_build(),
        windows: cfg!(windows),
        companion_takes: &companion_takes,
    });
    let quick = mode == StartMode::QuickSupport;
    if quick {
        enter_quick_support_mode();
    } else if mode == StartMode::Companion {
        // The Companion takes connections and never makes one
        config::HARD_SETTINGS
            .write()
            .unwrap()
            .insert("conn-type".to_owned(), "incoming".to_owned());
    }
    if let Some(invite) = &pending {
        STATE.update(|s| {
            s.server = invite.console.as_ref().map(|c| c.host.clone());
            s.link = invite.deep_link();
            s.file_name = file_name;
            if quick {
                s.phase = Phase::SupportConnecting;
            }
        });
    }
    *PENDING.lock().unwrap() = pending;
}

fn enter_quick_support_mode() {
    companion::forget_install_file();
    FULL_APP_NAME.get_or_init(crate::get_app_name);
    std::env::set_var(QUICK_SUPPORT_ENV, "1");
    *config::APP_NAME.write().unwrap() = QUICK_SUPPORT_APP_NAME.to_owned();
    keep_quick_support_settings(&mut config::HARD_SETTINGS.write().unwrap());
    QUICK_SUPPORT.store(true, Ordering::Relaxed);
    use_own_id();
}

/// The hard settings of a quick support process: incoming only, nothing
/// installed.
fn keep_quick_support_settings(hard: &mut std::collections::HashMap<String, String>) {
    hard.insert("conn-type".to_owned(), "incoming".to_owned());
    hard.insert("disable-installation".to_owned(), "Y".to_owned());
}

/// Takes the app name of a signed client config (custom.txt, the config
/// compiled in, the generic Companion's). The UI loads that config again
/// once the process runs; in a quick support process the name only becomes
/// the app's own name (for the offer's install) and the process keeps the
/// name of quick support's config folder, so it never reads or writes the
/// config of an app installed on this computer.
pub(crate) fn take_config_app_name(name: &str) {
    take_config_app_name_in(name, is_quick_support(), &config::APP_NAME, &FULL_APP_NAME);
}

/// After a signed client config was loaded again: a quick support process
/// keeps its own hard settings over the config's.
pub(crate) fn keep_quick_support_mode() {
    if is_quick_support() {
        keep_quick_support_settings(&mut config::HARD_SETTINGS.write().unwrap());
    }
}

fn take_config_app_name_in(
    name: &str,
    quick: bool,
    app_name: &std::sync::RwLock<String>,
    full: &std::sync::OnceLock<String>,
) {
    if quick {
        full.get_or_init(|| name.to_owned());
    } else {
        *app_name.write().unwrap() = name.to_owned();
    }
}

/// Gives the quick support config an ID of its own. The ID a client derives
/// from the machine is the one an installed NeoDesk on this computer has.
fn use_own_id() {
    use hbb_common::rand::Rng;
    if Config::get_option(OPTION_OWN_ID) == "Y" {
        return;
    }
    let id = hbb_common::rand::thread_rng()
        .gen_range(100_000_000..1_000_000_000u32)
        .to_string();
    Config::set_id(&id);
    Config::set_option(OPTION_OWN_ID.to_owned(), "Y".to_owned());
}

/// Set to Desktop's ID when the Companion took its own ID instead
/// ([`settle_companion_id`]): its server may know the device by the old
/// one, and the rendezvous mediator asks it to move the device once.
pub const OPTION_COMPANION_MOVED_FROM: &str = "neodesk-companion-id-moved-from";

/// Gives the Companion an ID of its own next to NeoDesk Desktop
/// (neodeskapp/neodesk#616, [`companion_id`]). Runs in the process that
/// keeps the device's config, before anything registers it.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn settle_companion_id() {
    if !is_companion_package() || !Config::holds_secrets() || Config::secrets_in_memory() {
        return;
    }
    let mac = match hbb_common::mac_address::get_mac_address() {
        Ok(Some(mac)) => Some(mac.bytes()),
        _ => None,
    };
    let stored = Config::get_id();
    // A config with a key pair ran and may be known by its ID
    let registered = !Config::get().is_empty();
    let desktop = desktop_installed();
    if let companion_id::Choice::Take { id, moved_from } =
        companion_id::choose(&stored, registered, mac.as_ref(), desktop)
    {
        log::info!(
            "The Companion takes its own ID {id} instead of {stored} (Desktop installed: {desktop})"
        );
        Config::set_id(&id);
        Config::set_key_confirmed(false);
        if let Some(from) = moved_from {
            Config::set_option(OPTION_COMPANION_MOVED_FROM.to_owned(), from);
        }
    }
}

/// Of the installed Desktop bundles `present`, whether any is a real Desktop.
/// A Support Agent that upgrades in place sits in Desktop's old bundle, so when
/// `support_agent` names that bundle it does not count; a bundle that can't be
/// told apart counts as a Desktop, as before.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn a_present_bundle_is_a_desktop(present: &[String], support_agent: Option<&str>) -> bool {
    present
        .iter()
        .any(|app| Some(app.as_str()) != support_agent)
}

/// Whether NeoDesk Desktop, or NeoDesk Client before the rename, is
/// installed on this computer.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn desktop_installed() -> bool {
    const DESKTOP: &str = "NeoDesk Desktop";
    let mut names = vec![DESKTOP];
    names.extend(config::app_rename::old_app_name(DESKTOP));
    #[cfg(windows)]
    // A Support Agent installs under its own name ("NeoDesk Support Agent"),
    // never Desktop's old "NeoDesk Client", so a folder here is a Desktop.
    return names
        .iter()
        .any(|name| crate::platform::windows::install_exe_of(name).exists());
    #[cfg(target_os = "macos")]
    {
        let present: Vec<String> = names
            .iter()
            .map(|name| format!("/Applications/{name}.app"))
            .filter(|app| std::path::Path::new(app).exists())
            .collect();
        // A Support Agent that upgrades in place is installed under Desktop's
        // old bundle. Its daemon plist names the product in its log path, which
        // tells it apart from a real Desktop (#597); without
        // such a plist the bundle counts as a Desktop, as before.
        use crate::platform::macos::job_names;
        let plists = [
            format!("/Library/LaunchDaemons/{}_service.plist", crate::get_full_name()),
            job_names::daemon_plist(&job_names::stem(config::EXE_NAME, is_companion_package())),
            job_names::daemon_plist(&job_names::stem(config::EXE_NAME, false)),
        ];
        return a_present_bundle_is_a_desktop(&present, job_names::old_support_agent(&plists));
    }
    #[cfg(target_os = "linux")]
    {
        // Desktop's packages install its service. The Companion's tar.gz
        // holds the same files, so a Companion installed from it is the
        // only NeoDesk on the computer.
        let _ = names;
        let service = format!("{}.service", config::EXE_NAME);
        return !crate::platform::linux::is_installed()
            && ["/etc/systemd/system", "/usr/lib/systemd/system", "/lib/systemd/system"]
                .iter()
                .any(|dir| std::path::Path::new(dir).join(&service).is_file());
    }
    #[allow(unreachable_code)]
    false
}

/// True for a Windows setup file that carries a join code, so double-clicking
/// it shows the install page like `...install.exe`.
pub fn is_setup_file(exe: &str) -> bool {
    let packed = packed_file_name();
    let exe = started_file(Some(exe), packed.as_deref()).unwrap_or(exe);
    !is_quick_support()
        && link::parse_file_name(exe).map_or(false, |invite| invite.kind == Some(Kind::Join))
}

/// The `neodesk://join/...` link of the setup file's invite, which the
/// installer hands to the installed client when it starts it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn pending_join_deep_link() -> Option<String> {
    let pending = PENDING.lock().unwrap();
    let invite = pending.as_ref()?;
    if invite.kind != Some(Kind::Join) {
        return None;
    }
    invite.deep_link()
}

/// The install-time file the installer of a setup file with a join invite
/// writes. Desktop's (neodeskapp/neodesk#437) has the invite's server, as its
/// MSI writes SERVER=: the installer runs as administrator, so the computer
/// moves to that server with the install, and the join that follows asks for
/// no Unlock. The Companion's says that an invite made it
/// ([`install_file::InstallFile::invited`]). None without a join invite.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn setup_file_install_file() -> Option<install_file::InstallFile> {
    let pending = PENDING.lock().unwrap();
    invite_install_file(pending.as_ref()?, is_companion_package())
}

/// The install-time file an install of this program writes
/// ([`install_file::for_install`]): a Companion build's own server with
/// companion=Y, what Install in its window writes, so `--silent-install`
/// of an embedded build makes the managed Companion; otherwise a setup
/// file's join invite ([`setup_file_install_file`]). `installed`: the file of
/// the app that is installed already, Some(None) when it has none.
/// `left_over`: only its folder is there. An install that runs with the
/// service's settings takes the server in them when it is allowed there.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn install_time_file(
    installed: Option<Option<install_file::InstallFile>>,
    left_over: bool,
) -> Option<install_file::InstallFile> {
    let service = runs_as_service();
    install_file::for_install(
        is_companion_package(),
        install_file::Sources {
            built_in: built_in_install_file(),
            invite: setup_file_install_file(),
            installed,
            left_over,
            own: if service { allowed_install_file() } else { own_install_file() },
        },
    )
}

/// The server compiled into an embedded build of the console, as its
/// install-time file.
fn built_in_install_file() -> Option<install_file::InstallFile> {
    crate::common::has_embedded_support_config()
        .then(own_install_file)
        .flatten()
}

/// The install-time file the background service's install on a Mac writes
/// (platform/macos/managed_file.rs): the server that may manage the
/// computer from then on, also as root.
///
/// The server compiled into an embedded build counts always. Any other
/// comes from the person's settings, so it takes an administrator who reads
/// its name in the password prompt, and https, which proves that the server
/// of that name holds the key. Not one that was joined over plain HTTP. Run
/// as root (`as_root`), as a device management system's script does, nobody
/// reads a prompt: the script names the server itself
/// (`--install-service server=... key=...`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn mac_managed_file(as_root: bool) -> Option<install_file::InstallFile> {
    if !is_companion_package() {
        return None;
    }
    let of = |get: &dyn Fn(&str) -> String| {
        let server = get(config::keys::OPTION_CUSTOM_RENDEZVOUS_SERVER);
        own_install_file_of(
            &server,
            &get(config::keys::OPTION_KEY),
            &crate::common::get_api_server(get(config::keys::OPTION_API_SERVER), server.clone()),
            &get(OPTION_CONSOLE),
        )
    };
    let compiled_in = crate::common::has_embedded_support_config()
        .then(|| {
            let fixed = config::OVERWRITE_SETTINGS.read().unwrap().clone();
            of(&|key| fixed.get(key).cloned().unwrap_or_default())
        })
        .flatten();
    compiled_in.or_else(|| {
        (!as_root)
            .then(|| of(&|key| Config::get_option(key)))
            .flatten()
            // An answer over plain HTTP can name any https address
            .filter(|file| file.api.starts_with("https://") && !crate::server_rights::came_over_http(&file.key))
    })
    .and_then(|file| mac_managed_plain(file).ok())
}

/// The service's install-time file for a Linux Desktop that joined as root,
/// marked `product=desktop` so NeoDesk Headless never takes it. It carries
/// the server, its key and address, never a token: it is world-readable
/// (every app process reads the fixed server) and the token goes to the
/// service another way.
#[cfg(target_os = "linux")]
fn desktop_managed_file(joined: &join::Joined) -> install_file::InstallFile {
    let api = crate::get_api_server(
        joined.server.api_server.clone(),
        joined.server.id_server.clone(),
    );
    install_file::InstallFile {
        product: install_file::PRODUCT_DESKTOP.to_owned(),
        server: joined.server.id_server.clone(),
        key: joined.server.key.clone(),
        api: crate::root_channel::plain_api(&api).unwrap_or(api),
        console: joined.console.clone(),
        ..Default::default()
    }
}

/// A Desktop `--join` run as root on Linux writes that file to
/// /etc/neodesk/neodesk-install.txt, so the root service manages this
/// computer from then on, also after a restart with nobody signed in
/// (root_channel.rs). It replaces whatever was there, a Headless file too.
/// A `--join` that is not root changes nothing here: the person just joins.
#[cfg(target_os = "linux")]
fn write_desktop_managed_file(joined: &join::Joined) -> Result<(), OnboardError> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if crate::headless::ENABLED || !crate::core_main::is_root() {
        return Ok(());
    }
    let path = crate::headless::install_file_path();
    let dir = path.parent().unwrap_or(std::path::Path::new("/etc/neodesk")).to_owned();
    let text = desktop_managed_file(joined).render();
    // The folder has to be root's own, or the service never reads the file we
    // write (it takes the file only while root alone can change every folder
    // above it). Say so and stop here, rather than leave a file that never
    // counts.
    std::fs::create_dir_all(&dir)
        .map_err(|err| OnboardError::NotSaved(format!("could not make {}: {err}", dir.display())))?;
    {
        use std::os::unix::fs::MetadataExt;
        if std::fs::metadata(&dir).map(|m| m.uid()).unwrap_or(1) != 0 {
            return Err(OnboardError::NotSaved(format!(
                "{} is not root's, so the service would never read the managed file. \
                 Make the folder root's, then join again.",
                dir.display(),
            )));
        }
    }
    let write = || -> std::io::Result<()> {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
        let tmp = dir.join(".neodesk-install.txt.new");
        let mut file =
            std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o644).open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        // The umask can't narrow or widen it; every app process reads it
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(&tmp, &path)
    };
    write().map_err(|err| OnboardError::NotSaved(format!("could not write {}: {err}", path.display())))?;
    log::info!("this desktop is now managed by its server; the root service takes its work");
    Ok(())
}

/// `file` with its API address as the requests use it, which is what an
/// administrator reads in the prompt ([`mac_managed_hosts`]). Err for an
/// address that reads as another one.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn mac_managed_plain(
    mut file: install_file::InstallFile,
) -> Result<install_file::InstallFile, &'static str> {
    file.api = file.api_or_default();
    let plain = mac_managed_hosts(&file).and_then(|_| {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return crate::root_channel::plain_api(&file.api);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return None::<String>;
    });
    file.api = plain.ok_or("The server's address has to be plain, such as https://desk.example.com")?;
    Ok(file)
}

/// Every host of the server in `file` that this computer connects to.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn mac_managed_hosts(file: &install_file::InstallFile) -> Option<String> {
    crate::server_rights::Shown::named(&file.server, &file.api, &file.key)?.hosts()
}

/// The install-time file `--update` adds to an install folder that has
/// none ([`install_file::for_update`]): the server compiled in, or the one in
/// the service's own settings, which the service's update reads, when it is
/// allowed there. Another account's settings don't say which server the
/// computer has.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn update_install_file(msi: bool, has_file: bool) -> Option<install_file::InstallFile> {
    install_file::for_update(is_companion_package(), msi, has_file, update_server(runs_as_service()))
}

/// Whether this process has the settings of the service on Windows.
fn runs_as_service() -> bool {
    #[cfg(test)]
    if let Some(service) = TEST_SERVICE.with(|cell| cell.get()) {
        return service;
    }
    #[cfg(windows)]
    return crate::platform::is_root();
    #[cfg(not(windows))]
    return false;
}

#[cfg(test)]
thread_local! {
    static TEST_SERVICE: std::cell::Cell<Option<bool>> = std::cell::Cell::new(None);
}

/// [`own_install_file`] of the service's settings, when the server in them is
/// allowed there.
fn allowed_install_file() -> Option<install_file::InstallFile> {
    crate::server_rights::allowed_by_note().then(own_install_file).flatten()
}

/// The server an update writes into the install-time file. `service`: the update
/// runs with the service's settings.
#[cfg_attr(not(windows), allow(dead_code))]
fn update_server(service: bool) -> Option<install_file::InstallFile> {
    built_in_install_file().or_else(|| service.then(allowed_install_file).flatten())
}

/// [`setup_file_install_file`] for `invite`: the console's host as the ID
/// server, the console as the API and the console. The join fills in the
/// rest. The Companion's names no server: nobody has joined one yet.
fn invite_install_file(invite: &Invite, companion: bool) -> Option<install_file::InstallFile> {
    if invite.kind != Some(Kind::Join) {
        return None;
    }
    let console = invite.console.as_ref()?;
    if companion {
        return Some(install_file::InstallFile {
            companion: true,
            invited: uuid::Uuid::new_v4().simple().to_string(),
            ..Default::default()
        });
    }
    let host = if console.host.contains(':') {
        format!("[{}]", console.host)
    } else {
        console.host.clone()
    };
    Some(install_file::InstallFile {
        server: host,
        api: console.base(),
        console: console.base(),
        ..Default::default()
    })
}

/// Starts what the file name asked for, once the server runs: a quick
/// support session, or a join when the client runs without installing.
pub fn start_pending() {
    let Some(invite) = PENDING.lock().unwrap().clone() else {
        return;
    };
    let Some(console) = invite.console.clone() else {
        return;
    };
    match invite.kind {
        Some(Kind::Support) if is_quick_support() => start_support(console, invite.code),
        Some(Kind::Join) if !is_quick_support() => {
            std::thread::spawn(move || {
                let _ = join_now(Some(console), &invite.code);
            });
        }
        _ => {}
    }
}

/// Records that a supporter's input arrived.
#[inline]
pub fn note_input() {
    LAST_INPUT_MS.store(hbb_common::get_time(), Ordering::Relaxed);
}

fn input_active() -> bool {
    let last = LAST_INPUT_MS.load(Ordering::Relaxed);
    last > 0 && hbb_common::get_time() - last < INPUT_ACTIVE_FOR_MS
}

/// True while a supporter has a file transfer session open on this
/// computer in quick support.
fn files_open() -> bool {
    in_support_session()
        && crate::server::AUTHED_CONNS
            .lock()
            .unwrap()
            .iter()
            .any(|conn| conn.conn_type == crate::server::AuthConnType::FileTransfer)
}

/// Whether a supporter's session may have the permission of the `enable-*`
/// option `option`: in quick support only what the person allowed, always
/// otherwise. The connection asks before it gives a permission.
pub fn quick_support_allows(option: &str) -> bool {
    !in_support_session() || GRANTS.lock().unwrap().allow(option)
}

/// Whether the organization's policy leaves the feature of the client
/// option `option` (`enable-file-transfer` and the rest) to the computer
/// in a session that starts now; false when it switched the feature off
/// ([`session_policy`]).
pub fn org_policy_allows(option: &str) -> bool {
    companion::session_rules().allows(option)
}

/// Whether the organization's policy lets the connection manager's switch
/// `name` ("file", "clipboard", "audio", "recording") turn its feature on.
pub fn org_policy_allows_switch(name: &str) -> bool {
    companion::session_rules().allows_switch(name)
}

/// Whether the organization has rules about IP ranges.
pub fn org_policy_has_ip_rules() -> bool {
    let rules = companion::session_rules();
    rules.ranges.is_some() || rules.blocked.map_or(true, |blocked| !blocked.is_empty())
}

/// Why the organization's IP ranges keep a connection from `ip` out, None
/// when they don't.
pub fn org_policy_refuses_ip(ip: std::net::IpAddr) -> Option<crate::server::ip_lists::Refused> {
    use crate::server::ip_lists::Refused;
    let rules = companion::session_rules();
    if rules.blocks_ip(ip) {
        Some(Refused::Blocked)
    } else {
        (!rules.allows_ip(ip)).then_some(Refused::NotAllowed)
    }
}

/// Keeps a file transfer the supporter started, for the session bar. Called
/// by the connection for each one, sent (`to_this_computer`) or taken.
pub fn note_file_transfer(to_this_computer: bool, path: &str, files: &[(String, i64)]) {
    if in_support_session() {
        STATE.update(|s| s.add_file(FileLine::of(to_this_computer, path, files)));
    }
}

/// The state as JSON for the UI, with `inputActive` and `quickSupport`. In
/// the installed Companion's window it is the state of the session in the
/// service, and of what the window does itself: a join, and a start of a
/// session that failed before the service had one ([`shown_in_window`]).
pub fn state_json() -> String {
    if companion::forwards_to_service() {
        if let Some(state) = companion::ask_service(json!({ "do": "state" })) {
            if forgets_own(&state, &STATE.get()) {
                STATE.update(|s| {
                    s.phase = Phase::NotSetUp;
                    s.clear_error();
                });
            }
            return shown_in_window(state, &STATE.get()).to_string();
        }
    }
    local_state_json()
}

/// Whether the window drops its own finished or failed join, or its own failed
/// start of a session, because a session runs or just ended in the `service`:
/// neither comes back behind the session. A join still running stays, and a
/// service that does not name a session phase (no answer, a refusal) changes
/// nothing.
fn forgets_own(service: &Value, own: &State) -> bool {
    let in_session = [
        Phase::SupportWaiting,
        Phase::SupportConsent,
        Phase::SupportConnecting,
        Phase::SupportInSession,
        Phase::SupportEnded,
        Phase::SupportExpired,
    ]
    .iter()
    .any(|phase| service["phase"] == json!(phase));
    (matches!(own.phase, Phase::Joined | Phase::JoinFailed) || start_failed(own)) && in_session
}

/// Whether the window's `own` start of a session failed before the service
/// had one. Without an error the phase only says that this window started a
/// session once.
fn start_failed(own: &State) -> bool {
    own.phase == Phase::SupportConnecting && own.error.is_some()
}

/// Leaves the window's own failed start: its home shows again.
fn dismiss_failed_start(state: &SharedState) {
    state.update(|s| {
        if start_failed(s) {
            s.phase = Phase::NotSetUp;
            s.clear_error();
        }
    });
}

/// What the installed Companion's window shows: the state of its `service`,
/// with the window's `own` join or failed start of a session in it while the
/// service has no session. The window's own phase of a session that did start
/// doesn't count: it stays behind when the service ends that session.
fn shown_in_window(mut service: Value, own: &State) -> Value {
    let joins = matches!(own.phase, Phase::Joining | Phase::Joined | Phase::JoinFailed);
    if (joins || start_failed(own)) && service["phase"] == json!(Phase::NotSetUp) {
        if let (Some(shown), Ok(Value::Object(own))) = (service.as_object_mut(), serde_json::to_value(own)) {
            shown.extend(own);
        }
    }
    service
}

/// The state of this process as JSON.
fn local_state_json() -> String {
    let mut value = serde_json::to_value(STATE.get()).unwrap_or(Value::Null);
    value["inputActive"] = Value::Bool(input_active());
    value["filesOpen"] = Value::Bool(files_open());
    value["quickSupport"] = Value::Bool(is_quick_support());
    value["companionSession"] = Value::Bool(companion::SESSION.load(Ordering::Relaxed));
    value["offerCompanion"] = Value::Bool(can_offer_companion());
    value["companionInstalling"] = Value::Bool(COMPANION_INSTALLING.load(Ordering::Relaxed));
    value["companionInstall"] = Value::from(install_offer_now().as_str());
    value["companionNotInstalled"] = Value::from(COMPANION_NOT_INSTALLED.lock().unwrap().as_str());
    value["hasServer"] = Value::Bool(has_server());
    value["unattended"] = unattended_line();
    value["waitsForAdministrator"] = Value::Bool(has_server() && waits_for_administrator());
    value.to_string()
}

/// The home window's line about unattended access (A279), in the process
/// that holds the installed Companion's policy; null elsewhere, also in the
/// Companion's package before it is installed, which has none.
fn unattended_line() -> Value {
    // On a Mac nobody gets in without the person's Allow, managed or not
    // (companion::installed)
    if !is_allowed_companion() || cfg!(target_os = "macos") {
        return Value::Null;
    }
    let local_offset = chrono::Local::now().offset().local_minus_utc();
    unattended::home_line_json(
        &companion::unattended_policy(),
        hbb_common::get_time() / 1000,
        local_offset,
    )
}

/// Whether every connection to this computer has to come through the relay:
/// on the installed Companion, so that each caller has a relay session the
/// server can vouch for (A279). The package before it is installed lets
/// nobody in unattended, so it connects as any client does.
pub fn relay_only() -> bool {
    is_installed_companion()
}

/// True when this client already has an ID server.
fn has_server() -> bool {
    !crate::common::get_custom_rendezvous_server(Config::get_option(
        config::keys::OPTION_CUSTOM_RENDEZVOUS_SERVER,
    ))
    .is_empty()
}

/// Leaves a failed join: the screens show the first start again, or Home
/// once the computer has a server (set up by hand).
pub fn dismiss_failed_join() {
    STATE.update(|s| {
        if s.phase == Phase::JoinFailed {
            s.phase = Phase::NotSetUp;
            s.clear_error();
        }
    });
}

/// The console of an earlier join, where a bare code goes.
fn known_console() -> Option<Console> {
    Console::from_base(&Config::get_option(OPTION_CONSOLE))
}

/// The port the console listens on since server 3.6.0, before that 5000.
const CONSOLE_PORT: u16 = 3375;

/// Where to try a bare code again when the console of an earlier join no
/// longer answers on its port: the same host on [`CONSOLE_PORT`] (L508).
/// The server updated and its console moved; the join then stores the
/// address the console gives. A console without its own port (behind a
/// proxy on 443 or 80) did not move.
fn moved_console(known: &Console) -> Option<Console> {
    match known.port {
        Some(port) if port != CONSOLE_PORT => Some(Console {
            port: Some(CONSOLE_PORT),
            ..known.clone()
        }),
        _ => None,
    }
}

fn block_on<F: std::future::Future>(future: F) -> Option<F::Output> {
    match hbb_common::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => Some(runtime.block_on(future)),
        Err(err) => {
            log::error!("Onboarding could not start a runtime: {err}");
            None
        }
    }
}

/// Redeems a join code from a link or code. For a support link it starts
/// quick support instead. Runs the request on its own thread.
pub fn redeem_join(text: String) {
    match link::parse(&text) {
        Ok(invite) if invite.kind == Some(Kind::Support) => redeem_support(text),
        Ok(invite) => {
            // The screens see at once that this join runs, also when an
            // earlier one failed and its screen is still up.
            STATE.update(|s| {
                s.link = Some(text.trim().to_owned());
                s.phase = Phase::Joining;
                s.join_step = 0;
                s.clear_error();
            });
            std::thread::spawn(move || {
                #[cfg(windows)]
                if companion::installed() && cli_join_refusal(&invite).is_some() {
                    return join_another_server(invite);
                }
                let _ = join_now(invite.console, &invite.code);
            });
        }
        Err(_) => STATE.update(|s| {
            s.phase = Phase::JoinFailed;
            s.fail(&OnboardError::NotALink);
        }),
    }
}

/// What the arguments of `--join` say beside the link.
#[derive(Debug, Default, PartialEq)]
struct Asked {
    /// `--key`: the key the server's answer has to have.
    key: Option<String>,
    /// `--api`: the API address the answer has to name, for a server that has it
    /// on another host than the link ([`crate::server_rights::plain_address`]).
    api: Option<String>,
    /// NeoDesk Headless: whom its shell runs as (A283).
    shell: Option<crate::headless::JoinShell>,
}

/// The value after `flag` in the arguments of a `--join`, "" when none follows. Err
/// when the flag is there twice.
fn join_value<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a str>, String> {
    let mut places = args.iter().enumerate().skip(2).filter(|(_, arg)| arg.as_str() == flag);
    let Some((at, _)) = places.next() else {
        return Ok(None);
    };
    if places.next().is_some() {
        return Err(format!("{flag} is there twice. Leave one out."));
    }
    Ok(Some(args.get(at + 1).map_or("", |value| value.trim())))
}

/// The values of `--key` and `--api` in the arguments of a `--join`. Err when
/// one can't be meant. `link`: the invite names its server. With a code alone the
/// key would count for the address of an earlier join.
fn join_server(args: &[String], link: bool) -> Result<Asked, String> {
    let key = join_value(args, "--key")?.map(str::to_owned);
    if key.as_deref().is_some_and(|key| !crate::server_rights::is_key(key)) {
        return Err("--key needs the server's key, 44 characters with a = at the end. The console shows it under Devices, Add devices, Manual setup.".to_owned());
    }
    if key.is_some() && !link {
        return Err("--key goes with a join link. Use the link of the invite in place of its code.".to_owned());
    }
    let Some(api) = join_value(args, "--api")? else {
        return Ok(Asked { key, ..Default::default() });
    };
    if key.is_none() {
        return Err("--api counts only together with --key and the server's key. Add --key, or leave --api out.".to_owned());
    }
    let Some(api) = crate::server_rights::plain_address(api) else {
        return Err("--api needs the server's API address without a path, such as http://192.168.1.5:21121. The console shows it as API server under Devices, Add devices, Manual setup.".to_owned());
    };
    Ok(Asked { key, api: Some(api), shell: None })
}

/// A join of the installed Companion's window to another server, which only an
/// administrator makes: a process with those rights joins (companion_move.rs).
#[cfg(windows)]
fn join_another_server(invite: Invite) {
    let Some(_run) = JoinRun::start(&invite.code) else {
        return;
    };
    let invite = Invite {
        kind: Some(Kind::Join),
        console: invite.console.or_else(known_console),
        ..invite
    };
    STATE.update(|s| s.server = invite.console.as_ref().map(|console| console.host.clone()));
    let end = invite
        .deep_link()
        .ok_or(OnboardError::NeedsServer)
        .and_then(|link| companion_move::join_as_administrator(&link));
    if end.is_ok() {
        let device_id = crate::ipc::get_id();
        STATE.update(|s| {
            s.join_step = 2;
            s.device_id = Some(device_id);
        });
    }
    show_join_end(&end);
}

/// How a join ended, for the screens: the name and the folder the invite gave
/// this computer, or what went wrong.
type JoinEnd = Result<(String, Option<i64>), OnboardError>;

fn join_end(result: &Result<(Joined, Console), OnboardError>) -> JoinEnd {
    match result {
        Ok((joined, _)) => Ok((joined.device_name.clone(), joined.folder_id)),
        Err(err) => Err(err.clone()),
    }
}

fn show_join_end(end: &JoinEnd) {
    STATE.update(|s| match end {
        Ok((device_name, folder_id)) => {
            s.phase = Phase::Joined;
            s.clear_error();
            s.device_name = Some(device_name.clone()).filter(|n| !n.is_empty());
            s.folder_id = *folder_id;
        }
        Err(err) => {
            s.phase = Phase::JoinFailed;
            s.fail(err);
        }
    });
}

/// Joins the console with `code` and takes over its settings. Blocks; runs
/// outside any async runtime. With the join, the console that answered.
fn join_now(console: Option<Console>, code: &str) -> Result<(Joined, Console), OnboardError> {
    // The scheme of the console counts, also when it sent the join on
    join_if(console, code, &accept_in_window)
}

/// The window's word on the server of a join. In the Companion of a setup
/// file's invite the join is the person's alone, also when that window has
/// administrator rights: it said to them that an administrator is asked
/// separately.
fn accept_in_window(_: &Joined, answered: &Console) -> Result<bool, OnboardError> {
    Ok(answered.https && companion::invited().is_none())
}

/// [`join_now`], which takes over nothing of a server that `accept` refuses.
fn join_if(console: Option<Console>, code: &str, accept: &Accept) -> Result<(Joined, Console), OnboardError> {
    // The join of this code that runs tells the screens how it ends
    let Some(_run) = JoinRun::start(code) else {
        return Err(OnboardError::WrongState);
    };
    let result = join_with(console, code, accept);
    show_join_end(&join_end(&result));
    result
}

/// A join of a code that runs. A link can arrive twice at once, and the
/// same code is joined once at a time. The code is free again once that
/// join ended, also after it joined: a code kept after a join refused the
/// next join of it without a word, and the screen waited for ever (L524).
struct JoinRun(String);

impl JoinRun {
    fn start(code: &str) -> Option<Self> {
        let mut joining = JOINING.lock().unwrap();
        if joining.as_deref() == Some(code) {
            return None;
        }
        *joining = Some(code.to_owned());
        Some(JoinRun(code.to_owned()))
    }
}

impl Drop for JoinRun {
    fn drop(&mut self) {
        let mut joining = JOINING.lock().unwrap();
        if joining.as_deref() == Some(self.0.as_str()) {
            *joining = None;
        }
    }
}

/// The last word on the server of a join, with the console that answered:
/// whether an administrator who joins allows it. True when the answer came over
/// HTTPS or has the key they gave ([`vouched`]), or after a yes to a question that
/// named the server and its key.
type Accept<'a> = dyn Fn(&Joined, &Console) -> Result<bool, OnboardError> + 'a;

fn join_with(console: Option<Console>, code: &str, accept: &Accept) -> Result<(Joined, Console), OnboardError> {
    let from_invite = console.is_some();
    let console = console.or_else(known_console).ok_or(OnboardError::NeedsServer)?;
    STATE.update(|s| {
        s.phase = Phase::Joining;
        s.join_step = 0;
        s.server = Some(console.host.clone());
        s.clear_error();
    });
    // Without the service nothing keeps the join, and its code would be used up
    if !Config::holds_secrets() && !crate::ipc::command::wait_for_server() {
        return Err(OnboardError::NoService);
    }
    // The server process's ID, which it signs the join with (L483)
    let device_id = crate::ipc::get_id();
    let from_server_process = block_on(crate::ipc::pairing_proof(
        crate::hbbs_http::pairing_proof::JOIN_PATH,
    ))
    .flatten();
    let (device, proof) = DeviceIdentity::for_join(device_id, from_server_process);
    let redeem = |console: Console| {
        block_on(async {
            let http = http::Http::new(console).await?;
            join::redeem_join(&http, code, &device, &proof).await
        })
        .unwrap_or(Err(OnboardError::Server(0)))
    };
    let (joined, answered) = redeem_at(console, from_invite, redeem)?;
    // Before anything is stored
    let vouched = accept(&joined, &answered)?;
    STATE.update(|s| s.join_step = 1);
    #[cfg(any(target_os = "linux", windows))]
    if crate::headless::ENABLED {
        crate::headless::before_join_settings();
    }
    apply_join(&joined, &device.device_id, &answered, vouched)?;
    #[cfg(any(target_os = "linux", windows))]
    if crate::headless::ENABLED {
        crate::headless::after_join_settings();
    }
    STATE.update(|s| {
        s.join_step = 2;
        s.device_id = Some(device.device_id.clone());
    });
    log::info!("Joined {} as device {}", joined.console, device.device_id);
    Ok((joined, answered))
}

/// Whether an administrator allows the server with this join: the console
/// `answered` over HTTPS, or its answer has the key they gave and names no address
/// they don't know ([`unknown_address`]). Err names both when the answer has another
/// key or API address than the ones given.
fn vouched(joined: &Joined, answered: &Console, asked: &Asked) -> Result<bool, OnboardError> {
    let Some(key) = &asked.key else {
        return Ok(answered.https);
    };
    let other = |what: &str, flag: &str, theirs: &str, given: &str| {
        Err(OnboardError::NotSaved(format!(
            "The server that answered at {} has another {what} than the one after {flag}.\nIts {what}: {}\nAfter {flag}: {given}\nNothing was changed on this computer. An invite for one computer is used up now.",
            answered.host_port(),
            printable(theirs)
        )))
    };
    if joined.server.key != *key {
        return other("key", "--key", &joined.server.key, key);
    }
    let api = api_of(joined);
    if let Some(given) = asked.api.as_ref().filter(|given| crate::server_rights::plain_address(&api).as_ref() != Some(given)) {
        return other("API address", "--api", &api, given);
    }
    Ok(answered.https || unknown_address(joined, answered, asked).is_none())
}

/// Asks the administrator whether the installed Companion may move to the server
/// of a join: why it isn't [`vouched`] for, and what a script adds.
type MoveQuestion<'a> = dyn Fn(&Joined, &str, &str) -> Result<bool, OnboardError> + 'a;

/// The word of a `--join` with the arguments `asked` on the server that answered.
/// `question`: for an administrator's command that may move the installed
/// Companion, when the server isn't [`vouched`] for.
fn accept_asked(
    joined: &Joined,
    answered: &Console,
    asked: &Asked,
    question: Option<&MoveQuestion>,
) -> Result<bool, OnboardError> {
    let mut vouched = vouched(joined, answered, asked)?;
    if let Some(question) = question.filter(|_| !vouched) {
        let (why, api_helps) = waits_because(joined, answered, asked);
        vouched = question(joined, &why, script_hint(asked, api_helps))?;
    }
    if let Some(shell) = &asked.shell {
        crate::headless::store_join_shell(shell);
    }
    Ok(vouched)
}

/// What a script adds to its `--join`, so that the server needs no question.
/// `api_helps`: see [`waits_because`]. "" when nothing does.
fn script_hint(asked: &Asked, api_helps: bool) -> &'static str {
    if asked.key.is_none() {
        "In a script, add --key and the server's key to the command."
    } else if api_helps {
        "In a script, add --api with the API server that the console shows under Devices, Add devices, Manual setup."
    } else {
        ""
    }
}

/// The API address that comes with a join.
fn api_of(joined: &Joined) -> String {
    crate::get_api_server(joined.server.api_server.clone(), joined.server.id_server.clone())
}

/// The first address in the answer of a join that an administrator who gave the
/// key doesn't know, as what and which. The server's addresses are on the link's
/// host or the one after `--api`, the console is on the link's.
fn unknown_address<'a>(
    joined: &'a Joined,
    answered: &Console,
    asked: &Asked,
) -> Option<(&'static str, std::borrow::Cow<'a, str>)> {
    let host = |address: &str| {
        crate::server_rights::plain_address(address).and_then(|address| Console::from_base(&address)).map(|at| at.host)
    };
    let on_link = |address: &str| host(address).is_some_and(|host| host == answered.host);
    let given = asked.api.as_deref().and_then(host);
    let known = |address: &str| on_link(address) || given.is_some() && host(address) == given;
    // The ID server and the relay come without a scheme
    let known_server = |address: &str| known(&crate::common::api_server_of_id_server(address));
    let (api, server) = (api_of(joined), &joined.server);
    if !known(&api) {
        return Some(("API address", api.into()));
    }
    if !known_server(&server.id_server) {
        return Some(("ID server", server.id_server.as_str().into()));
    }
    if !server.relay_server.is_empty() && !known_server(&server.relay_server) {
        return Some(("relay server", server.relay_server.as_str().into()));
    }
    (!joined.console.is_empty() && !on_link(&joined.console)).then(|| ("console", joined.console.as_str().into()))
}

/// A text of an answer that nobody checked, for a terminal: without control
/// characters, and not endless.
fn printable(text: &str) -> String {
    match text.escape_default().take(200).collect::<String>() {
        text if text.is_empty() => "none".to_owned(),
        text => text,
    }
}

/// Redeems the code at `console`, and for a code without a console of its
/// own (`from_invite` false) once more where the console moved
/// ([`moved_console`]) when it does not answer. With the join, the console
/// that answered (L525).
fn redeem_at(
    console: Console,
    from_invite: bool,
    mut redeem: impl FnMut(Console) -> Result<Joined, OnboardError>,
) -> Result<(Joined, Console), OnboardError> {
    match redeem(console.clone()) {
        Err(OnboardError::Unreachable) if !from_invite => {
            let Some(moved) = moved_console(&console) else {
                return Err(OnboardError::Unreachable);
            };
            log::info!(
                "{} does not answer, trying {} for the code",
                console.base(),
                moved.base()
            );
            let mut joined = redeem(moved.clone())?;
            if joined.console.is_empty() {
                joined.console = moved.base();
            }
            Ok((joined, moved))
        }
        result => result.map(|joined| (joined, console)),
    }
}

/// The line `--join` prints: the console that answered, the device's name
/// when the invite gave one, and the ID.
fn joined_line(answered: &Console, device_name: &str, id: &str) -> String {
    let name = if device_name.is_empty() {
        String::new()
    } else {
        format!(" as {device_name}")
    };
    format!("This computer joined {}{name}. ID: {id}", answered.host_port())
}

/// Takes over the server settings of a join that the console `answered`, in
/// the server process when one runs, and hands it the device token. An
/// administrator allows the server with it when it is [`vouched`] for. How the key
/// came is another question: over HTTPS also where the join allows nothing.
fn apply_join(joined: &Joined, device_id: &str, answered: &Console, vouched: bool) -> Result<(), OnboardError> {
    let mut changes = join_changes(joined, answered);
    let (name, value) = crate::server_rights::way(&joined.server.key, vouched || answered.https);
    changes.push((name.to_owned(), value));
    take_join_options(changes, vouched)?;
    #[cfg(windows)]
    companion::follow_move();
    let api = crate::get_api_server(
        joined.server.api_server.clone(),
        joined.server.id_server.clone(),
    );
    let payload = json!({
        "token": joined.device_token,
        "device_id": device_id,
        "api": api.trim_end_matches('/'),
    })
    .to_string();
    if crate::ipc::set_config(crate::ipc::IPC_JOINED_DEVICE_TOKEN, payload.clone()).is_err() {
        // The service of an installed client keeps the device token; its
        // window never keeps one of its own (L442)
        if Config::holds_secrets() {
            store_device_token(&payload);
        } else {
            log::warn!("The service did not take the device token of the join");
            return Err(not_saved_without_service());
        }
    }
    Ok(())
}

/// The console to keep from an answer that names one: a code without a link goes
/// there later. When the answer came over plain HTTP, an https address in it
/// doesn't count, and the console that `answered` stays.
fn console_to_keep(named: &str, answered: &Console) -> String {
    let named = named.trim();
    let plain = Console::from_base(named).is_some_and(|console| !console.https);
    if named.is_empty() || answered.https || plain {
        named.to_owned()
    } else {
        answered.base()
    }
}

/// The options a join sets that the console `answered`.
fn join_changes(joined: &Joined, answered: &Console) -> Vec<(String, String)> {
    let mut changes: Vec<(String, String)> = join::option_changes(&joined.server)
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    let console = console_to_keep(&joined.console, answered);
    if !console.is_empty() {
        changes.push((OPTION_CONSOLE.to_owned(), console));
    }
    changes
}

/// The service was there before the code was used, and no longer answers.
fn not_saved_without_service() -> OnboardError {
    OnboardError::NotSaved(crate::lang::translate("nd-home-status-no-service".to_owned()))
}

/// Stores the server of a join. When it is [`vouched`] for, an administrator who
/// joins allows it full rights, also at the root service of Linux and macOS
/// (server_rights.rs). Anyone else can't replace the key or the API address of
/// a server that is allowed.
fn take_join_options(changes: Vec<(String, String)>, vouched: bool) -> Result<(), OnboardError> {
    if crate::core_main::by_administrator() {
        if let Err(err) = crate::ipc::command::hand_over(crate::ipc::command::Change::Join(changes, vouched)) {
            log::warn!("Join settings not saved: {err}");
            return Err(OnboardError::NotSaved(err.to_string()));
        }
        return Ok(());
    }
    // Before the options are read, which are stored as a whole below. An app
    // that runs has a note of its own, and answers with it
    if !crate::core_main::is_root() {
        crate::server_rights::settle_before_join();
    }
    let current = crate::ipc::get_options();
    let mut options = current.clone();
    for (key, value) in changes.clone() {
        if value.is_empty() {
            options.remove(&key);
        } else {
            options.insert(key, value);
        }
    }
    let replaces = !crate::server_rights::keeps_allowed(&options, &current);
    if let Err(err) = crate::ipc::set_options(options) {
        log::warn!("Join settings not saved: {err}");
        return Err(not_saved_without_service());
    }
    // The service took it from an unlocked window alone
    let now = crate::ipc::get_options();
    if replaces && crate::server_rights::keeps_allowed(&now, &current) {
        return Err(OnboardError::Locked);
    }
    // The service keeps a server that is fixed or locked without a word
    if let Err(err) = crate::ipc::command::has_server(&now, &changes) {
        log::warn!("Join settings not saved: {err}");
        return Err(companion::fixed_by_joining(config::keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)
            .map_or(OnboardError::Locked, OnboardError::NotSaved));
    }
    Ok(())
}

/// Keeps the device token of a join or a pairing in this process, which runs
/// the sync loop.
/// Called by the IPC server for [`crate::ipc::IPC_JOINED_DEVICE_TOKEN`].
pub fn store_device_token(payload: &str) {
    let Some(handed) = read_device_token(payload, &Config::get_id()) else {
        log::warn!("Ignored a device token for another device or without server");
        return;
    };
    crate::hbbs_http::neodesk::record_enrollment_answer(
        handed.status,
        Some(&handed.token),
        &handed.device_id,
        &handed.api,
    );
}

/// A device token another process of this client handed over.
#[derive(Debug, PartialEq, Eq)]
struct HandedToken {
    status: &'static str,
    token: String,
    device_id: String,
    api: String,
}

/// Reads a handed-over device token for `this_device`. A join sends no
/// status, its device is approved; a pairing sends "approved" or "pending".
fn read_device_token(payload: &str, this_device: &str) -> Option<HandedToken> {
    let value = serde_json::from_str::<Value>(payload).ok()?;
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    let (token, device_id, api) = (text("token"), text("device_id"), text("api"));
    if token.is_empty() || api.is_empty() || device_id != this_device {
        return None;
    }
    let status = match text("status").as_str() {
        "" | "approved" => "approved",
        "pending" => "pending",
        _ => return None,
    };
    Some(HandedToken {
        status,
        token,
        device_id,
        api,
    })
}

/// Starts quick support for a link or code. Outside quick support mode it
/// starts a quick support process for the link. An empty text in a quick
/// support process tries the invite it was started with again.
pub fn redeem_support(text: String) {
    if text.trim().is_empty() && is_quick_support() {
        if let Some(invite) = PENDING.lock().unwrap().clone() {
            if let (Some(Kind::Support), Some(console)) = (invite.kind, invite.console) {
                start_support(console, invite.code);
            }
        }
        return;
    }
    let invite = match link::parse(&text) {
        Ok(invite) if invite.kind == Some(Kind::Join) => return redeem_join(text),
        Ok(invite) => invite,
        Err(_) => return STATE.update(|s| s.fail(&OnboardError::NotALink)),
    };
    let Some(console) = invite.console.clone().or_else(known_console) else {
        return STATE.update(|s| {
            // The installed Companion's window shows it as a failed start,
            // with Try again; the setup screens show it at the field
            if companion::forwards_to_service() {
                s.phase = Phase::SupportConnecting;
                s.server = None;
                s.link = Some(text.trim().to_owned());
            }
            s.fail(&OnboardError::NeedsServer);
        });
    };
    // The installed Companion runs a link of its own server in its service
    if companion::forwards_to_service() {
        if let Some(link) = companion::own_support_link(&text) {
            STATE.update(|s| {
                s.phase = Phase::SupportConnecting;
                s.server = Some(console.host.clone());
                s.link = Some(text.trim().to_owned());
                s.clear_error();
            });
            match companion::ask_service(json!({ "do": "start", "link": link })) {
                Some(answer) if answer["ok"] == json!(true) => {}
                Some(_) => STATE.update(|s| s.fail(&OnboardError::Unreachable)),
                None => STATE.update(|s| s.fail(&OnboardError::NoService)),
            }
            return;
        }
    }
    if is_quick_support() {
        STATE.update(|s| s.link = Some(text.trim().to_owned()));
        return start_support(console, invite.code);
    }
    let link = format!("{}/s/{}", console.base(), invite.code);
    match std::env::current_exe() {
        Ok(exe) => {
            if let Err(err) = std::process::Command::new(exe).arg("--join").arg(&link).spawn() {
                log::error!("Quick support could not start: {err}");
            }
        }
        Err(err) => log::error!("Quick support could not start: {err}"),
    }
}

/// What the session needs from this process: the quick support app, or
/// the installed Companion's service.
fn host() -> &'static dyn support::SupportHost {
    if is_quick_support() {
        &AppHost
    } else {
        &companion::ServiceHost
    }
}

/// Runs a quick support session on a thread of its own, unless one runs.
fn start_support(console: Console, code: String) {
    let mut running = SUPPORT.lock().unwrap();
    if running.is_some() {
        return;
    }
    if is_quick_support() {
        crate::hbbs_http::neodesk::drop_branding_for_invite();
    } else {
        companion::SESSION.store(true, Ordering::Relaxed);
    }
    STATE.update(|s| {
        s.messages.clear();
        s.files.clear();
        s.session_started = None;
        s.session_ended = None;
        s.feedback.clear();
        s.feedback_state = None;
    });
    *GRANTS.lock().unwrap() = Grants::default();
    let (tx, rx) = mpsc::channel();
    *running = Some(tx);
    std::thread::spawn(move || {
        support::run(console, code, host(), &STATE, &rx, support::Timing::default());
        *SUPPORT.lock().unwrap() = None;
        companion::SESSION.store(false, Ordering::Relaxed);
    });
}

/// The person's answer on the consent screen, with what they ticked besides
/// the screen, the mouse and the keyboard.
pub fn consent(allow: bool, grants: Grants) {
    if companion::forwards_to_service() {
        companion::ask_service(json!({
            "do": "consent",
            "allow": allow,
            "clipboard": grants.clipboard,
            "file_transfer": grants.file_transfer,
        }));
        return;
    }
    if let Some(tx) = SUPPORT.lock().unwrap().as_ref() {
        tx.send(support::Command::Consent(allow, grants)).ok();
    }
}

/// Ends the quick support session, for Stop and when the app closes. Once
/// the person allowed it, the supporter is cut off here at once, even while
/// the session waits for an answer of the console.
pub fn end_support() {
    if companion::forwards_to_service() {
        dismiss_failed_start(&STATE);
        companion::ask_service(json!({ "do": "end" }));
        return;
    }
    if let Some(tx) = SUPPORT.lock().unwrap().as_ref() {
        if matches!(
            STATE.get().phase,
            Phase::SupportWaiting | Phase::SupportInSession
        ) {
            support::stop(host(), &STATE);
        }
        tx.send(support::Command::End).ok();
    }
}

/// Sends the person's feedback (`answers`: a JSON object of answers by
/// question id) to the console of the session that ended. The end screen
/// follows `feedbackState`; after "failed" it may send again.
pub fn send_feedback(answers: String) {
    if companion::forwards_to_service() {
        companion::ask_service(json!({ "do": "feedback", "answers": answers }));
        return;
    }
    let Some(channel) = feedback::current() else {
        return;
    };
    if matches!(
        STATE.get().feedback_state.as_deref(),
        Some("sending") | Some("sent")
    ) {
        return;
    }
    let answers: Value = serde_json::from_str(&answers).unwrap_or(Value::Null);
    let Some(body) = feedback::body(&channel.questions, &answers) else {
        return;
    };
    STATE.update(|s| s.feedback_state = Some("sending".to_owned()));
    std::thread::spawn(move || {
        let sent = send_feedback_now(&channel, &body);
        log::info!("Quick support feedback: {sent}");
        STATE.update(|s| s.feedback_state = Some(sent.to_owned()));
    });
}

/// Posts `body` to the console of `channel`: "sent" or "failed".
fn send_feedback_now(channel: &feedback::Channel, body: &Value) -> &'static str {
    let Ok(runtime) = hbb_common::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return "failed";
    };
    runtime.block_on(async {
        let Ok(http) = http::Http::new(channel.console.clone()).await else {
            return "failed";
        };
        match http.post(feedback::PATH, body, Some(&channel.token)).await {
            Ok(answer) => feedback::sent_state(&answer),
            Err(_) => "failed",
        }
    })
}

/// The Companion that Install installs.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone)]
struct Offer {
    file: install_file::InstallFile,
    /// Its server was reached over plain HTTP, so the administrator is asked
    /// about it.
    over_http: bool,
}

impl Offer {
    fn of(console: &Console, redeemed: &support::Redeemed) -> Option<Self> {
        (!redeemed.offer_admission.is_empty()).then(|| Self {
            file: offer_install_file(console, redeemed),
            over_http: !console.https,
        })
    }
}

/// The install-time file the offer after quick support installs: the
/// Companion of the session's server, its key and API, the console, and the
/// one-time admission that lets the server take the computer (A277).
fn offer_install_file(console: &Console, redeemed: &support::Redeemed) -> install_file::InstallFile {
    let server = &redeemed.server;
    install_file::InstallFile {
        companion: true,
        server: server.id_server.trim().to_owned(),
        key: server.key.trim().to_owned(),
        api: server.api_server.trim().to_owned(),
        console: Some(console_to_keep(&redeemed.console, console))
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| console.base()),
        admission: redeemed.offer_admission.clone(),
        ..Default::default()
    }
}

/// What the Companion's window says about installing it, above each page of
/// its home (`companionInstall` of the state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallOffer {
    /// The installed Companion, quick support, or not the Companion.
    Nothing,
    /// Windows: Install makes this program the installed Companion of the
    /// server it joined, with its ID ([`install_companion`]).
    Install,
    /// Windows: the Companion is installed on this computer and this is
    /// another copy of it; Open starts the installed one.
    OpenInstalled,
    /// macOS, the app outside Applications: moving it there installs it.
    /// There the window offers the background service
    /// (companion_service_notice.dart).
    MoveToApplications,
    /// Without a way to install it here (Linux, which has no Companion
    /// package, or Windows without a server to install it for): it takes
    /// connections only while its window is open.
    WhileOpen,
}

impl InstallOffer {
    fn as_str(self) -> &'static str {
        match self {
            InstallOffer::Nothing => "",
            InstallOffer::Install => "install",
            InstallOffer::OpenInstalled => "open",
            InstallOffer::MoveToApplications => "move",
            InstallOffer::WhileOpen => "whileOpen",
        }
    }
}

/// The system a process runs on, as [`install_offer`] takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum System {
    Windows,
    MacOs,
    Linux,
}

/// The offer of the Companion's package (`package`) on `system`:
/// - `installed_companion`: this is the installed Companion already;
/// - `installed_here`: this app is installed on the computer (Windows: in
///   Program Files; macOS: in Applications; Linux: with its service);
/// - `this_is_it`: this program is that install;
/// - `can_install`: it has a server and key to install the Companion for.
pub(crate) fn install_offer(
    package: bool,
    installed_companion: bool,
    system: System,
    installed_here: bool,
    this_is_it: bool,
    can_install: bool,
) -> InstallOffer {
    if !package || installed_companion || this_is_it {
        return InstallOffer::Nothing;
    }
    match system {
        System::Windows if installed_here => InstallOffer::OpenInstalled,
        System::Windows if can_install => InstallOffer::Install,
        System::Windows => InstallOffer::WhileOpen,
        System::MacOs if installed_here => InstallOffer::Nothing,
        System::MacOs => InstallOffer::MoveToApplications,
        System::Linux if installed_here => InstallOffer::Nothing,
        System::Linux => InstallOffer::WhileOpen,
    }
}

/// [`install_offer`] for this process.
fn install_offer_now() -> InstallOffer {
    let package = is_companion_package();
    let installed_companion = is_installed_companion();
    if !package || installed_companion {
        return InstallOffer::Nothing;
    }
    // Whether the app is installed, read once: the process ends once
    // Install installed it
    static INSTALLED: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    let (installed_here, this_is_it) = *INSTALLED.get_or_init(installed_facts);
    let system = if cfg!(windows) {
        System::Windows
    } else if cfg!(target_os = "macos") {
        System::MacOs
    } else {
        System::Linux
    };
    install_offer(
        package,
        installed_companion,
        system,
        installed_here,
        this_is_it,
        own_install_file().is_some(),
    )
}

/// Whether this app is installed on the computer, and whether this program
/// is that install.
fn installed_facts() -> (bool, bool) {
    #[cfg(windows)]
    return (
        crate::platform::is_installed(),
        crate::platform::windows::is_cur_exe_the_installed(),
    );
    #[cfg(target_os = "macos")]
    return (crate::platform::is_installed(), crate::platform::is_installed());
    #[cfg(target_os = "linux")]
    {
        let installed = crate::platform::linux::has_installed_service();
        return (installed, installed);
    }
    #[allow(unreachable_code)]
    (false, false)
}

/// Whether an install of this program asks the administrator about the server
/// with the `key` in its install-time file first: one that this person joined
/// over plain HTTP. Not about a server that is compiled in or, with a Companion
/// `installed` already, that one's.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn install_asks_about_server(key: &str, installed: bool) -> bool {
    !installed && built_in_install_file().is_none() && crate::server_rights::came_over_http(key)
}

/// `--ask-about-server <file>`, which the elevated install script starts: the
/// administrator's word for the server in that install-time file. No without
/// one that can be shown plainly.
#[cfg_attr(not(windows), allow(dead_code))]
fn ask_about_server(text: &str, ask: impl FnOnce(&str, &str, bool) -> bool) -> bool {
    let file = install_file::InstallFile::parse(text);
    let shown = crate::server_rights::Shown::named(&file.server, &file.api_or_default(), &file.key);
    let Some((shown, hosts)) = shown.and_then(|shown| shown.hosts().map(|hosts| (shown, hosts))) else {
        log::warn!("The server of the install can't be shown to the administrator");
        return false;
    };
    // Its server came over plain HTTP, and so did the address that would confirm the key
    ask(&hosts, &shown.key, false)
}

/// The install-time file Install writes for the Companion's package that
/// runs without installing: the server, key, API and console it joined,
/// with companion=Y. None without a server and key.
fn own_install_file() -> Option<install_file::InstallFile> {
    own_install_file_of(
        &Config::get_option(config::keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
        &Config::get_option(config::keys::OPTION_KEY),
        &Config::get_option(config::keys::OPTION_API_SERVER),
        &Config::get_option(OPTION_CONSOLE),
    )
}

/// [`own_install_file`] for these options. It passes the installer's own
/// check ([`install_file::offer_request`]), so the install takes it.
fn own_install_file_of(
    server: &str,
    key: &str,
    api: &str,
    console: &str,
) -> Option<install_file::InstallFile> {
    let file = install_file::InstallFile {
        companion: true,
        server: server.trim().to_owned(),
        key: key.trim().to_owned(),
        api: api.trim().to_owned(),
        console: console.trim().to_owned(),
        ..Default::default()
    };
    install_file::offer_request(&file.render())
}

/// The local option that makes the installed Companion's window say it is
/// installed now, once: `--install-companion` sets it before it opens that
/// window, which runs as the same person with the same local config.
#[cfg_attr(not(windows), allow(dead_code))]
pub const OPTION_JUST_INSTALLED: &str = "nd-companion-just-installed";

/// Whether the end screen of quick support offers to keep the app: the
/// console allowed it, on Windows, and no NeoDesk is installed here.
fn can_offer_companion() -> bool {
    if !is_quick_support() || !cfg!(windows) || OFFER.lock().unwrap().is_none() {
        return false;
    }
    #[cfg(windows)]
    {
        static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let full = FULL_APP_NAME.get().cloned().unwrap_or_else(crate::get_app_name);
        !*INSTALLED.get_or_init(|| crate::platform::windows::neodesk_installed(&full))
    }
    #[cfg(not(windows))]
    false
}

/// Install, on the offer after quick support or in the window of the
/// Companion's package that runs without installing ([`install_offer`]):
/// installs this program as the Companion, after the person allowed it in
/// Windows' prompt. After quick support it takes the session's server and
/// admission; the package its own server, and the install keeps its ID and
/// keys, with which the installed service registers again. Once it is
/// installed its window opens and this app quits; otherwise the offer stays
/// and says why.
pub fn install_companion() {
    let offer = if can_offer_companion() {
        OFFER.lock().unwrap().clone()
    } else if install_offer_now() == InstallOffer::Install {
        own_install_file().map(|file| Offer { over_http: install_asks_about_server(&file.key, false), file })
    } else {
        None
    };
    let Some(offer) = offer else {
        return;
    };
    if COMPANION_INSTALLING.swap(true, Ordering::Relaxed) {
        return;
    }
    COMPANION_NOT_INSTALLED.lock().unwrap().clear();
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            let full = FULL_APP_NAME.get().cloned().unwrap_or_else(crate::get_app_name);
            match run_companion_install(&offer, &full) {
                Ok(Err(why)) => {
                    log::info!("The Companion was not installed: {why}");
                    *COMPANION_NOT_INSTALLED.lock().unwrap() = crate::lang::translate(why.to_owned());
                }
                Ok(Ok(exe)) => {
                    // The install ends this app's processes, this one too
                    // as a rule; `--install-companion` opens the installed
                    // window (open_installed_window). When this one is still
                    // here it opens it as well, which hands over to that one.
                    log::info!("The Companion is installed at {}", exe.display());
                    // Or the installed window hands over to this one
                    crate::platform::windows::hide_own_windows();
                    let mut open = std::process::Command::new(&exe);
                    open.env_remove(QUICK_SUPPORT_ENV)
                        .env_remove(crate::common::PORTABLE_APPNAME_RUNTIME_ENV_KEY);
                    if let Err(err) = open.spawn() {
                        log::warn!("The Companion's window did not start: {err}");
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    std::process::exit(0);
                }
                Err(err) => {
                    log::error!("The Companion was not installed: {err}");
                    let text = |key: &str| crate::lang::translate(key.to_owned());
                    *COMPANION_NOT_INSTALLED.lock().unwrap() =
                        format!("{}. {}", text("nd-install-error-setup"), text("nd-install-error-antivirus"));
                }
            }
        }
        #[cfg(not(windows))]
        let _ = offer;
        COMPANION_INSTALLING.store(false, Ordering::Relaxed);
    });
}

/// Runs `--install-Companion` with the install-time file of the offer: this
/// program as the client (not quick support), which installs itself and
/// asks Windows for administrator rights for it. The installed program, or the
/// text for the No that kept it from being installed.
#[cfg(windows)]
fn run_companion_install(
    offer: &Offer,
    app_name: &str,
) -> hbb_common::ResultType<Result<std::path::PathBuf, &'static str>> {
    use hbb_common::rand::Rng;
    let dir = std::env::temp_dir().join(format!(
        "neodesk-companion-{:016x}",
        hbb_common::rand::thread_rng().gen::<u64>()
    ));
    std::fs::create_dir(&dir)?;
    let request = dir.join("request.txt");
    let ran = std::fs::write(&request, offer.file.render()).and_then(|_| {
        std::process::Command::new(std::env::current_exe()?)
            .args(install_companion_arguments(&request, offer.over_http))
            .env_remove(QUICK_SUPPORT_ENV)
            .env_remove(crate::common::PORTABLE_APPNAME_RUNTIME_ENV_KEY)
            .status()
    });
    std::fs::remove_dir_all(&dir).ok();
    let status = ran?;
    match status.code() {
        Some(INSTALL_DECLINED) => return Ok(Err("nd-install-cancelled")),
        Some(INSTALL_SERVER_DECLINED) => return Ok(Err("nd-install-server-declined")),
        _ => {}
    }
    if !status.success() {
        hbb_common::bail!("the install ended with {status}");
    }
    let exe = crate::platform::windows::install_exe_of(app_name);
    if !exe.exists() {
        hbb_common::bail!("{} is not there", exe.display());
    }
    Ok(Ok(exe))
}

/// The arguments [`install_companion_command`] takes: the file `request`, and to
/// ask about its server when that was reached `over_http`.
#[cfg(any(windows, test))]
fn install_companion_arguments(request: &std::path::Path, over_http: bool) -> Vec<std::ffi::OsString> {
    let mut arguments = vec![INSTALL_COMPANION_ARG.into(), request.into()];
    arguments.extend(over_http.then(|| ASK_ARG.into()));
    arguments
}

/// `--install-Companion <file>`: installs this program as the Companion with
/// the offer's install-time file, and `--ask-about-server`, which its script
/// starts. Windows only.
pub fn install_companion_command(args: &[String]) -> Option<Option<CoreMainAction>> {
    #[cfg(windows)]
    if args.first().map(String::as_str) == Some("--ask-about-server") {
        let text = args.get(1).and_then(|file| std::fs::read_to_string(file).ok()).unwrap_or_default();
        let agreed = ask_about_server(&text, |hosts, key, confirmed| {
            crate::platform::windows::ask_to_allow_server(hosts, key, confirmed, None)
        });
        std::process::exit(if agreed { 0 } else { 1 });
    }
    if !matches!(
        args.first().map(String::as_str),
        Some(INSTALL_COMPANION_ARG | INSTALL_COMPANION_ARG_OLD)
    ) {
        return None;
    }
    #[cfg(windows)]
    {
        let asks = args.get(2).map(String::as_str) == Some(ASK_ARG);
        let done = args
            .get(1)
            .ok_or_else(|| hbb_common::anyhow::anyhow!("no request"))
            .and_then(|request| crate::platform::windows::install_companion_from(request, asks));
        if let Err(err) = done {
            log::error!("The Companion was not installed: {err}");
            use crate::platform::windows::install_progress::{is_cancelled, is_server_declined};
            std::process::exit(match err.to_string() {
                err if is_server_declined(&err) => INSTALL_SERVER_DECLINED,
                err if is_cancelled(&err) => INSTALL_DECLINED,
                _ => 1,
            });
        }
        open_installed_window();
    }
    Some(None)
}

/// After `--install-companion`: opens the installed Companion's window,
/// which says once that it is installed ([`OPTION_JUST_INSTALLED`]). This
/// process is the one the install leaves running; it ends every other
/// process of the app, the window that asked for the install among them.
#[cfg(windows)]
fn open_installed_window() {
    hbb_common::config::LocalConfig::set_option(OPTION_JUST_INSTALLED.to_owned(), "Y".to_owned());
    let exe = crate::platform::windows::install_exe_of(&crate::get_app_name());
    let mut open = std::process::Command::new(&exe);
    open.env_remove(QUICK_SUPPORT_ENV)
        .env_remove(crate::common::PORTABLE_APPNAME_RUNTIME_ENV_KEY);
    match open.spawn() {
        Ok(_) => log::info!("Opened the installed Companion's window"),
        Err(err) => log::warn!("The installed Companion's window did not start: {err}"),
    }
}

/// Close on the installed Companion's end screen: the window shows its home
/// again. Nothing changes while a session runs.
pub fn dismiss_support() {
    if companion::forwards_to_service() {
        dismiss_failed_start(&STATE);
        companion::ask_service(json!({ "do": "dismiss" }));
        return;
    }
    if SUPPORT.lock().unwrap().is_none() {
        STATE.update(|s| *s = State::default());
    }
}

/// Keeps a chat line the supporter sent, for the quick support screen.
/// Called by the connection for each chat message of its peer.
pub fn note_chat(text: &str) {
    if in_support_session() {
        STATE.update(|s| s.add_chat(true, text.to_owned()));
    }
}

/// Keeps a chat line the person sent from the connection window, for the
/// quick support end screen. Called by the connection for each line the
/// connection manager sends to its peer.
pub fn note_chat_from_here(text: &str) {
    if in_support_session() && !text.trim().is_empty() {
        STATE.update(|s| s.add_chat(false, text.to_owned()));
    }
}

/// The supporter's name as the console gave it when the code was redeemed,
/// for a connection the one-time password let in (`by_password`). The app
/// hands that password only to the console of this session, so such a
/// connection is the supporter. None outside quick support and for any
/// other connection.
pub fn supporter_for_password(by_password: bool) -> Option<String> {
    if !by_password || !in_support_session() {
        return None;
    }
    let state = STATE.get();
    if !matches!(state.phase, Phase::SupportWaiting | Phase::SupportInSession) {
        return None;
    }
    state
        .supporter_name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// Sends a chat line from the quick support screen to the supporter.
pub fn send_chat(text: String) {
    if is_quick_support() {
        chat_to_supporter(&STATE, text, send_to_sessions);
    }
}

/// Hands `text` to `send` and keeps it as the person's line once a session
/// took it.
fn chat_to_supporter(state: &SharedState, text: String, send: impl FnOnce(&str) -> bool) {
    if text.trim().is_empty() {
        return;
    }
    if send(&text) {
        state.update(|s| s.add_chat(false, text));
    }
}

/// Hands `text` to the remote sessions of this process, which send it to
/// their peer. False when no remote session runs.
fn send_to_sessions(text: &str) -> bool {
    let mut sent = false;
    for conn in crate::server::AUTHED_CONNS.lock().unwrap().iter() {
        if conn.conn_type == crate::server::AuthConnType::Remote {
            sent |= conn
                .sender
                .send(crate::ipc::Data::ChatMessage {
                    text: text.to_owned(),
                })
                .is_ok();
        }
    }
    sent
}

/// The options quick support sets: the one-time password, which the app
/// hands to the supporter through the console, and nothing else opens a
/// session. A connection without the password (the console lost it, or a
/// second Connect) waits for the person's click only when the server
/// vouches that it is a signed-in helper of the web console (A271, see
/// [`caller`]); the connection decides that, not the approve mode.
pub(crate) fn quick_support_options() -> [(&'static str, &'static str); 3] {
    [
        ("verification-method", "use-temporary-password"),
        ("approve-mode", "password"),
        ("temporary-password-length", "10"),
    ]
}

/// The helper behind a connection that came through the relay session
/// `relay_session` without a password, when the server vouches for it
/// (A271); None for every other caller, and outside quick support.
pub async fn vouched_caller(device_id: &str, check: &CallerCheck) -> Option<Helper> {
    if !in_support_session() {
        return None;
    }
    caller::vouched_caller(device_id, check).await
}

/// Whether the connection manager's Allow may let a connection in: in
/// quick support only one the server vouched for.
pub fn click_may_let_in(vouched: bool) -> bool {
    caller::click_may_let_in(in_support_session(), vouched)
}

/// The caller of a relayed login on the Companion that gets in without the
/// person's Allow: the server vouched for it and the device's rule allows
/// it now (A279, [`unattended`]). Any other outcome keeps the Allow prompt.
pub async fn unattended_caller(check: &CallerCheck) -> UnattendedOutcome {
    unattended::unattended_caller(check).await
}

/// Who the caller of a login with the right device password is, when the
/// server names it (#673, the password_caller module): a relayed login with the
/// caller secret, outside a Get help session (where the one-time password
/// names the supporter already). The name is shown, never trusted
/// ([`named_caller`]). None keeps the window's words as before.
pub async fn password_caller(
    secured: bool,
    has_password: bool,
    secret: &str,
    relay_session: Option<&str>,
) -> Option<NamedCaller> {
    if in_support_session() {
        return None;
    }
    let check = password_caller::check_of(secured, has_password, secret, relay_session)?;
    password_caller::named_caller(&check).await
}

/// Who the caller is the person is about to be asked about, when the server
/// confirms it (#1184): a relayed login with the caller secret, outside a
/// Get help session. A password the login brought doesn't
/// matter, the name is about the relay session. Shown, never trusted
/// ([`named_caller`]).
pub async fn prompt_caller(
    secured: bool,
    secret: &str,
    relay_session: Option<&str>,
) -> Option<NamedCaller> {
    if in_support_session() {
        return None;
    }
    let check = caller::caller_check_of(secured, b"", secret, relay_session, false)?;
    password_caller::prompt_caller(&check).await
}

/// Whether a login is let in by click only, whatever the approve mode
/// option says: on the Companion outside a Get help session, installed or
/// not. Its window shows no password, and a password left in the config of
/// an incoming-only app from before would let a caller in unseen.
pub fn click_only() -> bool {
    #[cfg(not(target_os = "ios"))]
    let console_password = crate::nd_device_password::console_password_active();
    #[cfg(target_os = "ios")]
    let console_password = false;
    companion_policy::click_only_with(is_companion_package(), in_support_session(), console_password)
}

/// Logs once that a relayed login without a password wasn't asked about
/// because it carries no caller secret, where this process would have asked
/// (the Companion, a Get help session, the full client with unattended
/// access). True when it logged.
pub fn note_login_without_secret(
    secured: bool,
    password_given: bool,
    secret: &str,
    relay_session: Option<&str>,
) -> bool {
    let would_ask = is_allowed_companion()
        || in_support_session()
        || full_client_approval() == companion_policy::FullClientApproval::Vouched;
    if !would_ask
        || !companion_policy::lacks_only_the_secret(secured, password_given, secret, relay_session)
    {
        return false;
    }
    log::info!("The caller's login carries no caller secret (an older app?): the server is not asked about it, and it needs Allow");
    true
}

/// Whether this process refuses a peer connection that ended its
/// handshake without encryption: the Companion, installed or not, and a Get
/// help session do.
pub fn refuses_unencrypted(secured: bool) -> bool {
    companion_policy::unencrypted_refused(
        secured,
        is_companion_package(),
        in_support_session(),
        crate::platform::is_installed(),
    )
}

/// The organization's say about session approval on the full desktop
/// client; the Companion and quick support keep their own ways. The
/// Companion's package before it is installed takes none of it either: a
/// caller the server vouches for gets in without Allow only on the
/// installed Companion ([`unattended`]).
pub fn full_client_approval() -> companion_policy::FullClientApproval {
    if is_companion_package() || is_quick_support() {
        return companion_policy::FullClientApproval::AsToday;
    }
    unattended::full_client_approval_of(&companion::unattended_policy())
}

/// What the organization's policy does with a login on the full client
/// before its own approve mode (ask_always); None leaves it to the client's
/// settings.
pub fn policy_login(password_given: bool) -> Option<companion_policy::PolicyLogin> {
    companion_policy::policy_login(full_client_approval(), password_given)
}

pub use companion_policy::PolicyLogin;

/// The config option the service sets while this full client follows the
/// device policy of its server ([`companion::apply_full_client_policy`]): it
/// holds a device token for the server (an admin approved the computer, or
/// it joined with an invite link, an enrollment token or the install-time
/// file) and the server answered GET /api/nd/device-policy over HTTPS. It
/// outlives a restart, so the first minutes after a reboot count as before
/// it. Only the service writes it ([`keep_service_options`]).
pub const OPTION_ORG_MANAGED: &str = "nd-org-managed";

/// Whether an organization's server manages this computer: the installed
/// Companion, or a full client that follows its server's device policy
/// ([`OPTION_ORG_MANAGED`]). A server address typed in by hand makes no
/// managed device: the computer has to be enrolled first.
pub fn device_managed() -> bool {
    is_installed_companion() || Config::get_option(OPTION_ORG_MANAGED) == "Y"
}

/// Whether the server stands for who connects: the scam warning stays away,
/// and privacy mode and blocked input are on by default (scam_guard.rs). On a
/// managed device ([`device_managed`]) once an administrator allowed its
/// server (server_rights.rs). The installed Companion's server always does,
/// as an administrator installed it for that server, unless it still waits
/// ([`waits_for_administrator`]).
pub fn server_stands_for_callers() -> bool {
    device_managed() && (is_allowed_companion() || crate::server_rights::granted())
}

/// [`server_stands_for_callers`] by the service's `options`, as the window has
/// them.
pub fn server_stands_for_callers_in(options: &std::collections::HashMap<String, String>) -> bool {
    let managed = options.get(OPTION_ORG_MANAGED).map_or(false, |v| v == "Y");
    (is_installed_companion() && !waits_in(options)) || (managed && crate::server_rights::granted_in(options))
}

/// Keeps the options only the service writes as the service has them in
/// options another process hands it (the window's settings).
pub fn keep_service_options(
    incoming: &mut std::collections::HashMap<String, String>,
    current: &std::collections::HashMap<String, String>,
) {
    for key in [OPTION_ORG_MANAGED, unattended_off::OPTION, crate::headless::OPTION_ORG_SHELL] {
        match current.get(key) {
            Some(value) => {
                incoming.insert(key.to_owned(), value.clone());
            }
            None => {
                incoming.remove(key);
            }
        }
    }
}

/// Whether the server's last sealed decision switched unattended access
/// off, so no permanent password lets anyone in ([`unattended_off`]).
/// Never on NeoDesk Headless, whose device password has the shell's own
/// rules (A282, W108).
pub fn permanent_password_refused() -> bool {
    #[cfg(test)]
    if let Some(refused) = TEST_REFUSED.with(|r| r.get()) {
        return refused;
    }
    unattended_off::permanent_refused_for(&Config::get_option(unattended_off::OPTION), crate::headless::ENABLED)
}

#[cfg(test)]
thread_local! {
    static TEST_REFUSED: std::cell::Cell<Option<bool>> = std::cell::Cell::new(None);
}

/// Sets [`permanent_password_refused`] for this thread's tests until the
/// guard drops, without touching the config other tests read.
#[cfg(test)]
pub fn test_refused(refused: bool) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_REFUSED.with(|r| r.set(None));
        }
    }
    TEST_REFUSED.with(|r| r.set(Some(refused)));
    Reset
}

/// An administrator of the device clears the server's decision
/// (`--clear-unattended-access`), for a device that left NeoDesk: its
/// permanent password works as set again until a NeoDesk server's next
/// sealed answer says otherwise. True when there was one.
pub fn clear_unattended_access() -> bool {
    let had = Config::get_option(unattended_off::OPTION);
    if had.is_empty() {
        return false;
    }
    Config::set_option(unattended_off::OPTION.to_owned(), String::new());
    log::info!("An administrator of this device cleared the server's unattended access ({had})");
    // The device audit file says so (W109); a value that doesn't read was
    // off, as the refusal reads it
    let old = hbb_common::audit::ServerDecision::parse(&had).unwrap_or(hbb_common::audit::ServerDecision::Off);
    crate::device_audit::emit(hbb_common::audit::DeviceEvent::UnattendedChanged(
        hbb_common::audit::AccessChange::ServerDecision { old },
    ));
    true
}

/// Takes the server's decision about unattended access from a sealed
/// heartbeat answer (`field` is its `unattended_access`). Call it only for
/// an answer whose envelope opened and verified.
pub fn note_unattended_access(field: Option<&serde_json::Value>) {
    // NeoDesk Headless takes no decision: nobody is at it to allow a
    // session (W108)
    if crate::headless::ENABLED {
        return;
    }
    let field = match field {
        None => unattended_off::Field::Missing,
        Some(serde_json::Value::String(text)) => unattended_off::Field::Text(text),
        Some(_) => unattended_off::Field::Other,
    };
    let Some(next) = unattended_off::stored_after(field) else {
        return;
    };
    let now = Config::get_option(unattended_off::OPTION);
    if now != next {
        log::info!(
            "The server's unattended access for this device: {} (was {}); the permanent password {}",
            if next.is_empty() { "none" } else { next },
            if now.is_empty() { "none" } else { now.as_str() },
            if unattended_off::permanent_refused(next) { "lets nobody in" } else { "works as set" }
        );
        Config::set_option(unattended_off::OPTION.to_owned(), next.to_owned());
    }
    end_permanent_password_sessions(next);
}

/// Ends the open sessions the permanent password let in when the kept
/// decision `stored` refuses it (#1040). Each answer that says "off" looks
/// again, so a login that got past the refusal while the answer came in
/// ends with the next one.
fn end_permanent_password_sessions(stored: &str) {
    let ids = unattended_off::sessions_to_end(
        stored,
        crate::headless::ENABLED,
        &crate::server::sessions_by_permanent_password(),
    );
    if ids.is_empty() {
        return;
    }
    log::info!(
        "The server switched unattended access off: ending {} session(s) the permanent password let in ({ids:?})",
        ids.len()
    );
    crate::hbbs_http::sync::end_sessions(ids, crate::hbbs_http::sync::EndWhy::UnattendedOff);
}

/// What the caller hears when ask_always refuses its password.
pub const POLICY_PASSWORD_REFUSED: &str = "The organization of this computer requires the person at the computer to allow each session. Connect without a password and wait for them to accept.";

/// Whether the logon screen fallback may take a permanent password: never
/// on the Companion, installed or not, which has none (A279).
pub fn logon_screen_password_allowed(option_on: bool, on_logon_screen: bool) -> bool {
    companion_policy::logon_screen_password_allowed(option_on, on_logon_screen, is_companion_package())
}

/// The notification at the start of an unattended session, shown by the
/// connection manager in the signed-in person's session.
pub fn show_unattended_notice(name: &str, company: &str) {
    unattended::show_notice(name, company);
}

/// The branding's company name, as the process that syncs it has it.
pub fn branding_company() -> String {
    hbb_common::config::LocalConfig::get_option(config::keys::OPTION_BRANDING_COMPANY_NAME)
        .trim()
        .to_owned()
}

/// The connections of this process that wait for the person to accept in
/// the connection manager, oldest first, with the name each gave.
#[derive(Default)]
pub(crate) struct Requests(Mutex<Vec<(i32, String)>>);

impl Requests {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    /// A connection asks (authorized false) or was let in (true).
    pub(crate) fn note(&self, conn_id: i32, name: &str, authorized: bool) {
        let mut list = self.0.lock().unwrap();
        list.retain(|(id, _)| *id != conn_id);
        if !authorized {
            list.push((conn_id, name.to_owned()));
        }
    }

    /// The connection closed.
    pub(crate) fn gone(&self, conn_id: i32) {
        self.0.lock().unwrap().retain(|(id, _)| *id != conn_id);
    }

    /// The name of the newest connection that still waits.
    pub(crate) fn newest(&self) -> Option<String> {
        self.0.lock().unwrap().last().map(|(_, name)| name.clone())
    }
}

static REQUESTS: Requests = Requests::new();

/// The connection `conn_id` asks the person (authorized false) or was let
/// in; the quick support window follows it.
pub fn note_request(conn_id: i32, name: &str, authorized: bool) {
    if in_support_session() {
        REQUESTS.note(conn_id, name, authorized);
    }
}

/// The connection `conn_id` was let in or closed.
pub fn request_gone(conn_id: i32) {
    REQUESTS.gone(conn_id);
}

/// The running app as quick support sees it. The server runs in this
/// process.
struct AppHost;

impl support::SupportHost for AppHost {
    fn device(&self) -> DeviceIdentity {
        DeviceIdentity::of_this_device(Config::get_id())
    }

    fn redeemed(&self, console: &Console, redeemed: &support::Redeemed) {
        *OFFER.lock().unwrap() = Offer::of(console, redeemed);
    }

    fn apply_server(&self, server: &ServerSettings) {
        // The one-time password goes to the supporter; without it the
        // person accepts by click only a caller the server vouches for.
        for (key, value) in quick_support_options() {
            Config::set_option(key.to_owned(), value.to_owned());
        }
        // An earlier session in this config folder stopped the service.
        Config::set_option("stop-service".to_owned(), "".to_owned());
        password_security::update_temporary_password();
        for (key, value) in join::option_changes(server) {
            Config::set_option(key.to_owned(), value);
        }
        crate::hbbs_http::neodesk::take_branding_of_invite();
        // Start this run's registration from scratch, so registered() can't
        // read a confirmation left from an earlier server.
        Config::set_key_confirmed(false);
        Config::reset_online();
        crate::RendezvousMediator::restart();
    }

    fn set_grants(&self, grants: Grants) {
        *GRANTS.lock().unwrap() = grants;
    }

    fn password(&self) -> String {
        password_security::temporary_password()
    }

    fn registered(&self) -> bool {
        // The server took the key (RegisterPkResponse OK) and the device is
        // online. online alone is too early: a RegisterPeerResponse that
        // carries request_pk already counts as online, before the server has
        // the key.
        Config::get_key_confirmed() && hbb_common::config::get_online_state() > 0
    }

    fn in_session(&self) -> bool {
        !crate::server::AUTHED_CONNS.lock().unwrap().is_empty()
    }

    fn asking(&self) -> Option<String> {
        REQUESTS.newest()
    }

    fn caller_channel(&self, channel: Option<caller::Channel>) {
        match channel {
            Some(channel) => caller::open(channel),
            None => caller::close(),
        }
    }

    fn shut_down(&self) {
        // Nobody is vouched for once the session ends here
        caller::close();
        Config::set_option("stop-service".to_owned(), "Y".to_owned());
        crate::hbbs_http::sync::disconnect(crate::Connection::alive_conns());
        password_security::update_temporary_password();
        crate::RendezvousMediator::restart();
    }
}

/// Handles `--join <link or code>` and a support link as the only argument.
/// None lets `core_main` go on.
pub fn core_main_hook(args: &[String]) -> Option<Option<CoreMainAction>> {
    #[cfg(windows)]
    if companion_move::run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        return Some(None);
    }
    if let Some(action) = install_companion_command(args) {
        return Some(action);
    }
    // A quick support file started on a computer with the installed
    // Companion: the Companion runs the session with the computer's own ID
    if is_quick_support() {
        let link = PENDING
            .lock()
            .unwrap()
            .as_ref()
            .filter(|invite| invite.kind == Some(Kind::Support))
            .and_then(Invite::deep_link);
        if link.map_or(false, |link| companion::hand_to_companion(&link)) {
            return Some(None);
        }
    }
    let text = invite_argument(args)?;
    let invite = match link::parse(text) {
        Ok(invite) => invite,
        Err(_) if args[0] == "--join" => exit_with(&OnboardError::NotALink, ""),
        Err(_) => return None,
    };
    match invite.kind {
        Some(Kind::Support) if !is_quick_support() && companion::installed() => {
            Some(open_in_companion(text))
        }
        Some(Kind::Support) => Some(start_quick_support_process(invite)),
        _ if args[0] == "--join" => {
            if let Some(refusal) = cli_join_refusal(&invite) {
                say_to(&refusal, true);
                std::process::exit(1);
            }
            match asked_of(args, invite.console.is_some()) {
                Ok(asked) => Some(cli_join(invite, &asked)),
                Err(err) => {
                    say_to(&err, true);
                    std::process::exit(1);
                }
            }
        }
        _ => None,
    }
}

/// The arguments of a `--join` beside its link. Err names a bad one, before the
/// code is used.
fn asked_of(args: &[String], link: bool) -> Result<Asked, String> {
    let mut asked = join_server(args, link)?;
    if crate::headless::ENABLED {
        asked.shell = Some(crate::headless::join_shell(args, crate::headless::invoking_user().as_deref())?);
    }
    Ok(asked)
}

/// A support link of its own server opened in the installed Companion (a
/// browser link): the service runs the session and the Companion's window
/// shows it.
fn open_in_companion(text: &str) -> Option<CoreMainAction> {
    if let Some(link) = companion::own_support_link(text) {
        companion::ask_service(json!({ "do": "start", "link": link }));
    }
    if crate::check_process("", true) {
        // The window that runs comes up for the session
        return None;
    }
    Some(CoreMainAction::StartUi(Vec::new()))
}

/// Prints for the command line. On Windows, where the client has no console
/// of its own, see cli_output.rs (L521).
fn say(text: &str) {
    say_to(text, false);
}

fn say_to(text: &str, error: bool) {
    #[cfg(windows)]
    if cli_output::say(&mut cli_output::Process, text, error) == cli_output::Channel::MessageBox {
        crate::platform::message_box(text, true);
    }
    #[cfg(not(windows))]
    if error {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
}

fn exit_with(err: &OnboardError, server: &str) -> ! {
    say_to(&err.message(server), true);
    std::process::exit(1);
}

/// Why a `--join` may not move this computer to the invite's server: an
/// installed computer that has a server joins another one only with
/// administrator rights, as the Server page asks for them (join_rights.rs).
/// A bare code goes to the console of the earlier join.
fn cli_join_refusal(invite: &Invite) -> Option<String> {
    let installed = crate::platform::is_installed();
    let admin = crate::core_main::is_root();
    if !installed || admin {
        return None;
    }
    let current = crate::ipc::get_options()
        .get(config::keys::OPTION_CUSTOM_RENDEZVOUS_SERVER)
        .cloned()
        .unwrap_or_default();
    let host = invite
        .console
        .clone()
        .or_else(known_console)
        .map(|c| c.host_port());
    join_rights::join_refusal(installed, admin, &current, host.as_deref())
}

/// What a command-line `--join` does with this computer's management on Linux.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum ManagedJoin {
    /// Joins without managing; the root service does no work for the server.
    Ordinary,
    /// A Desktop --join as root from an https join link: becomes managed.
    Manage,
}

/// Whether a command-line `--join` makes the computer managed. Only a Desktop
/// (not Headless, not a Companion) as root from a join link that names its
/// console over https; the others join as before. A Companion is left out: it
/// is unpacked without a package manager, so nothing would clean up when it is
/// removed, and a Linux Companion stays nudge-only as before.
#[cfg(target_os = "linux")]
fn managed_join(headless: bool, companion: bool, root: bool, has_console: bool, console_https: bool) -> ManagedJoin {
    if !headless && !companion && root && has_console && console_https {
        ManagedJoin::Manage
    } else {
        ManagedJoin::Ordinary
    }
}

/// The context a managing join needs: a Desktop (not Headless, not a
/// Companion) as root. The pre-join refusal and the "needs https to manage"
/// hint both use it, so a Companion — whose one-line install joins as root on
/// every server — gets neither.
#[cfg(target_os = "linux")]
fn managing_desktop_as_root(headless: bool, companion: bool, root: bool) -> bool {
    !headless && !companion && root
}

/// Whether this Desktop is already managed: a Desktop install file names a
/// server of its own.
#[cfg(target_os = "linux")]
fn is_already_managed() -> bool {
    crate::headless::install_file_text()
        .map(|text| install_file::InstallFile::parse(&text))
        .map_or(false, |f| f.is_desktop() && !f.server.trim().is_empty())
}

/// Whether this managed join moves the computer from one server to another, so
/// a former server's service key is still on disk (the service replaces it
/// only on its restart). Reads the install-time file as it is before the join
/// writes the new one.
#[cfg(target_os = "linux")]
fn managed_server_changing(joined: &join::Joined) -> bool {
    crate::headless::install_file_text()
        .map(|text| install_file::InstallFile::parse(&text))
        .map_or(false, |prior| {
            join_changes_server(&prior, &joined.server.id_server, &joined.server.key)
        })
}

/// Whether a managed join moves the computer off the server a prior install
/// file named: the former server's key is then still on disk until the service
/// replaces it, so its fingerprint must not be shown. The service decides by
/// the key (settle_server), so a server set up anew under the same address but
/// with another key counts as a change too; a different address does as well.
/// A fresh join (no prior Desktop file) or a re-join of the very same server is
/// not a change.
#[cfg(target_os = "linux")]
fn join_changes_server(prior: &install_file::InstallFile, new_id_server: &str, new_key: &str) -> bool {
    prior.is_desktop()
        && !prior.server.trim().is_empty()
        && (prior.key.trim() != new_key.trim() || prior.server.trim() != new_id_server.trim())
}

/// `--join` with a join link or code: joins, prints the result and exits.
fn cli_join(invite: Invite, asked: &Asked) -> Option<CoreMainAction> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let _user_main_ipc_scope = crate::core_main::by_administrator().then(crate::ipc::UserMainIpcScope::new);
    let server = invite
        .console
        .clone()
        .or_else(known_console)
        .map(|c| c.host_port())
        .unwrap_or_default();
    let administrator = crate::core_main::by_administrator();
    let kept = || crate::ipc::command::options().unwrap_or_else(Config::get_options);
    let before = if administrator { kept() } else { HashMap::new() };
    // An administrator, who names the server in the command
    #[cfg(windows)]
    let link = invite.deep_link().filter(|_| companion::installed() && crate::core_main::is_root());
    // The key says in the answer whether it counts
    #[cfg(windows)]
    let agreed = match &invite.console {
        Some(console) if link.is_some() && !console.https && asked.key.is_none() => {
            companion_move::ask_before_command(console, script_hint(asked, false))
                .unwrap_or_else(|err| exit_with(&err, &server))
        }
        _ => None,
    };
    #[cfg(windows)]
    if let Some(link) = &link {
        companion_move::offer(link);
    }
    // Only a Desktop --join as root from an https join link manages this
    // computer from the server the link names. An http link or a bare code
    // joins as before.
    #[cfg(target_os = "linux")]
    let (headless, companion, root) =
        (crate::headless::ENABLED, is_companion_package(), crate::core_main::is_root());
    #[cfg(target_os = "linux")]
    let managed = managed_join(
        headless,
        companion,
        root,
        invite.console.is_some(),
        invite.console.as_ref().map_or(false, |c| c.https),
    );
    // This computer is managed already and this join would not manage it:
    // refuse before the code is spent, and leave the managing file as it is.
    #[cfg(target_os = "linux")]
    if managed == ManagedJoin::Ordinary && managing_desktop_as_root(headless, companion, root) && is_already_managed()
    {
        say_to(
            "This computer is managed by its server. Leave that first: sudo neodesk --leave-server.",
            true,
        );
        std::process::exit(1);
    }
    #[cfg(windows)]
    let ask = |joined: &Joined, why: &str, script: &str| {
        companion_move::allow_for_command(joined, agreed.as_ref(), (why, script))
    };
    #[cfg(windows)]
    let question = link.is_some().then_some(&ask as &MoveQuestion);
    #[cfg(not(windows))]
    let question = None;
    match join_if(invite.console, &invite.code, &|joined, answered| accept_asked(joined, answered, asked, question)) {
        Ok((joined, answered)) => {
            let mut text = joined_line(&answered, &joined.device_name, &Config::get_id());
            let waiting = (administrator && !answered.https).then(kept).filter(crate::server_rights::needs_word);
            let different = waiting.as_ref().is_some_and(|options| !crate::server_rights::keeps_allowed(options, &before));
            #[cfg(target_os = "linux")]
            let unmanaged = administrator && !crate::headless::ENABLED && managed == ManagedJoin::Ordinary;
            #[cfg(not(target_os = "linux"))]
            let unmanaged = false;
            let because = waiting.as_ref().map(|_| waits_because(&joined, &answered, asked));
            let why = because.as_ref().map(|(why, _)| why.as_str());
            if unmanaged {
                if different {
                    text += "\nThis is a different server than the one that was allowed here before.";
                }
                let notice = unmanaged_notice(why, asked.key.is_some(), is_companion_package());
                if !notice.is_empty() {
                    text += &format!("\n{notice}\n");
                }
            } else if let Some(why) = why {
                text += &waiting_notice(why, different, asked.key.is_some());
            }
            if let Some(options) = waiting {
                let mut allowed = false;
                if at_terminal() {
                    say(&text);
                    text.clear();
                    allowed = allow_joined(&options);
                } else {
                    text += &server_to_compare(&options);
                }
                if !allowed {
                    let to = if unmanaged { "To let it run tasks as the person who is signed in, and set the password and settings" } else { "To allow it" };
                    text += &format!("{to}, run: {}", crate::server_rights::command());
                    if because.is_some_and(|(_, api_helps)| api_helps) {
                        text += &format!("\n{}", script_hint(asked, true));
                    }
                }
            }
            if !text.is_empty() {
                say(text.trim_end());
            }
            // A root --join on a Linux desktop with a join link makes this a
            // managed computer: write the file here, behind the notice, so a
            // join in a window or at start stays an ordinary join. Say so, so
            // nobody learns it from a task that runs as root later, and restart
            // the service so it and the person's --server reload the file and
            // show the server fixed at once (not only next time).
            #[cfg(target_os = "linux")]
            if managed == ManagedJoin::Manage {
                // A former server's key may still be on disk; the service
                // replaces it only on its restart. So a join that changes the
                // server must not read the key before the restart, or it would
                // show the old server's fingerprint.
                let changing = managed_server_changing(&joined);
                if let Err(err) = write_desktop_managed_file(&joined) {
                    exit_with(&err, &server);
                }
                let api = desktop_managed_file(&joined).api;
                match crate::root_channel::api_reachable(&api) {
                    Ok(()) => say(&managed_notice(&answered, &joined.server.id_server)),
                    Err(why) => say_to(
                        &format!(
                            "This computer is now managed by its server, but it can't reach that server's \
                             device API at {api} ({why}). The service presents its key over that address, so \
                             until it is reachable no approval will appear in the console. Make it reachable \
                             from this computer, or set the server's device API address there. \
                             End this with sudo neodesk --leave-server.",
                        ),
                        true,
                    ),
                }
                // A fresh join: the running service makes the key within
                // seconds and this command reads it before the restart (the
                // restart's stop ends processes named "neodesk --", this one
                // among them, so it must not still be waiting then).
                if !changing {
                    if let Some(fp) = crate::root_channel::service_key_fingerprint_soon() {
                        say(&format!(
                            "The service's key fingerprint is {fp}. The console shows the same next to \
                             this computer's approval; approve it only if they match.",
                        ));
                    }
                }
                if !restart_service_detached() {
                    say_to(
                        "Couldn't restart the service now; it takes the change on its next start, \
                         or run: sudo systemctl restart neodesk",
                        true,
                    );
                }
                if changing {
                    say(
                        "This computer was managed by another server; the service makes a new key for \
                         this one after it restarts. Read its fingerprint with sudo neodesk --service-key \
                         and compare it with the console before approving.",
                    );
                }
            }
            None
        }
        // Its service has a socket that only root reaches
        #[cfg(target_os = "linux")]
        Err(OnboardError::NoService) if crate::headless::ENABLED && !crate::core_main::is_root() => {
            say_to("Run it with sudo: the service's settings belong to root.", true);
            std::process::exit(1);
        }
        Err(err) => exit_with(&err, &server),
    }
}

/// Why the server of a join waits for the administrator's word, and whether
/// `--api` would make it count ([`vouched`]).
fn waits_because(joined: &Joined, answered: &Console, asked: &Asked) -> (String, bool) {
    let unknown = asked.key.as_ref().and_then(|_| unknown_address(joined, answered, asked));
    let Some((what, address)) = unknown else {
        return ("The join went over plain HTTP".to_owned(), false);
    };
    let plain = crate::server_rights::plain_address(&address).is_some();
    let where_it_is = if Console::from_base(&address).is_some_and(|at| at.host == answered.host) {
        "has more in it than a host and a port"
    } else {
        "is on another host than the link"
    };
    let why = format!("The key is right, but the server's {what} {} {where_it_is}", printable(&address));
    (why, what == "API address" && plain)
}

/// What `--join` adds when the server waits for the administrator's word.
/// `different`: another one was allowed here before. `right_key`: it has the key
/// after `--key`.
fn waiting_notice(why: &str, different: bool, right_key: bool) -> String {
    let before = if different {
        "This is a different server than the one that was allowed here before.\n"
    } else {
        ""
    };
    let script = if right_key {
        ""
    } else {
        " In a script, add --key and the server's key to the command."
    };
    format!("\n{before}{why}, so the server can't manage this computer until an administrator allows it.{script}\n")
}

fn at_terminal() -> bool {
    use std::io::{stdin, stdout, IsTerminal};
    stdin().is_terminal() && stdout().is_terminal()
}

/// What an administrator does with the key they are shown after a join.
const COMPARE_KEY: &str = "The console shows the server's key under Devices, Add devices, Manual setup. Compare the two.";

/// The server and its key for the output of a join that asks nothing, as
/// `--allow-server` shows them. "" for one that can't be shown plainly.
fn server_to_compare(options: &HashMap<String, String>) -> String {
    crate::server_rights::Shown::of(options)
        .and_then(|shown| shown.hosts().map(|hosts| format!("Server: {hosts}\nKey: {}\n{COMPARE_KEY}\n", shown.key)))
        .unwrap_or_default()
}

/// How long `--join` waits for the answer to its question.
const ANSWER_WAIT: Duration = Duration::from_secs(120);

/// Shows the administrator the server they joined, as `--allow-server` does,
/// and asks once. False without a yes.
fn allow_joined(options: &HashMap<String, String>) -> bool {
    let shown = crate::server_rights::Shown::of(options);
    let allowed = crate::core_main::allow_server(shown, crate::server_rights_audit::Way::CommandLine, |hosts, _, _| {
        println!("{COMPARE_KEY}");
        let question = if works_as_person() {
            format!("Allow {hosts} to run tasks on this computer as the person who is signed in, and to set its password and settings?")
        } else {
            format!("Allow {hosts} to manage this computer and install software on it?")
        };
        println!("{question} Type y and press Enter. Anything else declines, and so does no answer in two minutes.");
        said_yes(ANSWER_WAIT, || {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).ok().map(|_| line)
        })
    });
    allowed.unwrap_or_else(|err| {
        println!("{err}");
        false
    })
}

/// Whether the line that `read` waits for is a yes and comes in time. A program
/// that runs in a hidden console has a terminal, and nobody who answers there.
fn said_yes(wait: Duration, read: impl FnOnce() -> Option<String> + Send + 'static) -> bool {
    let (tell, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tell.send(read());
    });
    let line = answer.recv_timeout(wait).ok().flatten().unwrap_or_default();
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Whether the server's work runs as the person who is signed in: on Linux,
/// where it doesn't manage the computer.
#[cfg(target_os = "linux")]
pub fn works_as_person() -> bool {
    !crate::headless::ENABLED && !is_already_managed()
}

#[cfg(not(target_os = "linux"))]
pub fn works_as_person() -> bool {
    false
}

/// What `--join` as root adds on a Linux computer that the server doesn't
/// manage. `waits`: why the server isn't allowed yet ([`waits_because`]). `right_key`: it has the key
/// after `--key`. `companion`: no link makes this one managed.
fn unmanaged_notice(waits: Option<&str>, right_key: bool, companion: bool) -> String {
    const LINK: &str = "(that takes a join link that starts with https://)";
    match (waits, right_key) {
        (Some(why), _) if companion => format!("{why}, so the server may not run tasks on this computer or set its password and settings yet."),
        (Some(why), false) => format!("{why}, so the server doesn't manage this computer as root {LINK} and may not run tasks on it or set its password and settings yet."),
        (Some(why), true) => format!("{why}, so the server may not run tasks on this computer or set its password and settings yet. It doesn't manage it as root either {LINK}."),
        (None, _) if companion => String::new(),
        (None, true) => format!("The key is right, so the server may run tasks on this computer as the person who is signed in, and set its password and settings, but it doesn't manage it as root {LINK}."),
        (None, false) => format!("The server may run tasks on this computer as the person who is signed in, and set its password and settings, but it doesn't manage it as root {LINK}."),
    }
}

/// What a Desktop `--join` as root prints beyond the join line: this computer
/// is managed now, and the service's key waits for approval.
#[cfg(target_os = "linux")]
fn managed_notice(answered: &Console, id_server: &str) -> String {
    let server = if id_server.is_empty() { answered.host_port() } else { id_server.to_owned() };
    format!(
        "This computer is now managed by {server} with full rights, also while nobody is signed in. \
         Its service key waits for approval in the console at {}; until an administrator approves it there, \
         the server takes no work over the service. To end this: sudo neodesk --leave-server.",
        answered.host_port(),
    )
}

/// The systemctl binary by full path, `/usr/bin` or `/bin`: under a sudo
/// without secure_path a bare "systemctl" would run the first one in the
/// caller's PATH.
#[cfg(target_os = "linux")]
fn systemctl_path() -> Option<&'static str> {
    ["/usr/bin/systemctl", "/bin/systemctl"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
}

/// Restarts the Desktop service so it and the person's --server reload their
/// settings, without killing this command. The Desktop unit stops its session
/// processes by name (`pkill -f "neodesk --"`, res/neodesk.service), which
/// would also end this `neodesk --join` / `neodesk --leave-server`. So the
/// restart runs detached in its own session, and this command returns before
/// the stop's pkill fires; systemctl itself is no "neodesk --" and survives.
#[cfg(target_os = "linux")]
fn restart_service_detached() -> bool {
    use std::os::unix::process::CommandExt;
    let Some(systemctl) = systemctl_path() else {
        return false;
    };
    let mut command = std::process::Command::new(systemctl);
    command
        .args(["restart", "neodesk"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Its own session, so the pkill of the old service's processes and this
    // command's exit don't take it down.
    unsafe {
        command.pre_exec(|| {
            let _ = hbb_common::libc::setsid();
            Ok(())
        });
    }
    command.spawn().is_ok()
}

/// What `--leave-server` decides before it withdraws the server, split out for a
/// test. With no file of its own, only a clear "not allowed" from the service
/// (`Some(false)`) means there is nothing to leave. Silence (`None`, the service
/// is down) can't be read as not allowed: a first run may have removed the file
/// and failed, so the server can still be allowed, and this asks for the service
/// and ends with an error rather than report success.
#[cfg(target_os = "linux")]
#[derive(PartialEq, Eq, Debug)]
enum LeaveFirst {
    NothingToLeave,
    ServiceUnreachable,
    Proceed,
}

#[cfg(target_os = "linux")]
fn leave_first_step(has_file: bool, server_allowed: Option<bool>) -> LeaveFirst {
    if has_file {
        return LeaveFirst::Proceed;
    }
    match server_allowed {
        Some(false) => LeaveFirst::NothingToLeave,
        None => LeaveFirst::ServiceUnreachable,
        Some(true) => LeaveFirst::Proceed,
    }
}

/// A new install of a Desktop package starts unmanaged. The package runs this
/// as root before the service starts (`--new-install`, settings_import.rs):
/// a Desktop install-time file and the service key are removed, and the note
/// that an administrator allowed the server is set to `none`
/// ([`crate::server_rights::withdraw_by`]). The note is written, not deleted,
/// because a missing note reads as the first run of a version and allows the
/// server that is set ([`crate::server_rights::settle`]). It touches only
/// files this Desktop owns, and never a Headless install-time file. An upgrade
/// keeps all three.
#[cfg(target_os = "linux")]
pub fn clear_managed_server_for_new_install() {
    let path = crate::headless::install_file_path();
    let is_desktop = std::fs::read_to_string(&path)
        .ok()
        .map_or(false, |text| install_file::InstallFile::parse(&text).is_desktop());
    if is_desktop {
        let _ = std::fs::remove_file(&path);
    }
    let _ = std::fs::remove_file("/etc/neodesk/service-key");
    crate::server_rights::withdraw_by(crate::server_rights_audit::Way::Installer);
}

/// `--leave-server` as root ends a managed Desktop on Linux: the install-time
/// file and the service's key go, the service starts again and finds no
/// server, so the person may set one of their own. The reverse of a root
/// `--join`. It touches only a file that is this Desktop's own.
#[cfg(target_os = "linux")]
pub fn cli_leave_server() -> ! {
    if crate::headless::ENABLED {
        say_to("NeoDesk Headless leaves its server with --enroll.", true);
        std::process::exit(1);
    }
    if !crate::core_main::is_root() {
        say_to("Run it with sudo: the file that names the managing server belongs to root.", true);
        std::process::exit(1);
    }
    use crate::ipc::command::{hand_over, server_still_allowed, Change, Taken};
    let path = crate::headless::install_file_path();
    let has_file = std::fs::read_to_string(&path)
        .ok()
        .map_or(false, |text| install_file::InstallFile::parse(&text).is_desktop());
    // There is something to leave while a file names this Desktop's server or
    // the service still allows it by an administrator's note. With no file the
    // service's word decides, and only a clear "no" ends here: silence is not a
    // "no", because a first run may have removed the file and then failed, so
    // the server can still be allowed and this run must finish the job.
    match leave_first_step(has_file, server_still_allowed()) {
        LeaveFirst::NothingToLeave => {
            say("This computer has no managing server of its own, so there is nothing to leave.");
            std::process::exit(0);
        }
        LeaveFirst::ServiceUnreachable => {
            say_to(
                "The NeoDesk service didn't answer, so whether a server is still allowed can't be read. \
                 Start the service (systemctl start neodesk) and run it again. If it can't be started, \
                 removing NeoDesk takes the server's rights away too.",
                true,
            );
            std::process::exit(1);
        }
        LeaveFirst::Proceed => {}
    }
    // The running service takes the administrator's word for the server back
    // itself, over its channel (server_rights.rs, ipc/command.rs): it writes
    // its own root settings, so neither a sudo -E that keeps the person's
    // $HOME nor a running copy writing the old word back can leave the server
    // allowed. Only a change the running service took counts (Taken::File
    // would be this command writing the file, the person's under sudo -E). The
    // command can't restart the service and live (the unit's pkill ends it by
    // name), so a service that doesn't answer ends here to be run again.
    if !matches!(hand_over(Change::WithdrawServer), Ok(Taken::Running)) {
        say_to(
            "The NeoDesk service did not take the server's rights back, so this computer may still be managed. \
             Start the service (systemctl start neodesk) and run it again.",
            true,
        );
        std::process::exit(1);
    }
    // Only "not found" means a file is already gone; any other error is told
    // and ends here, because the server would still name or manage the
    // computer. Remove the key first and the file (the "this is ours" marker)
    // last, so a failure leaves something to run against again.
    let remove = |p: &std::path::Path| match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{} could not be removed: {e}", p.display())),
    };
    if let Err(why) = remove(std::path::Path::new("/etc/neodesk/service-key")) {
        say_to(&why, true);
        say_to("The managing server's file is kept, so you can run it again.", true);
        std::process::exit(1);
    }
    if let Err(why) = remove(&path) {
        say_to(&why, true);
        std::process::exit(1);
    }
    // Confirm with the service itself (its own note, not this process's fixed
    // server from the file just removed; the root service answers with nobody
    // signed in). Silence is "couldn't check", not success. The service holds
    // the withdrawn word already, so this needs no restart.
    match server_still_allowed() {
        Some(false) => {}
        Some(true) => {
            say_to(
                "The server is still allowed on this computer, so the change did not hold. \
                 Check the NeoDesk service (systemctl status neodesk) and run it again.",
                true,
            );
            std::process::exit(1);
        }
        None => {
            say_to(
                "NeoDesk couldn't confirm with its service that the server's rights are gone. \
                 Check the service (systemctl status neodesk) and run it again.",
                true,
            );
            std::process::exit(1);
        }
    }
    say(
        "This computer is still with its server but no longer managed by it: the service takes no more work, \
         and the server has full rights again only after sudo neodesk --allow-server.",
    );
    // The person's --server also drops the fixed server the moment the service
    // tells it no file names one (root_channel.rs talk), so it stops counting
    // the server allowed (fixed_by_install) without the restart. Restart it too
    // so that takes effect at once; print it as the last line, before the pkill
    // of the old processes can end this command. A failed restart is said and
    // ends 1, since otherwise the person's --server could still allow it.
    say("Restarting the service so the change takes effect.");
    if !restart_service_detached() {
        say_to("Couldn't restart the service. Run: sudo systemctl restart neodesk", true);
        std::process::exit(1);
    }
    std::process::exit(0);
}

/// A support link: runs this process as the quick support app, with the
/// server in this process. Without a screen (Linux without a display) the
/// person answers in the terminal.
fn start_quick_support_process(invite: Invite) -> Option<CoreMainAction> {
    let Some(console) = invite.console.clone().or_else(known_console) else {
        exit_with(&OnboardError::NeedsServer, "");
    };
    std::thread::spawn(|| crate::start_server(false, false));
    start_support(console, invite.code);
    if has_screen() {
        return Some(CoreMainAction::StartUi(Vec::new()));
    }
    run_in_terminal();
    None
}

fn has_screen() -> bool {
    #[cfg(target_os = "linux")]
    {
        let set = |name: &str| std::env::var(name).map_or(false, |v| !v.is_empty());
        set("DISPLAY") || set("WAYLAND_DISPLAY")
    }
    #[cfg(not(target_os = "linux"))]
    true
}

/// Quick support in a terminal: the consent question on stdin, then
/// "end" stops the session.
fn run_in_terminal() {
    use std::io::BufRead;
    let (lines_tx, lines_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if lines_tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut shown = State::default();
    loop {
        let state = STATE.get();
        if state != shown {
            print_terminal_state(&state, &shown);
            shown = state.clone();
        }
        match state.phase {
            Phase::SupportEnded | Phase::SupportExpired => return,
            Phase::SupportConnecting if state.error.is_some() => std::process::exit(1),
            _ => {}
        }
        // Lines typed before the question are kept for it.
        let takes_input = matches!(
            state.phase,
            Phase::SupportConsent | Phase::SupportWaiting | Phase::SupportInSession
        );
        if !takes_input {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let line = lines_rx.recv_timeout(Duration::from_millis(250));
        if line == Err(mpsc::RecvTimeoutError::Disconnected) {
            // The input is closed, and then the line above doesn't wait
            std::thread::sleep(Duration::from_millis(250));
        }
        if let Ok(line) = line {
            let line = line.trim().to_ascii_lowercase();
            match state.phase {
                Phase::SupportConsent => {
                    consent(line == "y" || line == "yes", Grants::default())
                }
                _ if matches!(line.as_str(), "end" | "stop" | "q") => end_support(),
                _ => {}
            }
        }
    }
}

fn print_terminal_state(state: &State, before: &State) {
    let supporter = state.supporter_name.clone().unwrap_or_default();
    let server = state.server.clone().unwrap_or_default();
    let new_error = state.error.is_some() && state.error != before.error;
    if state.phase == before.phase && !new_error {
        return;
    }
    match (state.phase, state.error.as_deref()) {
        (Phase::SupportConnecting, None) => println!("Getting your support session ready ({server})…"),
        (Phase::SupportConnecting, Some(_)) => {
            println!("{}", state.error_text.clone().unwrap_or_default())
        }
        (Phase::SupportConsent, _) => {
            let company = state
                .company
                .as_ref()
                .map(|c| format!(" from {c}"))
                .unwrap_or_default();
            println!("{supporter}{company} wants to see your screen to help you.");
            println!(
                "If you allow it, {supporter} can see your screen and use your mouse and keyboard. Copying text and sending files stay off."
            );
            println!("Allow? Type y and press Enter. Anything else declines.");
        }
        (Phase::SupportWaiting | Phase::SupportInSession, Some(_)) if new_error => {
            println!("{}", state.error_text.clone().unwrap_or_default())
        }
        (Phase::SupportWaiting, _) => {
            println!("Waiting for {supporter} to connect. Type end and press Enter to stop.")
        }
        (Phase::SupportInSession, _) => println!("{supporter} is connected."),
        (Phase::SupportEnded, Some("declined")) => println!("You declined. {supporter} has been told."),
        (Phase::SupportEnded, _) => println!("The session has ended."),
        (Phase::SupportExpired, _) => {
            println!("This link has expired. Support links work for one hour and only once.")
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
