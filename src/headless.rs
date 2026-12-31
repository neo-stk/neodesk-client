//! NeoDesk Headless: the service-only build for servers without a desktop
//! (A281 to A285; server side in neodesk-server, PROTOCOL.md "Shell and
//! file callers").
//!
//! Built with `--features headless`, without the Flutter window. It joins
//! from the command line (`neodesk --join <link>` with `--shell-user` and
//! `--allow-root-shell`), runs as a service and keeps its `--server`
//! running whether or not anyone is signed in at the computer. It takes
//! terminal and file sessions only; a screen session finds no display.
//!
//! - Identity: its signed heartbeat names the product `neodesk-headless`,
//!   the account its shell runs as and whether it takes root from the
//!   console ([`heartbeat_fields`]).
//! - Way in: a relayed terminal or file login without a password asks
//!   `POST /api/nd/shell/caller` with the device token ([`ask`]). Vouched,
//!   it gets in without anyone clicking Allow and the terminal runs as the
//!   answer's `run_as`. Not vouched, it is refused with the server's reason.
//!   The organization's `shell_login: device_password`, or a server that
//!   doesn't know the route (404), leaves the device password as the only
//!   way in.
//! - Run as: the console's account (the `shell` block of the device
//!   policy), else the one it was joined with; root only when it was
//!   joined to take root. Never root by default: without an account the
//!   shell stays closed ([`resolve_run_as`]).

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};

use hbb_common::{config::Config, log, tokio};
use serde_json::{json, Value};

/// What `neodesk` without a command prints in NeoDesk Headless.
#[cfg(not(windows))]
pub const USAGE: &str = "NeoDesk Headless runs as a service and has no window.

  sudo neodesk --join <invite link or code> [--key <key> [--api <url>]] [--shell-user <account>] [--allow-root-shell]
      Join the server. The shell of terminal sessions runs as the account
      (default: the account that ran sudo). Root only with --shell-user root
      or --allow-root-shell. With a link and --key only a server with this key
      counts; a script needs it for a server without HTTPS, and --api when the
      server's API address is on another host than the link.
  sudo neodesk --enroll --server <host[:port]> --key <key> --token <token> [--api <url>] [--group <folder>]
      Join with an enrollment or rollout token from Devices, Add computers, Device tokens.
      Takes --shell-user and --allow-root-shell too.
  sudo neodesk --allow-server
                            Allow the joined server to open the shell and files. A join
                            over HTTPS or with --key and --enroll do that already
  neodesk --get-id          Show this computer's NeoDesk ID
  sudo neodesk --password <password>
                            Set the device password, for servers whose policy asks for it
  systemctl status neodesk  See whether the service runs";

/// What `neodesk.exe` without a command prints in NeoDesk Headless for
/// Windows (install.ps1 puts it in Program Files\NeoDesk Headless).
#[cfg(windows)]
pub const USAGE: &str = "NeoDesk Headless runs as a service and has no window. Run these in an
elevated PowerShell, in the folder of neodesk.exe.

  .\\neodesk.exe --join <invite link or code> [--key <key> [--api <url>]] [--shell-user <account>] [--allow-root-shell]
      Join the server. The shell of terminal sessions runs as the account,
      a local one (admin) or a domain one (CORP\\admin); default: the account
      of the prompt. SYSTEM only with --shell-user SYSTEM or --allow-root-shell.
      With a link and --key only a server with this key counts; a script needs
      it for a server without HTTPS, and --api when the server's API address is
      on another host than the link.
  .\\neodesk.exe --enroll --server <host[:port]> --key <key> --token <token> [--api <url>] [--group <folder>]
      Join with an enrollment or rollout token from Devices, Add computers, Device tokens.
      Takes --shell-user and --allow-root-shell too.
  .\\neodesk.exe --allow-server
                            Allow the joined server to open the shell and files. A join
                            over HTTPS or with --key and --enroll do that already
  .\\neodesk.exe --get-id     Show this computer's NeoDesk ID
  .\\neodesk.exe --password <password>
                            Set the device password, for servers whose policy asks for it
  sc.exe query \"NeoDesk Headless\"
                            See whether the service runs";

#[cfg(windows)]
pub mod windows;

/// This build is NeoDesk Headless.
pub const ENABLED: bool = cfg!(feature = "headless");
/// The app name of NeoDesk Headless for Windows: its service's, its
/// folders' in Program Files and ProgramData, its pipes'. Not NeoDesk
/// Desktop's, whose service and config are another computer's role.
#[cfg(windows)]
pub const WINDOWS_APP_NAME: &str = "NeoDesk Headless";
/// The product its heartbeat names.
pub const PRODUCT_SKU: &str = "neodesk-headless";
/// The console's route for the shell question.
pub const PATH: &str = "/api/nd/shell/caller";
/// How long a login waits for the answer.
pub const WAIT: Duration = Duration::from_secs(5);
/// The account the shell runs as, set at join.
pub const OPTION_SHELL_USER: &str = "headless-shell-user";
/// "Y": the console may make the shell run as root.
pub const OPTION_SHELL_ROOT: &str = "headless-shell-root";
/// The longest account name taken, in characters.
const USER_MAX_CHARS: usize = 64;

/// The kind of session a login asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Terminal,
    Files,
}

impl Kind {
    pub fn wire(self) -> &'static str {
        match self {
            Kind::Terminal => "terminal",
            Kind::Files => "files",
        }
    }
}

