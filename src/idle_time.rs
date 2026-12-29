//! How long nobody used this computer, for the server's alert rules on idle
//! time. It goes out only while "Share idle time with the server" is on: off
//! until the person at the computer, or the organization's policy, turns it
//! on. The value is the time since the last use of the keyboard or mouse and
//! says nothing about what was done.
//!
//! It is kept as coarse as the rules need it: whole minutes, with the regular
//! usage report only, and only to a server that says in its sealed answer
//! that it takes the value ([`TAKEN_FIELD`]) and so doesn't store it. A
//! person's own "on" is for the server the computer had then: after a move
//! to another one it is off ([`end_after_move`]).

use hbb_common::{config::Config, log};
use serde_json::{json, Value};
use std::sync::Mutex;

/// The switch. A server sets and locks it through its policy
/// (hbbs_http::sync::SERVER_MANAGED_OPTIONS).
pub const OPTION: &str = "telemetry-idle-enabled";

/// Listed by an app that has the switch. A server sends the policy's value
/// only to such an app: an older one would keep it as the person's own.
pub const CAPABILITY: &str = "telemetry.idle_v1";

/// True in the sealed heartbeat answer of a server that takes the value.
pub const TAKEN_FIELD: &str = "idle_time_taken";

/// Whether this app has the switch: not without a desktop.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn capable() -> bool {
    !crate::headless::ENABLED
}

/// Phones don't have it.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn capable() -> bool {
    false
}

/// Adds the state to a usage report, and beside the metrics the seconds
/// without input when it may say them and the system tells them. The server
/// keeps the metrics.
pub fn add_to(report: &mut Value) {
    if capable() {
        add(report, Config::get_option(OPTION) == "Y", system::seconds);
    }
}

fn add(report: &mut Value, shared: bool, read: impl FnOnce() -> Option<u64>) {
    let (state, seconds) = report_of(shared, read);
    report["status"]["idle"] = json!(state);
    if let Some(seconds) = seconds {
        report["idle_seconds"] = json!(seconds);
    }
}

/// Turns the switch off once the computer has another server than the one it
/// was on for. `former` says that the last sealed answer came from another
/// server than the settings name, `server` is the one they name. What the
/// former server's policy had set is handed back before.
pub fn end_after_move(former: bool, server: &str) {
    lazy_static::lazy_static! {
        static ref ENDED_FOR: Mutex<Option<String>> = Mutex::new(None);
    }
    if ends(former, server, &mut ENDED_FOR.lock().unwrap()) && Config::get_option(OPTION) == "Y" {
        log::info!("sharing idle time ends with the move to another server");
        Config::set_option(OPTION.to_owned(), String::new());
    }
}

/// Once per move: a person can turn it on for the new server before that one
/// has answered.
fn ends(former: bool, server: &str, ended_for: &mut Option<String>) -> bool {
    if !former {
        *ended_for = None;
        return false;
    }
    if ended_for.as_deref() == Some(server) {
        return false;
    }
    *ended_for = Some(server.to_owned());
    true
}

fn report_of(shared: bool, read: impl FnOnce() -> Option<u64>) -> (&'static str, Option<u64>) {
    if !shared {
        return ("permission_denied", None);
    }
    match read() {
        // Whole minutes: the rules need no more
        Some(seconds) => ("ok", Some(seconds / 60 * 60)),
        None => ("unavailable", None),
    }
}

#[cfg(windows)]
mod system {
    pub fn seconds() -> Option<u64> {
        crate::resource_control::monitors::windows::idle_seconds().ok()
    }
}

#[cfg(target_os = "macos")]
mod system {
    pub fn seconds() -> Option<u64> {
        crate::resource_control::monitors::macos::idle_seconds().ok()
    }
}

#[cfg(target_os = "linux")]
mod system {
    use hbb_common::log;
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        time::Duration,
    };

    /// How long the desktop has to answer
    const WAIT: Duration = Duration::from_secs(2);
    /// A reading that got no answer yet
    static WAITING: AtomicBool = AtomicBool::new(false);

    /// Read beside the heartbeat, which must not wait for a desktop that
    /// hangs.
    pub fn seconds() -> Option<u64> {
        if WAITING.swap(true, Ordering::SeqCst) {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let read = if crate::platform::linux::is_x11() {
                x11()
            } else {
                gnome()
            };
            WAITING.store(false, Ordering::SeqCst);
            tx.send(read).ok();
        });
        match rx.recv_timeout(WAIT) {
            Ok(Ok(seconds)) => Some(seconds),
            Ok(Err(err)) => {
                log::debug!("idle time: {err}");
                None
            }
            Err(_) => None,
        }
    }

    /// The X server's own count (MIT-SCREEN-SAVER).
    pub(super) fn x11() -> Result<u64, String> {
        use x11rb::{connection::Connection, protocol::screensaver::ConnectionExt};
        let (conn, screen) = x11rb::connect(None).map_err(|err| err.to_string())?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .ok_or("the X server has no screen")?
            .root;
        let info = conn
            .screensaver_query_info(root)
            .map_err(|err| err.to_string())?
            .reply()
            .map_err(|err| err.to_string())?;
        Ok(u64::from(info.ms_since_user_input) / 1000)
    }

    /// Wayland has no common way to ask. GNOME's compositor tells it over
    /// D-Bus; on another one the idle time stays unknown.
    fn gnome() -> Result<u64, String> {
        let conn = dbus::blocking::Connection::new_session().map_err(|err| err.to_string())?;
        let monitor = conn.with_proxy(
            "org.gnome.Mutter.IdleMonitor",
            "/org/gnome/Mutter/IdleMonitor/Core",
            WAIT,
        );
        let (ms,): (u64,) = monitor
            .method_call("org.gnome.Mutter.IdleMonitor", "GetIdletime", ())
            .map_err(|err| err.to_string())?;
        Ok(ms / 1000)
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod system {
    pub fn seconds() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_has_the_value_only_while_the_switch_is_on() {
        let reported = |shared: bool, read: fn() -> Option<u64>| {
            let mut report = json!({"metrics": {"cpu_percent": 1}, "status": {"metrics": "ok"}});
            add(&mut report, shared, read);
            assert_eq!(report["metrics"], json!({"cpu_percent": 1}), "the server keeps these");
            (report["status"]["idle"].clone(), report.get("idle_seconds").cloned())
        };
        assert_eq!(
            reported(false, || panic!("read without permission")),
            (json!("permission_denied"), None)
        );
        assert_eq!(reported(true, || Some(59)), (json!("ok"), Some(json!(0))));
        assert_eq!(reported(true, || Some(1234)), (json!("ok"), Some(json!(1200))));
        assert_eq!(reported(true, || None), (json!("unavailable"), None));
    }

    #[test]
    fn a_move_to_another_server_ends_it_once() {
        let mut ended_for = None;
        assert!(!ends(false, "A", &mut ended_for), "the same server");
        assert!(ends(true, "B", &mut ended_for), "moved");
        assert!(!ends(true, "B", &mut ended_for), "on again for B before it answers");
        assert!(ends(true, "C", &mut ended_for), "and on to the next one");
        assert!(!ends(false, "C", &mut ended_for));
        assert!(ends(true, "B", &mut ended_for), "and back");
    }

    /// The tests run on a display of their own (tests.yml).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_x_server_tells_the_idle_time() {
        if std::env::var_os("DISPLAY").is_some() {
            system::x11().expect("the display's idle time");
        }
    }
}
