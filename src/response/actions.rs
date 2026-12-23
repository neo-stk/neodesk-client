//! The one-shot actions on the computer: end the incoming sessions, lock
//! the screen, show the message window. Each runs on a thread of its own;
//! mod.rs checks the command first.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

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
/// (LocalSystem in the signed-in person's session) and root on Linux.
pub fn can_lock() -> bool {
    cfg!(any(windows, target_os = "linux")) && crate::fleet::host_is_elevated()
}

/// Locks the signed-in person's session.
pub fn lock_screen() -> Outcome {
    if !can_lock() {
        return Outcome::refused(if cfg!(any(windows, target_os = "linux")) {
            code::NOT_ELEVATED
        } else {
            code::UNSUPPORTED_OS
        });
    }
    lock_platform()
}

/// The result of a lock over `total` signed-in sessions of which
/// `locked` are locked afterwards (wire format 3.2: every signed-in user's
/// session).
pub fn lock_result(total: usize, locked: usize) -> Outcome {
    if total == 0 {
        Outcome::refused(code::NO_USER_SESSION)
    } else if locked >= total {
        Outcome::done(json!({"locked": locked}))
    } else {
        Outcome::failed(code::FAILED, &format!("{locked} of {total} sessions locked."))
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
            return lock_result(sessions.len(), locked);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The graphical sessions logind knows, as `loginctl list-sessions` and
/// `show-session` name them: their ids.
#[cfg(target_os = "linux")]
pub fn graphical_sessions(list: &str, kind_of: impl Fn(&str) -> String) -> Vec<String> {
    list.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|id| id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .filter(|id| matches!(kind_of(id).trim(), "x11" | "wayland" | "mir"))
        .map(str::to_owned)
        .collect()
}

#[cfg(target_os = "linux")]
fn lock_platform() -> Outcome {
    let loginctl = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("loginctl").args(args).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let Some(list) = loginctl(&["list-sessions", "--no-legend"]) else {
        return Outcome::failed(code::FAILED, "loginctl is not available.");
    };
    let sessions = graphical_sessions(&list, |id| {
        loginctl(&["show-session", id, "-p", "Type", "--value"]).unwrap_or_default()
    });
    if sessions.is_empty() {
        return lock_result(0, 0);
    }
    for id in &sessions {
        loginctl(&["lock-session", id]);
    }
    // Done only for sessions logind says are locked: a desktop without a
    // locker ignores the request
    let locked_now = || {
        sessions
            .iter()
            .filter(|id| {
                loginctl(&["show-session", id, "-p", "LockedHint", "--value"]).map_or(false, |v| v.trim() == "yes")
            })
            .count()
    };
    let start = Instant::now();
    loop {
        let locked = locked_now();
        if locked == sessions.len() || start.elapsed() >= Duration::from_secs(5) {
            return lock_result(sessions.len(), locked);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn lock_platform() -> Outcome {
    Outcome::refused(code::UNSUPPORTED_OS)
}

/// Whether this build shows the message window: the Windows service,
/// which shows it in the signed-in person's session, and a Linux desktop
/// with zenity or kdialog (linux_message.rs). Not NeoDesk Headless,
/// which has nobody at the screen.
pub fn can_message() -> bool {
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
    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSSendMessageW(
            server: *mut std::ffi::c_void,
            session_id: u32,
            title: *const u16,
            title_len: u32,
            message: *const u16,
            message_len: u32,
            style: u32,
            timeout: u32,
            response: *mut u32,
            wait: i32,
        ) -> i32;
    }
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
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
    // Windows draws the box's text as it is: no markup, no links
    let title = wide(&window_title(it_name));
    let body = wide(&message_body(&args.title, &args.text).replace('\n', "\r\n"));
    shown();
    let mut response = 0u32;
    let ok = unsafe {
        WTSSendMessageW(
            std::ptr::null_mut(),
            session,
            title.as_ptr(),
            (title.len() * 2) as u32,
            body.as_ptr(),
            (body.len() * 2) as u32,
            MB_OK | MB_ICONINFORMATION | MB_SYSTEMMODAL | MB_SETFOREGROUND | MB_TOPMOST,
            args.wait_seconds as u32,
            &mut response,
            1,
        )
    };
    if ok == 0 {
        return Pressed::Failed(format!(
            "The window could not be shown (error {}).",
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        ));
    }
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

#[cfg(not(any(windows, all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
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
        assert_eq!(lock_result(0, 0).code, code::NO_USER_SESSION);
        assert_eq!(lock_result(2, 2).outcome, "done");
        assert_eq!(lock_result(2, 2).data["locked"], 2);
        // One session of two stayed open (a desktop without a locker, a
        // second RDP session): not done
        let partly = lock_result(2, 1);
        assert_eq!(partly.outcome, "failed");
        assert_eq!(partly.message, "1 of 2 sessions locked.");
        assert_eq!(lock_result(1, 0).outcome, "failed");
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
    #[test]
    fn only_graphical_sessions_are_locked() {
        let list = "  2 1000 alice seat0 tty2\n  5 1001 bob - pts/0\nc1 0 root - -\n";
        let kinds = |id: &str| match id {
            "2" => "wayland\n".to_owned(),
            "5" => "tty".to_owned(),
            _ => "unspecified".to_owned(),
        };
        assert_eq!(graphical_sessions(list, kinds), vec!["2".to_owned()]);
    }
}
