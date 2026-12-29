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

use hbb_common::{
    config::{keys::OPTION_KEY, Config},
    log,
};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};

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

/// Which server a person's own "on" is for: the public key of the one the
/// computer had then, [`NO_SERVER`] without one, [`MOVED`] after a move
/// turned the switch off, empty while it is off. Only the service writes it
/// ([`keep`]).
pub const SERVER_OPTION: &str = "nd-idle-server";
const NO_SERVER: &str = "none";
pub const MOVED: &str = "moved";

/// Turns a person's own "on" off once the computer has another server than
/// it was given to, or its first one. What the former server's policy had
/// set is handed back before.
pub fn end_after_move(options: &HashMap<String, String>, managed: bool) {
    let get = |key: &str| options.get(key).map_or("", |value| value.trim());
    let (off, server) = settle(get(OPTION) == "Y", managed, get(SERVER_OPTION), get(OPTION_KEY));
    if off {
        log::info!("sharing idle time ends with the move to another server");
        Config::set_option(OPTION.to_owned(), String::new());
    }
    if server != get(SERVER_OPTION) {
        Config::set_option(SERVER_OPTION.to_owned(), server);
    }
}

/// Whether the switch goes off, and what [`SERVER_OPTION`] is then. While a
/// policy manages the switch its value isn't the person's.
fn settle(on: bool, managed: bool, given_to: &str, server: &str) -> (bool, String) {
    let now = if server.is_empty() { NO_SERVER } else { server };
    match given_to {
        _ if managed => (false, given_to.to_owned()),
        MOVED if !on => (false, MOVED.to_owned()),
        _ if !on => (false, String::new()),
        "" | MOVED => (false, now.to_owned()),
        _ if given_to == now => (false, now.to_owned()),
        _ => (true, MOVED.to_owned()),
    }
}

/// Keeps [`SERVER_OPTION`] as the service has it in options another process
/// hands it.
pub fn keep(incoming: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    match current.get(SERVER_OPTION) {
        Some(value) => incoming.insert(SERVER_OPTION.to_owned(), value.clone()),
        None => incoming.remove(SERVER_OPTION),
    };
}

/// The server that takes the value, by the address and the key it answered
/// under. Not kept over a restart: the next sealed answer says it again.
/// Only a heartbeat that has something to seal is answered with it. The
/// ones between two reports are plain on Desktop and change nothing.
#[derive(Default)]
pub struct Taken(Option<(String, String)>);

impl Taken {
    /// `asked_sealed` is whether the heartbeat was one to seal, `sealed` are
    /// the fields of a sealed answer, None for any other one.
    pub fn note(&mut self, asked_sealed: bool, sealed: Option<&HashMap<String, Value>>, url: &str, key: &str) {
        if !asked_sealed {
            return;
        }
        let taken = sealed.map_or(false, |fields| {
            fields.get(TAKEN_FIELD) == Some(&Value::Bool(true))
        });
        self.0 = (taken && !key.is_empty()).then(|| (url.to_owned(), key.to_owned()));
    }

    pub fn by(&self, url: &str, key: &str) -> bool {
        matches!(&self.0, Some((u, k)) if u == url && k == key)
    }
}

/// Whether a report is the regular one: nothing `asked_for` it (a nudge, a
/// result, a response action), and the last regular one is `interval` ago.
pub fn is_regular(asked_for: bool, last: Option<Duration>, interval: Duration) -> bool {
    !asked_for && last.map_or(true, |ago| ago >= interval)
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
    fn a_yes_is_for_the_server_the_computer_had_then() {
        // (on, managed, given to, server now) -> (goes off, given to)
        for (state, off, given_to) in [
            ((true, false, "", "A"), false, "A"),
            ((true, false, "A", "A"), false, "A"),
            ((true, false, "A", "B"), true, "moved"),
            ((false, false, "moved", "B"), false, "moved"),
            // On again for B, also after a restart before B has answered
            ((true, false, "moved", "B"), false, "B"),
            ((true, false, "B", "B"), false, "B"),
            // Without a server, and then the first one
            ((true, false, "", ""), false, "none"),
            ((true, false, "none", ""), false, "none"),
            ((true, false, "none", "A"), true, "moved"),
            ((false, false, "A", "A"), false, ""),
            // A policy's yes is nobody's, and the person's own waits
            ((true, true, "", "A"), false, ""),
            ((false, true, "A", "A"), false, "A"),
        ] {
            let (on, managed, before, server) = state;
            assert_eq!(settle(on, managed, before, server), (off, given_to.to_owned()), "{state:?}");
        }
    }

    #[test]
    fn only_the_server_that_said_it_takes_the_value() {
        let sealed = |value: Value| HashMap::from([(TAKEN_FIELD.to_owned(), value)]);
        let mut taken = Taken::default();
        assert!(!taken.by("https://a/api/heartbeat", "A"));
        taken.note(true, Some(&sealed(json!(true))), "https://a/api/heartbeat", "A");
        assert!(taken.by("https://a/api/heartbeat", "A"));
        assert!(!taken.by("https://b/api/heartbeat", "A"), "another address");
        assert!(!taken.by("https://a/api/heartbeat", "B"), "another server");
        taken.note(true, None, "https://a/api/heartbeat", "A");
        assert!(!taken.by("https://a/api/heartbeat", "A"), "an answer that isn't sealed");
        for not in [Some(sealed(json!("true"))), Some(HashMap::new())] {
            taken.note(true, not.as_ref(), "https://a/api/heartbeat", "A");
            assert!(!taken.by("https://a/api/heartbeat", "A"));
        }
    }

    /// Report, plain heartbeats, report: the second one may have the value.
    #[test]
    fn a_plain_heartbeat_between_two_reports_changes_nothing() {
        let (url, key) = ("https://a/api/heartbeat", "A");
        let says_so = HashMap::from([(TAKEN_FIELD.to_owned(), json!(true))]);
        let mut taken = Taken::default();
        taken.note(false, Some(&says_so), url, key);
        assert!(!taken.by(url, key), "nobody asked");
        taken.note(true, Some(&says_so), url, key);
        for _ in 0..5 {
            taken.note(false, None, url, key);
        }
        assert!(taken.by(url, key));
    }

    #[test]
    fn a_report_somebody_asked_for_is_not_the_regular_one() {
        let minute = Duration::from_secs(60);
        assert!(is_regular(false, None, minute));
        assert!(is_regular(false, Some(minute), minute));
        assert!(!is_regular(false, Some(minute / 2), minute));
        assert!(!is_regular(true, None, minute));
        assert!(!is_regular(true, Some(minute * 5), minute));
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