/// An account name a shell can run as: letters, digits and `_ . @ $ \ -`,
/// not starting with a sign, at most 64 characters (the server's rule).
pub fn valid_user(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return false,
    }
    name.chars().count() <= USER_MAX_CHARS
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.@$\\-".contains(c))
}

/// What the join command says about the shell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JoinShell {
    /// The account, "" for none
    pub user: String,
    /// The console may set root
    pub root: bool,
}

/// The shell settings of a join's arguments: `--shell-user <name>` (root
/// allows root as well) and `--allow-root-shell`; without a name the
/// account that ran sudo, when that isn't root. Err names a bad value.
pub fn join_shell(args: &[String], sudo_user: Option<&str>) -> Result<JoinShell, String> {
    let mut out = JoinShell::default();
    let mut named = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--shell-user" => {
                let name = args.get(i + 1).map(|s| s.trim()).unwrap_or("");
                if !valid_user(name) {
                    return Err(format!("--shell-user needs an account name, got \"{name}\""));
                }
                out.user = name.to_owned();
                named = true;
                i += 1;
            }
            "--allow-root-shell" => out.root = true,
            _ => {}
        }
        i += 1;
    }
    if !named {
        if let Some(sudo) = sudo_user.map(str::trim).filter(|u| valid_user(u) && !is_root_account(u)) {
            out.user = sudo.to_owned();
        }
    }
    if is_root_account(&out.user) {
        out.root = true;
    }
    Ok(out)
}

/// The account that has every right: root, and on Windows SYSTEM (the
/// service's own account) under any of its names.
pub fn is_root_name(user: &str) -> bool {
    #[cfg(windows)]
    if windows::is_system_name(user) {
        return true;
    }
    user.trim() == "root"
}

/// Whether the account has every right, whatever it is called: on Linux and
/// macOS the user ID 0 has them, and more than one name can have it.
pub fn is_root_account(user: &str) -> bool {
    #[cfg(unix)]
    if has_root_id(user, user_id) {
        return true;
    }
    is_root_name(user)
}

/// The user ID of the account the system finds under this name.
#[cfg(unix)]
fn user_id(name: &str) -> Option<u32> {
    use hbb_common::libc;
    let name = std::ffi::CString::new(name).ok()?;
    let mut text = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        libc::getpwnam_r(name.as_ptr(), &mut entry, text.as_mut_ptr(), text.len(), &mut found);
        (!found.is_null()).then(|| entry.pw_uid)
    }
}

#[cfg(unix)]
fn has_root_id(user: &str, id_of: impl Fn(&str) -> Option<u32>) -> bool {
    id_of(user.trim()) == Some(0)
}

/// The account that ran the join or enroll command, the shell user when it
/// names none: the one that ran sudo, or on Windows the elevated prompt's.
pub fn invoking_user() -> Option<String> {
    #[cfg(windows)]
    return windows::invoking_user();
    #[cfg(not(windows))]
    std::env::var("SUDO_USER").ok()
}

/// Stores the join's shell settings: in the running server's config over
/// its IPC (which writes the file too), else in the file.
pub fn store_join_shell(shell: &JoinShell) {
    let root = if shell.root { "Y" } else { "" };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        crate::ipc::set_option(OPTION_SHELL_USER, &shell.user);
        crate::ipc::set_option(OPTION_SHELL_ROOT, root);
    }
    Config::set_option(OPTION_SHELL_USER.to_owned(), shell.user.clone());
    Config::set_option(OPTION_SHELL_ROOT.to_owned(), root.to_owned());
}

pub fn local_user() -> String {
    Config::get_option(OPTION_SHELL_USER)
}

pub fn root_allowed() -> bool {
    Config::get_option(OPTION_SHELL_ROOT) == "Y"
}

/// The heartbeat's shell fields; none outside NeoDesk Headless.
pub fn heartbeat_fields() -> Option<Value> {
    ENABLED.then(|| json!({ "shell_user": local_user(), "shell_root": root_allowed() }))
}

/// The organization's and the console's word on the shell, from the last
/// device policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellPolicy {
    /// The account the console set, "" for none
    pub user: String,
    pub allowed: bool,
    /// "account" or "device_password"
    pub login: String,
    pub files_allowed: bool,
}

impl Default for ShellPolicy {
    fn default() -> Self {
        ShellPolicy { user: String::new(), allowed: true, login: "account".to_owned(), files_allowed: true }
    }
}

impl ShellPolicy {
    /// The `shell` block of a device policy answer; a missing block (an
    /// older server) is the defaults, a bad value its default.
    pub fn of(answer: &Value) -> Self {
        let mut out = ShellPolicy::default();
        let Some(block) = answer.get("shell").filter(|b| b.is_object()) else {
            return out;
        };
        if let Some(user) = block.get("user").and_then(Value::as_str).map(str::trim) {
            if user.is_empty() || valid_user(user) {
                out.user = user.to_owned();
            }
        }
        if let Some(allowed) = block.get("allowed").and_then(Value::as_bool) {
            out.allowed = allowed;
        }
        if block.get("login").and_then(Value::as_str) == Some("device_password") {
            out.login = "device_password".to_owned();
        }
        if let Some(files) = block.get("files_allowed").and_then(Value::as_bool) {
            out.files_allowed = files;
        }
        out
    }
}

/// The policy in force; None before this process applied one, when the
/// saved block counts ([`OPTION_ORG_SHELL`]).
static POLICY: Mutex<Option<ShellPolicy>> = Mutex::new(None);

/// How many policies this process applied, counted while it holds
/// [`POLICY`].
static POLICIES_APPLIED: AtomicU64 = AtomicU64::new(0);

