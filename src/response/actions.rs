//! The one-shot actions on the computer: end the incoming sessions, lock
//! the screen, show the message window. Each runs on a thread of its own;
//! mod.rs checks the command first.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[cfg(target_os = "linux")]
use super::desktop_message::{self as dm, Session};
use super::wire::{code, MessageArgs, Outcome};

/// How long the device waits for the sessions it ended to close.
const END_WAIT: Duration = Duration::from_secs(8);

/// The kind of an incoming session as section 3.1 names it.
fn kind_name(kind: &crate::server::AuthConnType) -> &'static str {
    use crate::server::AuthConnType::*;
    match kind {
        Remote => "remote",
        FileTransfer => "file",
        PortForward => "port_forward",
        ViewCamera => "camera",
        Terminal => {
            if crate::headless::ENABLED {
                "shell"
            } else {
                "terminal"
            }
        }
    }
}

/// Ends every incoming session, as the console's disconnect list does,
/// and waits until they are closed.
pub fn end_sessions() -> Outcome {
    end_sessions_with(&LiveSessions, END_WAIT, Duration::from_millis(200))
}

/// The incoming sessions end_sessions works on: the server's own, or a
/// test's.
pub(crate) trait Sessions {
    /// The IDs of the sessions that are open now.
    fn alive(&self) -> Vec<i32>;
    /// The kinds of the sessions `ids`, as section 3.1 names them.
    fn kinds(&self, ids: &[i32]) -> Vec<&'static str>;
    /// Tells the sessions `ids` to close.
    fn disconnect(&self, ids: Vec<i32>);
}

struct LiveSessions;

impl Sessions for LiveSessions {
    fn alive(&self) -> Vec<i32> {
        crate::server::Connection::alive_conns()
    }
    fn kinds(&self, ids: &[i32]) -> Vec<&'static str> {
        crate::server::AUTHED_CONNS
            .lock()
            .map(|conns| {
                conns
                    .iter()
                    .filter(|c| ids.contains(&c.conn_id))
                    .map(|c| kind_name(&c.conn_type))
                    .collect()
            })
            .unwrap_or_default()
    }
    fn disconnect(&self, ids: Vec<i32>) {
        crate::hbbs_http::sync::disconnect(ids);
    }
}

/// End sessions on `sessions`: every open one is told to close, and the
/// result says how many closed within `wait` and of which kinds.
pub(crate) fn end_sessions_with(sessions: &dyn Sessions, wait: Duration, step: Duration) -> Outcome {
    let ids = sessions.alive();
    let mut kinds = sessions.kinds(&ids);
    kinds.sort();
    kinds.dedup();
    if ids.is_empty() {
        return Outcome::done(json!({"ended": 0, "kinds": []}));
    }
    sessions.disconnect(ids.clone());
    let start = Instant::now();
    loop {
        let alive = sessions.alive();
        let left = ids.iter().filter(|id| alive.contains(id)).count();
        if left == 0 {
            return Outcome::done(json!({"ended": ids.len(), "kinds": kinds}));
        }
        if start.elapsed() >= wait {
            return Outcome::failed(
                code::FAILED,
                &format!("{left} of {} sessions were still open after {} seconds.", ids.len(), wait.as_secs()),
            );
        }
        std::thread::sleep(step);
    }
}

/// Whether this build and its rights lock the screen: the Windows service
/// (LocalSystem in the signed-in person's session), root on Linux and the
/// background service of a Mac.
pub fn can_lock() -> bool {
    // On Linux a person may lock their own graphical session without root
    // (loginctl lock-session on one's own session), so the non-root desktop
    // process can lock when that person has a graphical session. Isolation,
    // which needs root, stays with the service.
    #[cfg(target_os = "linux")]
    if !crate::fleet::host_is_elevated() {
        return !own_graphical_sessions().is_empty();
    }
    (cfg!(any(windows, target_os = "linux")) || super::in_service())
        && crate::fleet::host_is_elevated()
}

/// [`can_lock`] for the capability list, which is built on every register,
/// sysinfo and heartbeat: the answer is kept for a minute so the Linux path
/// doesn't run loginctl (a process per session) each time. The lock command
/// path calls `can_lock` itself, which looks afresh.
pub fn can_lock_listed() -> bool {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(bool, Instant)>> = Mutex::new(None);
    const FOR: Duration = Duration::from_secs(60);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((value, at)) = *cache {
        if at.elapsed() < FOR {
            return value;
        }
    }
    let value = can_lock();
    *cache = Some((value, Instant::now()));
    value
}

