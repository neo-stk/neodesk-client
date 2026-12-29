//! How long nobody used this computer, for the server's alert rules on idle
//! time. It goes out only while "Share idle time with the server" is on: off
//! until the person at the computer, or the organization's policy, turns it
//! on. The value is the seconds since the last use of the keyboard or mouse
//! and says nothing about what was done.

use hbb_common::config::Config;

/// The switch. A server sets and locks it through its policy
/// (hbbs_http::sync::SERVER_MANAGED_OPTIONS).
pub const OPTION: &str = "telemetry-idle-enabled";

/// Listed by an app that has the switch. A server sends the policy's value
/// only to such an app: an older one would keep it as the person's own.
pub const CAPABILITY: &str = "telemetry.idle_v1";

/// Whether this app has the switch: not on phones, and not without a
/// desktop.
pub fn capable() -> bool {
    cfg!(any(windows, target_os = "linux", target_os = "macos")) && !crate::headless::ENABLED
}

/// The state for the usage report, and the seconds without input when it may
/// say them and the system tells them.
pub fn report() -> (&'static str, Option<u64>) {
    report_of(
        capable() && Config::get_option(OPTION) == "Y",
        system::seconds,
    )
}

fn report_of(shared: bool, read: impl FnOnce() -> Option<u64>) -> (&'static str, Option<u64>) {
    if !shared {
        return ("permission_denied", None);
    }
    match read() {
        Some(seconds) => ("ok", Some(seconds)),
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
    fn nothing_is_read_while_the_switch_is_off() {
        let read = || -> Option<u64> { panic!("read without permission") };
        assert_eq!(report_of(false, read), ("permission_denied", None));
        assert_eq!(report_of(true, || Some(90)), ("ok", Some(90)));
        assert_eq!(report_of(true, || None), ("unavailable", None));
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