/// The client option that keeps the shell block applied last and the server
/// it came from, so a service that starts again, or waits for a new device
/// token, goes by it before it has read the policy.
pub const OPTION_ORG_SHELL: &str = "nd-org-shell";

/// Keeps the shell block of a device policy answer of `server`.
pub fn apply_policy(answer: &Value, server: &str) {
    if ENABLED {
        keep_policy(answer, server);
    }
}

fn keep_policy(answer: &Value, server: &str) {
    let block = answer.get("shell").filter(|block| block.is_object());
    save_block(block.map(|block| json!({ "server": server, "shell": block }).to_string()).unwrap_or_default());
    let mut policy = POLICY.lock().unwrap();
    *policy = Some(ShellPolicy::of(answer));
    POLICIES_APPLIED.fetch_add(1, Ordering::SeqCst);
}

fn save_block(block: String) {
    if Config::get_option(OPTION_ORG_SHELL) != block {
        Config::set_option(OPTION_ORG_SHELL.to_owned(), block);
    }
}

/// Forgets the shell rules once the device doesn't belong to the server they
/// came from: that one `rejected` it, or `server` is another one. A device
/// that only waits for a new token keeps them. Whether it forgot any.
pub fn forget_former_policy(server: &str, rejected: bool) -> bool {
    let saved = Config::get_option(OPTION_ORG_SHELL);
    let from_here = || {
        serde_json::from_str::<Value>(&saved)
            .map_or(true, |saved| saved.get("server").and_then(Value::as_str) == Some(server))
    };
    if saved.is_empty() || (!rejected && from_here()) {
        return false;
    }
    forget_policy();
    true
}

fn forget_policy() {
    save_block(String::new());
    *POLICY.lock().unwrap() = None;
}

pub fn policy() -> ShellPolicy {
    let mut policy = POLICY.lock().unwrap();
    policy.get_or_insert_with(|| saved_policy(&Config::get_option(OPTION_ORG_SHELL))).clone()
}

/// The policy that was saved. One that can't be read opens no shell until the
/// policy is read again.
fn saved_policy(saved: &str) -> ShellPolicy {
    if saved.is_empty() {
        return ShellPolicy::default();
    }
    match serde_json::from_str::<Value>(saved) {
        Ok(saved) => ShellPolicy::of(&saved),
        Err(err) => {
            log::warn!("The saved shell policy can't be read: {err}");
            ShellPolicy { allowed: false, ..Default::default() }
        }
    }
}

/// What a caller hears who opens a terminal while the organization's policy
/// turns the shell off, whatever let them in; None while it is on.
pub fn shell_off() -> Option<String> {
    (!policy().allowed).then(|| refusal_words("shell_off", Kind::Terminal))
}

/// The account a terminal runs as: the vouch's `run_as`, else the
/// console's account, else the one the device was joined with. Root only
/// when the device was joined to take root. Err is the reason the shell
/// stays closed.
pub fn resolve_run_as(
    vouched: Option<&str>,
    console: &str,
    local: &str,
    root_allowed: bool,
) -> Result<String, &'static str> {
    let user = [vouched.unwrap_or(""), console, local]
        .into_iter()
        .map(str::trim)
        .find(|u| !u.is_empty())
        .unwrap_or("");
    if user.is_empty() {
        return Err("No shell user is set for this computer. Set one in the console or join it again with --shell-user.");
    }
    if !valid_user(user) {
        return Err("The shell user of this computer is not an account name.");
    }
    if is_root_account(user) && !root_allowed {
        return Err("This computer doesn't run a shell as root. Join it again with --shell-user root to allow it.");
    }
    #[cfg(target_os = "linux")]
    if expiry_day(user).map_or(false, |day| has_expired(day, chrono::Utc::now().timestamp())) {
        return Err("The shell user of this computer has expired. Set another one in the console or extend the account.");
    }
    Ok(user.to_owned())
}

/// The day an account ends (`chage -E`), counted from 1970, -1 for never.
/// None when the account has no entry there or this process may not read it.
/// The service starts the shell with root's rights, which asks nobody whether
/// the account may still sign in. A locked password says nothing: accounts
/// that sign in with a key have one.
#[cfg(target_os = "linux")]
fn expiry_day(user: &str) -> Option<i64> {
    use hbb_common::libc;
    let name = std::ffi::CString::new(user).ok()?;
    let mut text = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    unsafe {
        let mut entry: libc::spwd = std::mem::zeroed();
        libc::getspnam_r(name.as_ptr(), &mut entry, text.as_mut_ptr(), text.len(), &mut found);
        (!found.is_null()).then(|| entry.sp_expire as i64)
    }
}

#[cfg(target_os = "linux")]
fn has_expired(day: i64, now: i64) -> bool {
    day >= 0 && now.div_euclid(24 * 3600) >= day
}

/// The run-as account of each terminal service, set when the server
/// vouched for its connection.
static RUN_AS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

pub fn note_run_as(service_id: &str, user: &str) {
    RUN_AS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(service_id.to_owned(), user.to_owned());
}

/// The account a new terminal of the service runs as.
pub fn run_as_for(service_id: &str) -> Result<String, &'static str> {
    let vouched = RUN_AS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(service_id).cloned());
    resolve_run_as(vouched.as_deref(), &policy().user, &local_user(), root_allowed())
}

/// The program and arguments that start a login shell as `user`, for a
/// service that runs as `current`: the shell itself for the same account,
/// else `runuser -l` (util-linux) or `su -l` where runuser is missing.
pub fn login_command(user: &str, current: &str, shell: &str, has_runuser: bool) -> (String, Vec<String>) {
    if user == current {
        return (shell.to_owned(), vec!["-l".to_owned()]);
    }
    let program = if has_runuser { "runuser" } else { "su" };
    (program.to_owned(), vec!["-l".to_owned(), user.to_owned()])
}