/// Locks the signed-in person's session.
pub fn lock_screen() -> Outcome {
    if !can_lock() {
        return Outcome::refused(if cfg!(any(windows, target_os = "linux", target_os = "macos")) {
            code::NOT_ELEVATED
        } else {
            code::UNSUPPORTED_OS
        });
    }
    lock_platform()
}

/// The result of a lock over `total` signed-in sessions of which `locked`
/// are confirmed locked and `open` are confirmed still open afterwards
/// (wire format 3.2: every signed-in user's session). The rest, neither
/// locked nor open, are sessions no running locker reports the state of.
///
/// Done when every session is locked. One session a running locker says is
/// still open means the lock didn't take: failed. Otherwise the lock ran but
/// no locker says whether the screen is locked: `lock_unconfirmed`, which the
/// console shows as "not known", never as failed.
pub fn lock_result(total: usize, locked: usize, open: usize) -> Outcome {
    if total == 0 {
        Outcome::refused(code::NO_USER_SESSION)
    } else if locked >= total {
        Outcome::done(json!({"locked": locked}))
    } else if open > 0 {
        Outcome::failed(code::FAILED, &format!("{locked} of {total} sessions locked."))
    } else {
        Outcome::failed(
            code::LOCK_UNCONFIRMED,
            "The screen was asked to lock, but this desktop doesn't say whether it did.",
        )
    }
}

/// The Windows sessions someone is signed in to: active or disconnected,
/// with a user name.
#[cfg(windows)]
fn signed_in_sessions() -> Vec<u32> {
    #[repr(C)]
    struct SessionInfo {
        session_id: u32,
        win_station_name: *mut u16,
        state: i32,
    }
    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSEnumerateSessionsW(
            server: *mut std::ffi::c_void,
            reserved: u32,
            version: u32,
            info: *mut *mut SessionInfo,
            count: *mut u32,
        ) -> i32;
        fn WTSQuerySessionInformationW(
            server: *mut std::ffi::c_void,
            session_id: u32,
            class: i32,
            buffer: *mut *mut u16,
            bytes: *mut u32,
        ) -> i32;
        fn WTSFreeMemory(memory: *mut std::ffi::c_void);
    }
    const WTS_ACTIVE: i32 = 0;
    const WTS_DISCONNECTED: i32 = 4;
    const WTS_USER_NAME: i32 = 5;
    let mut out = Vec::new();
    unsafe {
        let mut info: *mut SessionInfo = std::ptr::null_mut();
        let mut count = 0u32;
        if WTSEnumerateSessionsW(std::ptr::null_mut(), 0, 1, &mut info, &mut count) == 0 || info.is_null() {
            return out;
        }
        for i in 0..count as usize {
            let session = &*info.add(i);
            if session.session_id == 0 || !matches!(session.state, WTS_ACTIVE | WTS_DISCONNECTED) {
                continue;
            }
            let mut name: *mut u16 = std::ptr::null_mut();
            let mut bytes = 0u32;
            if WTSQuerySessionInformationW(std::ptr::null_mut(), session.session_id, WTS_USER_NAME, &mut name, &mut bytes) != 0
                && !name.is_null()
            {
                let named = *name != 0;
                WTSFreeMemory(name as *mut _);
                if named {
                    out.push(session.session_id);
                }
            }
        }
        WTSFreeMemory(info as *mut _);
    }
    out
}