/// What the device does with a passwordless relayed login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// In without Allow; the terminal and the file helper run as `run_as`
    Allow { helper: String, run_as: String },
    /// Refused, with the words the caller sees
    Refuse(String),
    /// The device password is the way in (policy, or a server without the route)
    Password,
}

/// The decision on the server's answer to the shell question.
pub fn decide(answer: Option<(u16, &Value)>, device_id: &str, session: &str, kind: Kind) -> Decision {
    let Some((status, body)) = answer else {
        return Decision::Refuse("The server did not answer whether this account may open a session here. Try again.".to_owned());
    };
    let text = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or("").trim().to_owned();
    match status {
        200 if body.get("vouched").and_then(Value::as_bool) == Some(true)
            && text("device_id") == device_id
            && text("session") == session
            && text("kind") == kind.wire() =>
        {
            let run_as = text("run_as");
            if !valid_user(&run_as) {
                return Decision::Refuse("The server named no shell user for this computer.".to_owned());
            }
            Decision::Allow { helper: text("helper"), run_as }
        }
        200 => Decision::Refuse("The server's answer was for another session.".to_owned()),
        404 => Decision::Password,
        409 if text("reason") == "password_login" => Decision::Password,
        409 => Decision::Refuse(refusal_words(&text("reason"), kind)),
        _ => Decision::Refuse("The server did not let this account in.".to_owned()),
    }
}

/// The words for a refusal reason.
pub fn refusal_words(reason: &str, kind: Kind) -> String {
    let what = match kind {
        Kind::Terminal => "open a shell",
        Kind::Files => "open the files",
    };
    let why = match reason {
        "not_https" => "the server is not reached over HTTPS",
        "no_permission" => "this account may not do that on this computer",
        "feature_off" => "this is turned off for this account",
        "shell_off" => "the organization's policy turns the shell off",
        "files_off" => "the organization's policy turns file transfer off",
        "operator_not_allowed" => "this account is not an allowed operator",
        "no_shell_user" => "no shell user is set for this computer",
        "not_headless" => "the server doesn't know this computer as one without a desktop",
        "too_late" | "already_used" | "session_not_open" => "the session expired; connect again",
        _ => "the server refused",
    };
    format!("Can't {what} here: {why}.")
}

/// Asks the console about the relay session; the answer's status and body
/// when it came within [`WAIT`].
pub async fn ask(session: &str, secret: &str, kind: Kind) -> Option<(u16, Value)> {
    ask_with(&crate::nd_chat::access()?, session, secret, kind).await
}

async fn ask_with(
    access: &crate::nd_chat::Access,
    session: &str,
    secret: &str,
    kind: Kind,
) -> Option<(u16, Value)> {
    let console = crate::onboard::Console::from_base(&access.api)?;
    if !console.https {
        // The server's own answer over plain HTTP, where it vouches for nobody
        return Some((409, json!({ "error": "not_vouched", "reason": "not_https" })));
    }
    let (nonce, nonce_text) = crate::hbbs_http::signed_answer::nonce();
    let body = json!({ "session": session, "secret": secret, "kind": kind.wire() });
    let request = serde_json::to_vec(&body).unwrap_or_default();
    let device_id = access.device_id.clone();
    let asked = async {
        let http = crate::onboard::http_for(console).await?;
        let answer = http
            .post_with_headers(
                &format!("{PATH}?nonce={nonce_text}"),
                &body,
                Some(&access.token),
                &[("X-Device-Id".to_owned(), access.device_id.clone())],
            )
            .await
            .ok()?;
        // The server's vouch for a shell caller counts only signed
        if !crate::hbbs_http::signed_answer::trusted(
            crate::hbbs_http::signed_answer::Kind::ShellCaller, &device_id, &nonce, &request,
            answer.status, &answer.signature, &answer.signed_at, answer.raw.as_bytes(),
        ) {
        log::warn!(
            "Shell caller answer not signed by the server; not vouching (status {}, {})",
            answer.status,
            answer.body.get("error").and_then(serde_json::Value::as_str).unwrap_or("no error"),
        );
            return None;
        }
        Some((answer.status, answer.body))
    };
    let answer = tokio::time::timeout(WAIT, asked).await.ok().flatten();
    if answer.is_none() {
        log::warn!("The shell question got no answer within {}s", WAIT.as_secs());
    }
    answer
}

/// The decision for a passwordless relayed login of `kind`.
pub async fn login(session: &str, secret: &str, kind: Kind) -> Decision {
    let applied = POLICIES_APPLIED.load(Ordering::SeqCst);
    under_policy(way_in(session, secret, kind).await, kind, applied)
}

/// `decision` under the policy: no password opens a terminal while the shell
/// is off. The server vouches for a terminal only while it is on, and its
/// answer is newer than the policy read last, unless another one than the
/// `applied` before the question came in meanwhile.
fn under_policy(decision: Decision, kind: Kind, applied: u64) -> Decision {
    match decision {
        Decision::Password if kind == Kind::Terminal => shell_off().map_or(Decision::Password, Decision::Refuse),
        Decision::Allow { .. } if kind == Kind::Terminal => {
            let on = ShellPolicy { allowed: true, ..policy() };
            let mut policy = POLICY.lock().unwrap();
            if POLICIES_APPLIED.load(Ordering::SeqCst) == applied {
                *policy = Some(on);
            }
            decision
        }
        _ => decision,
    }
}