#[cfg(windows)]
fn lock_platform() -> Outcome {
    use crate::platform::windows as win;
    let sessions = signed_in_sessions();
    for &session in &sessions {
        if !win::session_locked(session) && !win::lock_session(session) {
            hbb_common::log::warn!("response: the lock could not be started in session {session}");
        }
    }
    let start = Instant::now();
    loop {
        let locked = sessions.iter().filter(|s| win::session_locked(**s)).count();
        if locked == sessions.len() || start.elapsed() >= Duration::from_secs(8) {
            // Windows reports a session's lock state for sure, so the rest are open
            return lock_result(sessions.len(), locked, sessions.len() - locked);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The graphical sessions someone is signed in to: no login
/// screen, also not one logind classes like a person's
/// (platform/linux/account.rs), and none that is closing. systemd gives
/// root's session the class `user-early`.
#[cfg(target_os = "linux")]
fn graphical_sessions(sessions: Vec<Session>, is_login_screen: impl Fn(u32) -> bool) -> Vec<Session> {
    sessions
        .into_iter()
        .filter(|s| {
            matches!(s.kind.as_str(), "x11" | "wayland" | "mir")
                && matches!(s.class.as_str(), "user" | "user-early")
                && s.state != "closing"
                && !is_login_screen(s.uid)
        })
        .collect()
}

/// The graphical sessions to lock: every signed-in person's when the root
/// service runs it (`elevated`), else only the running person's own (`me`),
/// since a non-root process can lock no one else's session.
#[cfg(target_os = "linux")]
fn sessions_to_lock(described: Vec<Session>, elevated: bool, me: u32, is_login: impl Fn(u32) -> bool) -> Vec<Session> {
    if elevated {
        graphical_sessions(described, is_login)
    } else {
        graphical_sessions(described.into_iter().filter(|s| s.uid == me).collect(), is_login)
    }
}

#[cfg(target_os = "linux")]
fn loginctl(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("loginctl").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The sessions logind knows now, each described; None when loginctl can't run.
#[cfg(target_os = "linux")]
fn describe_sessions() -> Option<Vec<Session>> {
    let list = loginctl(&["list-sessions", "--no-legend"])?;
    Some(
        dm::session_ids(&list)
            .iter()
            .filter_map(|id| Some(dm::parse_session(id, &loginctl(&["show-session", id])?)))
            .collect(),
    )
}

/// The current person's own graphical sessions: what this non-root process may
/// lock without root.
#[cfg(target_os = "linux")]
fn own_graphical_sessions() -> Vec<Session> {
    let me = unsafe { hbb_common::libc::getuid() } as u32;
    sessions_to_lock(describe_sessions().unwrap_or_default(), false, me, |uid| {
        crate::platform::linux::is_login_screen_account(&uid.to_string())
    })
}

#[cfg(target_os = "linux")]
fn lock_platform() -> Outcome {
    let Some(described) = describe_sessions() else {
        return Outcome::failed(code::FAILED, "loginctl is not available.");
    };
    let me = unsafe { hbb_common::libc::getuid() } as u32;
    let sessions = sessions_to_lock(described, crate::fleet::host_is_elevated(), me, |uid| {
        crate::platform::linux::is_login_screen_account(&uid.to_string())
    });
    if sessions.is_empty() {
        return lock_result(0, 0, 0);
    }
    for session in &sessions {
        loginctl(&["lock-session", &session.id]);
    }
    let hinted = |s: &Session| {
        loginctl(&["show-session", &s.id, "-p", "LockedHint", "--value"]).map_or(false, |v| v.trim() == "yes")
    };
    let start = Instant::now();
    let rest = loop {
        let rest: Vec<&Session> = sessions.iter().filter(|s| !hinted(s)).collect();
        if rest.is_empty() || start.elapsed() >= Duration::from_secs(5) {
            break rest;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    // logind only knows a lock a locker tells it about, and some never do:
    // the lockers of the other sessions are asked themselves
    let (locked, open) = ask_lockers(&rest, &sessions);
    lock_result(sessions.len(), sessions.len() - rest.len() + locked, open)
}

/// How many of the sessions `rest` their screen lockers say are locked and
/// how many are open (linux_lock.rs), out of the sessions `all`.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn ask_lockers(rest: &[&Session], all: &[Session]) -> (usize, usize) {
    use super::linux_lock::{screens, Screen};
    let uids: Vec<u32> = rest.iter().map(|s| s.uid).collect();
    let all: Vec<u32> = all.iter().map(|s| s.uid).collect();
    let screens = screens(&uids, &all);
    let count = |screen| screens.iter().filter(|s| **s == screen).count();
    (count(Screen::Locked), count(Screen::Open))
}

#[cfg(all(target_os = "linux", not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
fn ask_lockers(_rest: &[&Session], _all: &[Session]) -> (usize, usize) {
    (0, 0)
}

/// The session at the screen: one someone switched away from is behind the
/// login window already.
#[cfg(target_os = "macos")]
fn lock_platform() -> Outcome {
    use crate::platform::macos as mac;
    if mac::is_prelogin() || mac::get_active_userid().is_empty() {
        return lock_result(0, 0, 0);
    }
    if !mac::is_locked() {
        if let Err(err) = mac::lock_console_session() {
            hbb_common::log::warn!("response: the lock could not be started: {err}");
        }
    }
    let start = Instant::now();
    while !mac::is_locked() {
        if start.elapsed() >= Duration::from_secs(8) {
            // macOS reports the lock for sure, so an unlocked screen is open
            return lock_result(1, 0, 1);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    lock_result(1, 1, 0)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn lock_platform() -> Outcome {
    Outcome::refused(code::UNSUPPORTED_OS)
}

/// Whether this build shows the message window: the Windows service,
/// which shows it in the signed-in person's session, and a Linux desktop
/// with zenity or kdialog (linux_message.rs), and the app in a signed-in
/// person's session on a Mac. Not NeoDesk Headless, which has nobody at the
/// screen.
pub fn can_message() -> bool {
    #[cfg(target_os = "macos")]
    return !super::in_service();
    #[cfg(windows)]
    return crate::fleet::host_is_elevated();
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    return !crate::headless::ENABLED && super::linux_message::can_message();
    #[allow(unreachable_code)]
    false
}

/// The window's title: who sent the message, the person's IT with its
/// name ("From your IT (Fernhill)").
pub fn window_title(it_name: &str) -> String {
    if it_name.is_empty() {
        crate::lang::translate("nd-response-from-it".to_owned())
    } else {
        crate::lang::translate_with("nd-response-from-it-name", &[it_name])
    }
}

/// What the window shows in its body: the message's title, then its text,
/// as they came, plain.
pub fn message_body(title: &str, text: &str) -> String {
    format!("{title}\n\n{text}")
}

/// The result of a window: the person pressed OK, or the time ran out.
pub enum Pressed {
    Ok,
    TimedOut,
    NoUser,
    Failed(String),
}

/// Shows the window and waits for the press or for `wait_seconds`.
/// `shown` runs once the window is on the screen.
pub fn show_message(args: &MessageArgs, it_name: &str, shown: impl FnOnce()) -> Pressed {
    show_platform(args, it_name, shown)
}

#[cfg(windows)]
fn show_platform(args: &MessageArgs, it_name: &str, shown: impl FnOnce()) -> Pressed {
    const MB_OK: u32 = 0x0;
    const MB_ICONINFORMATION: u32 = 0x40;
    const MB_SYSTEMMODAL: u32 = 0x1000;
    const MB_SETFOREGROUND: u32 = 0x10000;
    const MB_TOPMOST: u32 = 0x40000;
    const IDOK: u32 = 1;
    const IDTIMEOUT: u32 = 32000;
    if crate::platform::get_active_username().is_empty() {
        return Pressed::NoUser;
    }
    let session = crate::platform::windows::get_current_session_id(true);
    shown();
    let response = match crate::platform::windows::show_box(
        session,
        &window_title(it_name),
        &message_body(&args.title, &args.text),
        MB_OK | MB_ICONINFORMATION | MB_SYSTEMMODAL | MB_SETFOREGROUND | MB_TOPMOST,
        args.wait_seconds as u32,
        true,
    ) {
        Ok(response) => response,
        Err(err) => {
            return Pressed::Failed(format!(
                "The window could not be shown (error {}).",
                err.raw_os_error().unwrap_or(0)
            ))
        }
    };
    match response {
        IDOK => Pressed::Ok,
        IDTIMEOUT => Pressed::TimedOut,
        other => Pressed::Failed(format!("The window closed without OK ({other}).")),
    }
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn show_platform(args: &MessageArgs, it_name: &str, shown: impl FnOnce()) -> Pressed {
    super::linux_message::show(args, it_name, shown)
}

/// The system's own alert, which any process of the session can show: plain
/// text, on top, one button with the system's OK, no close box.
#[cfg(target_os = "macos")]
fn show_platform(args: &MessageArgs, it_name: &str, shown: impl FnOnce()) -> Pressed {
    use core_foundation::{
        base::{CFOptionFlags, TCFType},
        string::{CFString, CFStringRef},
        url::CFURLRef,
    };
    extern "C" {
        fn CFUserNotificationDisplayAlert(
            timeout: f64,
            flags: CFOptionFlags,
            icon: CFURLRef,
            sound: CFURLRef,
            localization: CFURLRef,
            header: CFStringRef,
            message: CFStringRef,
            default_button: CFStringRef,
            alternate_button: CFStringRef,
            other_button: CFStringRef,
            response: *mut CFOptionFlags,
        ) -> i32;
    }
    const NOTE_LEVEL: CFOptionFlags = 1;
    const RESPONSE_MASK: CFOptionFlags = 3;
    const DEFAULT_BUTTON: CFOptionFlags = 0;
    const TIMED_OUT: CFOptionFlags = 3;
    // The app at the login window runs as root: nobody is signed in there
    if crate::fleet::host_is_elevated() {
        return Pressed::NoUser;
    }
    let header = CFString::new(&window_title(it_name));
    let message = CFString::new(&message_body(&args.title, &args.text));
    shown();
    let mut response: CFOptionFlags = 0;
    let none: *const std::ffi::c_void = std::ptr::null();
    let error = unsafe {
        CFUserNotificationDisplayAlert(
            args.wait_seconds as f64,
            NOTE_LEVEL,
            none as _,
            none as _,
            none as _,
            header.as_concrete_TypeRef(),
            message.as_concrete_TypeRef(),
            none as _,
            none as _,
            none as _,
            &mut response,
        )
    };
    if error != 0 {
        return Pressed::Failed(format!("The window could not be shown (error {error})."));
    }
    match response & RESPONSE_MASK {
        DEFAULT_BUTTON => Pressed::Ok,
        TIMED_OUT => Pressed::TimedOut,
        other => Pressed::Failed(format!("The window closed without OK ({other}).")),
    }
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))
)))]
fn show_platform(_args: &MessageArgs, _it_name: &str, _shown: impl FnOnce()) -> Pressed {
    Pressed::Failed("This platform doesn't show the message window.".to_owned())
}

/// The data of a message result: when it was shown, and pressed.
pub fn message_data(shown_at: &str, confirmed_at: Option<&str>) -> Value {
    match confirmed_at {
        Some(at) => json!({"shown_at": shown_at, "confirmed_at": at}),
        None => json!({"shown_at": shown_at}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// Sessions by ID with their kinds; `stubborn` ones don't close when
    /// told to.
    #[derive(Default)]
    struct FakeSessions {
        open: RefCell<BTreeMap<i32, &'static str>>,
        stubborn: Vec<i32>,
        told: RefCell<Vec<i32>>,
    }

    impl Sessions for FakeSessions {
        fn alive(&self) -> Vec<i32> {
            self.open.borrow().keys().copied().collect()
        }
        fn kinds(&self, ids: &[i32]) -> Vec<&'static str> {
            ids.iter().filter_map(|id| self.open.borrow().get(id).copied()).collect()
        }
        fn disconnect(&self, ids: Vec<i32>) {
            self.told.borrow_mut().extend(&ids);
            self.open.borrow_mut().retain(|id, _| !ids.contains(id) || self.stubborn.contains(id));
        }
    }

    fn fake(open: &[(i32, &'static str)], stubborn: &[i32]) -> FakeSessions {
        FakeSessions {
            open: RefCell::new(open.iter().copied().collect()),
            stubborn: stubborn.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn end_sessions_ends_each_kind_and_says_how_many() {
        let ms = Duration::from_millis(1);
        let sessions = fake(&[(7, "remote"), (8, "file"), (9, "remote"), (10, "shell")], &[]);
        let o = end_sessions_with(&sessions, Duration::from_millis(50), ms);
        assert_eq!(o.outcome, "done");
        assert_eq!(o.data, json!({"ended": 4, "kinds": ["file", "remote", "shell"]}));
        assert_eq!(*sessions.told.borrow(), vec![7, 8, 9, 10]);
        assert!(sessions.alive().is_empty());
        // Nothing open: done, nothing told
        let none = fake(&[], &[]);
        let o = end_sessions_with(&none, Duration::from_millis(50), ms);
        assert_eq!(o.data, json!({"ended": 0, "kinds": []}));
        assert!(none.told.borrow().is_empty());
        // A session that doesn't close in time: failed, and how many stayed
        let sessions = fake(&[(1, "remote"), (2, "camera")], &[2]);
        let o = end_sessions_with(&sessions, Duration::from_millis(20), ms);
        assert_eq!(o.outcome, "failed");
        assert!(o.message.starts_with("1 of 2 sessions were still open"), "{}", o.message);
    }

    #[test]
    fn a_lock_is_done_only_when_every_session_is_locked() {
        assert_eq!(lock_result(0, 0, 0).code, code::NO_USER_SESSION);
        assert_eq!(lock_result(2, 2, 0).outcome, "done");
        assert_eq!(lock_result(2, 2, 0).data["locked"], 2);
        // A session a running locker says is still open (a desktop without a
        // locker, a second RDP session): a real failure
        let open = lock_result(2, 1, 1);
        assert_eq!(open.outcome, "failed");
        assert_eq!(open.code, code::FAILED);
        assert_eq!(open.message, "1 of 2 sessions locked.");
        // One open, one that can't be told: still a failure, not "not known"
        assert_eq!(lock_result(2, 0, 1).code, code::FAILED);
        // Nobody says the screen is open and no locker confirms the lock: the
        // result is not known, shown as that and never as failed
        let unknown = lock_result(1, 0, 0);
        assert_eq!(unknown.outcome, "failed");
        assert_eq!(unknown.code, code::LOCK_UNCONFIRMED);
        assert!(unknown.message.contains("doesn't say whether"), "{}", unknown.message);
    }

    /// The window says once who sends it, in its title; the body is the
    /// message itself, its title above its text, as they came.
    #[test]
    fn the_title_names_the_sender_and_the_body_is_the_message() {
        let text = "Visit https://example.com <b>now</b>\nsecond line";
        let body = message_body("Restart tonight", text);
        assert_eq!(body, format!("Restart tonight\n\n{text}"));
        let title = window_title("Example Ltd");
        assert!(title.contains("Example Ltd"), "{title}");
        assert!(!title.contains("{}"), "{title}");
        assert!(!body.contains("Example Ltd"));
        assert!(!window_title("").contains("()"));
    }

    #[cfg(target_os = "linux")]
    fn ids(sessions: Vec<Session>) -> Vec<String> {
        sessions.into_iter().map(|s| s.id).collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_persons_graphical_sessions_are_locked() {
        let session = |id: &str, uid: u32, kind: &str, class: &str, state: &str| {
            dm::parse_session(id, &format!("User={uid}\nType={kind}\nClass={class}\nState={state}\n"))
        };
        let sessions = vec![
            session("2", 1000, "wayland", "user", "online"),
            session("3", 0, "x11", "user-early", "active"),
            session("5", 1001, "tty", "user", "active"),
            session("6", 1001, "x11", "user", "closing"),
            session("c1", 120, "wayland", "greeter", "active"),
            // The login screen of a display manager that sets no class
            session("c2", 985, "x11", "user", "active"),
        ];
        assert_eq!(ids(graphical_sessions(sessions, |uid| uid == 985)), vec!["2", "3"]);
    }

    /// Without root a person's process locks only their own graphical session
    /// (#977), not another person's and not the login screen; the root service
    /// still locks every person's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_person_without_root_locks_only_their_own_session() {
        let session = |id: &str, uid: u32, kind: &str, class: &str, state: &str| {
            dm::parse_session(id, &format!("User={uid}\nType={kind}\nClass={class}\nState={state}\n"))
        };
        let sessions = || {
            vec![
                session("2", 1000, "wayland", "user", "active"), // the running person
                session("3", 1000, "tty", "user", "active"),     // same person, not graphical
                session("5", 1001, "x11", "user", "active"),     // another person
                session("c1", 985, "x11", "user", "active"),     // a login screen
            ]
        };
        let is_login = |uid: u32| uid == 985;
        // Not elevated: only uid 1000's graphical session.
        assert_eq!(ids(sessions_to_lock(sessions(), false, 1000, is_login)), vec!["2"]);
        // The root service: every signed-in person's, still not the login screen.
        assert_eq!(ids(sessions_to_lock(sessions(), true, 0, is_login)), vec!["2", "5"]);
    }
}