async fn way_in(session: &str, secret: &str, kind: Kind) -> Decision {
    let policy = policy();
    if policy.login == "device_password" {
        return Decision::Password;
    }
    if secret.is_empty() {
        return Decision::Refuse("This viewer is too old to open a session here without the device password.".to_owned());
    }
    let answer = ask(session, secret, kind).await;
    decide(answer.as_ref().map(|(s, b)| (*s, b)), &Config::get_id(), session, kind)
}

/// The install-time file of NeoDesk Headless: what `neodesk --enroll`
/// wrote (server, key, API address, token and folder), in the format of
/// the Companion's MSI file (onboard/install_file.rs).
pub const INSTALL_FILE: &str = "/etc/neodesk/neodesk-install.txt";

/// Where the install-time file is on this system.
pub fn install_file_path() -> std::path::PathBuf {
    #[cfg(windows)]
    return windows::install_file_path();
    #[cfg(not(windows))]
    std::path::PathBuf::from(INSTALL_FILE)
}

/// The install-time file's text on Windows, when Administrators and SYSTEM
/// alone can change it and its folder, as `write_install_file` leaves them;
/// None otherwise, with the reason in the log.
#[cfg(windows)]
pub fn install_file_text() -> Option<String> {
    crate::platform::windows::admins_file_text(&windows::install_file_path())
}

/// Writes the install-time file on Windows (Administrators and SYSTEM only).
#[cfg(windows)]
pub fn write_install_file(text: &str) -> std::io::Result<()> {
    windows::write_install_file(text)
}

/// Starts the service again: systemd's unit, or the Windows service.
#[cfg(any(target_os = "linux", windows))]
pub fn restart_service() -> bool {
    #[cfg(windows)]
    return windows::restart_service();
    // By its path: a sudo without secure_path would otherwise run the first
    // "systemctl" in the administrator's PATH.
    #[cfg(not(windows))]
    std::process::Command::new("/usr/bin/systemctl")
        .args(["restart", "neodesk"])
        .status()
        .map_or(false, |s| s.success())
}

/// The file's text when only root can change it (owned by root, not
/// writable by group or others, in a folder of the same kind); None
/// otherwise, with the reason in the log.
#[cfg(target_os = "linux")]
pub fn install_file_text() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let path = std::path::Path::new(INSTALL_FILE);
    let only_root = |p: &std::path::Path| {
        std::fs::symlink_metadata(p)
            .map(|m| !m.file_type().is_symlink() && m.uid() == 0 && m.mode() & 0o022 == 0)
            .unwrap_or(false)
    };
    if !path.exists() {
        return None;
    }
    if !only_root(path) || !path.parent().map_or(false, only_root) {
        log::warn!("NeoDesk Headless: {INSTALL_FILE} is not root's alone; it is ignored");
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Writes the install-time file, readable by root only.
#[cfg(target_os = "linux")]
pub fn write_install_file(text: &str) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt, os::unix::fs::PermissionsExt};
    let path = std::path::Path::new(INSTALL_FILE);
    let dir = path.parent().unwrap_or(std::path::Path::new("/etc"));
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    let tmp = dir.join(".neodesk-install.txt.new");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// Removes the install-time file at `path`, if there is one: true when it
/// went.
#[cfg(any(target_os = "linux", windows))]
fn drop_install_file_at(path: &std::path::Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            log::warn!("NeoDesk Headless: could not remove {}: {err}", path.display());
            false
        }
    }
}

/// A `--join` the server accepted replaces the server an earlier
/// `--enroll` set up. The service applies that install-time file over its
/// settings and keeps the server, key and API it names, so the settings the
/// join hands over would not hold. Called after the server's answer and
/// before the join's settings go to the service: the file goes, the service
/// starts again without it, and this waits until it answers.
#[cfg(any(target_os = "linux", windows))]
pub fn before_join_settings() {
    let path = install_file_path();
    if !drop_install_file_at(&path) {
        return;
    }
    log::info!("NeoDesk Headless: the join replaces the server of {}", path.display());
    restart_service();
    let Ok(rt) = hbb_common::tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return;
    };
    for _ in 0..40 {
        if rt.block_on(crate::ipc::connect(500, "")).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    log::warn!("NeoDesk Headless: the service did not answer after its restart");
}

/// After a `--join` stored its settings: the service starts again, so the
/// server, key and API it uses all come from the join. A running service
/// keeps what it took from the server it was with before (its pushed
/// client settings, the key of its relay connections) until it restarts.
#[cfg(any(target_os = "linux", windows))]
pub fn after_join_settings() {
    log::info!("NeoDesk Headless: restarting the service with the joined server's settings");
    restart_service();
}

/// The install-time file's text from the arguments of `neodesk --enroll`:
/// `--server <host[:port]> --key <key> --token <token>` and optionally
/// `--api <url>` and `--group <folder id or name>`.
pub fn enroll_file(args: &[String]) -> Result<String, String> {
    let value = |name: &str| -> Option<String> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|v| v.trim().to_owned())
    };
    let ok = |v: &str| !v.is_empty() && !v.chars().any(|c| c.is_control() || c.is_whitespace());
    let need = |name: &str| value(name).filter(|v| ok(v)).ok_or_else(|| format!("{name} is required"));
    let server = need("--server")?;
    let key = need("--key")?;
    let token = need("--token")?;
    let mut out = format!("server={server}
key={key}
");
    if let Some(api) = value("--api") {
        if !(api.starts_with("https://") || api.starts_with("http://")) || !ok(&api) {
            return Err("--api needs an address such as https://support.example.com".to_owned());
        }
        out.push_str(&format!("api={api}
"));
    }
    out.push_str(&format!("token={token}
"));
    // A folder's name may have spaces
    if let Some(group) = value("--group").filter(|g| !g.is_empty()) {
        if group.chars().any(char::is_control) {
            return Err("--group needs a folder's ID or name on one line".to_owned());
        }
        out.push_str(&format!("group={group}
"));
    }
    Ok(out)
}

/// `sudo neodesk --enroll ...`: writes the install-time file, keeps the
/// shell settings and restarts the service, which registers with the
/// token. The exit code: 0 done, 1 refused.
#[cfg(any(target_os = "linux", windows))]
pub fn enroll_command(args: &[String]) -> i32 {
    #[cfg(windows)]
    let admin = crate::platform::is_elevated(None).unwrap_or(false);
    #[cfg(not(windows))]
    let admin = crate::platform::is_root();
    if !admin {
        #[cfg(windows)]
        eprintln!("Run it in an elevated prompt: the service's settings belong to the administrators.");
        #[cfg(not(windows))]
        eprintln!("Run it with sudo: the service's settings belong to root.");
        return 1;
    }
    let text = match enroll_file(args) {
        Ok(text) => text,
        Err(err) => {
            #[cfg(windows)]
            let command = ".\\neodesk.exe --enroll";
            #[cfg(not(windows))]
            let command = "sudo neodesk --enroll";
            eprintln!("{err}

  {command} --server <host[:port]> --key <key> --token <token> [--api <url>] [--group <folder>] [--shell-user <account>]");
            return 1;
        }
    };
    let invoking = invoking_user();
    match join_shell(args, invoking.as_deref()) {
        Ok(shell) => store_join_shell(&shell),
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    }
    if let Err(err) = write_install_file(&text) {
        eprintln!("Could not write {}: {err}", install_file_path().display());
        return 1;
    }
    // Read the file we just wrote into this process so the API address is known
    // for the message below. Only the service registers: it has the device's
    // own key pair, and on Windows its config lives apart from this command's,
    // so a register from here would put a second key under the same ID and the
    // service would then be refused (#1565).
    crate::onboard::companion::load_install_file();
    let api = crate::hbbs_http::neodesk::api_base();

    // Start the service and let it register. A service that cannot start is an
    // error of its own.
    if !restart_service() {
        #[cfg(windows)]
        eprintln!("Could not start the service. Start it and try again: sc.exe start {}", crate::get_app_name());
        #[cfg(not(windows))]
        eprintln!("Could not start the service. Start it and try again: sudo systemctl restart neodesk");
        return 1;
    }

    // Wait for what the service's own register came to and report that.
    match wait_for_enrollment_outcome(ENROLL_WAIT) {
        Some(outcome) => {
            let (message, code) = crate::hbbs_http::neodesk::enroll_report(&outcome, &api);
            if code == 0 {
                println!("{message}");
            } else {
                eprintln!("{message}");
            }
            code
        }
        None => {
            eprintln!(
                "The service hasn't registered yet. Its log says why: {}",
                service_log_dir()
            );
            1
        }
    }
}

/// How long `--enroll` waits for the service's first register of this run.
#[cfg(any(target_os = "linux", windows))]
const ENROLL_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Asks the service over the IPC for its last register outcome until it has
/// one or `wait` runs out. None when the service never answers with one.
#[cfg(any(target_os = "linux", windows))]
fn wait_for_enrollment_outcome(
    wait: std::time::Duration,
) -> Option<crate::hbbs_http::neodesk::EnrollOutcome> {
    let rt = hbb_common::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let deadline = std::time::Instant::now() + wait;
    while std::time::Instant::now() < deadline {
        if let Ok(Some(text)) =
            rt.block_on(crate::ipc::get_config_async(crate::ipc::IPC_ENROLLMENT_OUTCOME, 1_000))
        {
            if let Some(outcome) = crate::hbbs_http::neodesk::enroll_outcome_from_ipc(&text) {
                return Some(outcome);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    None
}

/// Where to tell the operator the service's log is. The service answers its
/// own folder over the IPC, which matters on Windows, where the service's
/// %ProgramData% folder is not this admin command's %APPDATA% one. Falls back
/// to a best guess when the service does not answer (#1565).
#[cfg(any(target_os = "linux", windows))]
fn service_log_dir() -> String {
    if let Ok(rt) = hbb_common::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        if let Ok(Some(dir)) =
            rt.block_on(crate::ipc::get_config_async(crate::ipc::IPC_SERVICE_LOG_DIR, 1_000))
        {
            if !dir.is_empty() {
                return dir;
            }
        }
    }
    #[cfg(windows)]
    {
        let program_data =
            std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_owned());
        format!("{program_data}\\{}\\log\\service", crate::get_app_name())
    }
    #[cfg(not(windows))]
    {
        hbb_common::config::Config::log_path()
            .join("service")
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_join_drops_the_install_file_of_an_earlier_enroll() {
        let dir = std::env::temp_dir().join(format!("nd-install-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("neodesk-install.txt");
        std::fs::write(&file, "server=old.example.com
key=OLD
").unwrap();
        assert!(drop_install_file_at(&file));
        assert!(!file.exists());
        // Nothing to drop: nothing happens
        assert!(!drop_install_file_at(&file));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_join_names_the_shell_user_or_takes_the_sudo_user() {
        assert_eq!(
            join_shell(&args(&["--join", "x", "--shell-user", "ops"]), Some("anna")),
            Ok(JoinShell { user: "ops".into(), root: false })
        );
        assert_eq!(join_shell(&args(&["--join", "x"]), Some("anna")), Ok(JoinShell { user: "anna".into(), root: false }));
        assert_eq!(join_shell(&args(&["--join", "x"]), Some("root")), Ok(JoinShell::default()));
        assert_eq!(join_shell(&args(&["--join", "x"]), None), Ok(JoinShell::default()));
        assert_eq!(
            join_shell(&args(&["--join", "x", "--shell-user", "root"]), None),
            Ok(JoinShell { user: "root".into(), root: true })
        );
        assert_eq!(
            join_shell(&args(&["--join", "x", "--allow-root-shell"]), Some("anna")),
            Ok(JoinShell { user: "anna".into(), root: true })
        );
        assert!(join_shell(&args(&["--join", "x", "--shell-user", "a b"]), None).is_err());
        assert!(join_shell(&args(&["--join", "x", "--shell-user"]), None).is_err());
    }

    #[test]
    fn account_names_follow_the_servers_rule() {
        for ok in ["ops", "deploy-1", "LAB\\admin", "anna@corp.example", "svc$", "_x"] {
            assert!(valid_user(ok), "{ok}");
        }
        for bad in ["", "-x", "a b", "a;b", "a'b", &"x".repeat(65)] {
            assert!(!valid_user(bad), "{bad}");
        }
    }

    #[test]
    fn the_shell_runs_as_the_vouch_then_the_console_then_the_join_and_root_only_when_allowed() {
        assert_eq!(resolve_run_as(Some("web"), "deploy", "ops", false), Ok("web".into()));
        assert_eq!(resolve_run_as(None, "deploy", "ops", false), Ok("deploy".into()));
        assert_eq!(resolve_run_as(None, "", "ops", false), Ok("ops".into()));
        assert!(resolve_run_as(None, "", "", true).is_err());
        assert!(resolve_run_as(None, "root", "ops", false).is_err());
        assert!(resolve_run_as(Some("root"), "", "ops", false).is_err());
        assert_eq!(resolve_run_as(None, "root", "ops", true), Ok("root".into()));
        #[cfg(unix)]
        {
            // Another name of the user ID 0
            let id_of = |name: &str| match name {
                "toor" => Some(0),
                "ops" => Some(1000),
                _ => None,
            };
            assert!(has_root_id("toor", id_of) && has_root_id(" toor ", id_of));
            assert!(!has_root_id("ops", id_of) && !has_root_id("gone", id_of));
            assert!(is_root_account("root") && !is_root_account("nobody"));
            assert_eq!(user_id("root"), Some(0));
            assert_eq!(user_id("no-such-account"), None);
        }
        #[cfg(target_os = "linux")]
        {
            let now = 20_000 * 24 * 3600 + 5;
            assert!(!has_expired(-1, now) && !has_expired(20_001, now));
            assert!(has_expired(20_000, now) && has_expired(0, now));
        }
        assert!(resolve_run_as(None, "a b", "", false).is_err());
    }

    #[test]
    fn a_login_shell_drops_to_the_account() {
        assert_eq!(
            login_command("ops", "root", "/bin/bash", true),
            ("runuser".to_owned(), args(&["-l", "ops"]))
        );
        assert_eq!(login_command("ops", "root", "/bin/bash", false), ("su".to_owned(), args(&["-l", "ops"])));
        assert_eq!(login_command("root", "root", "/bin/bash", true), ("/bin/bash".to_owned(), args(&["-l"])));
    }

    #[test]
    fn the_policy_block_is_read_with_defaults() {
        assert_eq!(ShellPolicy::of(&json!({})), ShellPolicy::default());
        let p = ShellPolicy::of(&json!({"shell": {"user": "deploy", "allowed": false, "login": "device_password", "files_allowed": false}}));
        assert_eq!(p, ShellPolicy { user: "deploy".into(), allowed: false, login: "device_password".into(), files_allowed: false });
        assert_eq!(ShellPolicy::of(&json!({"shell": {"user": "a b", "login": "other"}})), ShellPolicy::default());
    }

    /// While the organization turns the shell off, a password opens no
    /// terminal, also after a restart and until the policy is read again.
    /// Files stay with their own switch.
    #[test]
    fn no_password_opens_a_terminal_while_the_shell_is_off() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let off = Decision::Refuse(refusal_words("shell_off", Kind::Terminal));
        let applied = || POLICIES_APPLIED.load(Ordering::SeqCst);
        let with_password = || under_policy(Decision::Password, Kind::Terminal, applied());
        forget_policy();
        assert_eq!((shell_off(), with_password()), (None, Decision::Password));

        let asked = applied();
        keep_policy(&json!({"shell": {"user": "ops", "allowed": false, "login": "device_password"}}), "KEY");
        assert!(shell_off().is_some());
        assert_eq!(with_password(), off);
        assert_eq!(under_policy(Decision::Password, Kind::Files, applied()), Decision::Password);

        // The service starts again
        *POLICY.lock().unwrap() = None;
        assert_eq!(with_password(), off);
        assert_eq!((policy().user.as_str(), policy().login.as_str()), ("ops", "device_password"));
        assert!(!saved_policy("{").allowed);

        // Switched on: the server's newer word counts before the next read
        let vouched = Decision::Allow { helper: "Ada".into(), run_as: "ops".into() };
        assert_eq!(under_policy(vouched.clone(), Kind::Files, applied()), vouched);
        assert!(shell_off().is_some());
        // but not one from before the policy that turned it off
        assert_eq!(under_policy(vouched.clone(), Kind::Terminal, asked), vouched);
        assert!(shell_off().is_some());
        assert_eq!(under_policy(vouched.clone(), Kind::Terminal, applied()), vouched);
        assert_eq!(shell_off(), None);
        forget_policy();
    }

    /// The shell rules stay while the device belongs to the server they came
    /// from, also while it has no token there.
    #[test]
    fn the_shell_rules_end_with_the_server_they_came_from() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let off = json!({"shell": {"user": "ops", "allowed": false}});
        for (server, rejected, ends) in [("KEY", false, false), ("OTHER", false, true), ("KEY", true, true)] {
            keep_policy(&off, "KEY");
            assert_eq!(forget_former_policy(server, rejected), ends, "{server} {rejected}");
            assert_eq!(shell_off().is_none(), ends, "{server} {rejected}");
            assert_eq!(policy().user, if ends { "" } else { "ops" });
        }
        // Rules that can't be read say nothing of another server
        Config::set_option(OPTION_ORG_SHELL.to_owned(), "{".to_owned());
        *POLICY.lock().unwrap() = None;
        assert!(!forget_former_policy("KEY", false));
        assert!(shell_off().is_some());
        forget_policy();
    }

    #[test]
    fn the_decision_follows_the_servers_answer() {
        let vouched = json!({"success": true, "vouched": true, "device_id": "123", "session": "s1",
            "kind": "terminal", "helper": "Ada", "run_as": "ops"});
        assert_eq!(
            decide(Some((200, &vouched)), "123", "s1", Kind::Terminal),
            Decision::Allow { helper: "Ada".into(), run_as: "ops".into() }
        );
        // Another device, session or kind is no vouch
        assert!(matches!(decide(Some((200, &vouched)), "999", "s1", Kind::Terminal), Decision::Refuse(_)));
        assert!(matches!(decide(Some((200, &vouched)), "123", "s2", Kind::Terminal), Decision::Refuse(_)));
        assert!(matches!(decide(Some((200, &vouched)), "123", "s1", Kind::Files), Decision::Refuse(_)));
        let no_user = json!({"vouched": true, "device_id": "123", "session": "s1", "kind": "terminal", "run_as": ""});
        assert!(matches!(decide(Some((200, &no_user)), "123", "s1", Kind::Terminal), Decision::Refuse(_)));
        let files_no_user = json!({"vouched": true, "device_id": "123", "session": "s1", "kind": "files", "run_as": ""});
        assert!(matches!(decide(Some((200, &files_no_user)), "123", "s1", Kind::Files), Decision::Refuse(_)));
        assert_eq!(decide(Some((404, &json!({}))), "123", "s1", Kind::Terminal), Decision::Password);
        assert_eq!(
            decide(Some((409, &json!({"error": "not_vouched", "reason": "password_login"}))), "123", "s1", Kind::Files),
            Decision::Password
        );
        assert_eq!(
            decide(Some((409, &json!({"error": "not_vouched", "reason": "no_permission"}))), "123", "s1", Kind::Terminal),
            Decision::Refuse("Can't open a shell here: this account may not do that on this computer.".into())
        );
        assert!(matches!(decide(None, "123", "s1", Kind::Terminal), Decision::Refuse(_)));
        assert!(matches!(decide(Some((500, &json!({}))), "123", "s1", Kind::Terminal), Decision::Refuse(_)));
    }

    /// Over plain HTTP nobody gets in by an answer, whoever gives it.
    #[tokio::test]
    async fn a_shell_caller_is_not_asked_about_over_plain_http() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let (seen, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0u8; 4096]);
                let _ = seen.send(());
                let body = json!({"success": true, "vouched": true, "device_id": "123", "session": "s1", "kind": "terminal", "run_as": "ops"}).to_string();
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        let access = crate::nd_chat::Access { api, device_id: "123".to_owned(), token: "t0k".to_owned() };
        let answer = ask_with(&access, "s1", "secret", Kind::Terminal).await;
        let decision = decide(answer.as_ref().map(|(s, b)| (*s, b)), "123", "s1", Kind::Terminal);
        assert_eq!(decision, Decision::Refuse(refusal_words("not_https", Kind::Terminal)));
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn the_enroll_command_writes_the_install_file() {
        let text = enroll_file(&args(&["--server", "sup.example.com:21116", "--key", "K3y=", "--token", "tok-123",
            "--api", "https://sup.example.com", "--group", "12"])).unwrap();
        assert_eq!(text, "server=sup.example.com:21116
key=K3y=
api=https://sup.example.com
token=tok-123
group=12
");
        let file = crate::onboard::install_file::InstallFile::parse(&text);
        assert!(!file.companion);
        assert_eq!((file.server.as_str(), file.token.as_str(), file.group.as_str()), ("sup.example.com:21116", "tok-123", "12"));
        let named = |group| enroll_file(&args(&["--server", "x", "--key", "k", "--token", "t", "--group", group]));
        let file = crate::onboard::install_file::InstallFile::parse(&named("Front Office").unwrap());
        assert_eq!(file.group, "Front Office");
        assert!(named("Front\nadmission=1").is_err());
        assert!(enroll_file(&args(&["--server", "x", "--key", "k"])).is_err(), "no token");
        assert!(enroll_file(&args(&["--server", "x y", "--key", "k", "--token", "t"])).is_err());
        assert!(enroll_file(&args(&["--server", "x", "--key", "k", "--token", "t", "--api", "ftp://x"])).is_err());
    }
}
