//! What the fleet module needs from the computer besides running programs:
//! a place to keep its state and whether it runs with full rights. Tests
//! keep the state in memory, so they never touch the real config.

#[cfg(not(test))]
pub fn load(key: &str) -> String {
    hbb_common::config::LocalConfig::get_option(key)
}

#[cfg(not(test))]
pub fn store(key: &str, value: String) {
    hbb_common::config::LocalConfig::set_option(key.to_owned(), value);
}

/// [`store`], and whether it is on the disk now: a full one keeps nothing, and
/// says so in the log only.
#[cfg(not(test))]
pub fn store_for_sure(key: &str, value: String) -> bool {
    use hbb_common::config::{Config, LocalConfig, APP_NAME};
    LocalConfig::set_option(key.to_owned(), value.clone());
    let file = Config::path(format!("{}_local.toml", APP_NAME.read().unwrap()));
    LocalConfig::get_option_from_file(key) == value
        && std::fs::OpenOptions::new().append(true).open(file).and_then(|file| file.sync_all()).is_ok()
}

/// In a test the disk is full while [`FULL`] is set.
#[cfg(test)]
pub fn store_for_sure(key: &str, value: String) -> bool {
    let full = FULL.with(|full| full.get());
    if !full {
        store(key, value);
    }
    !full
}

#[cfg(test)]
thread_local! {
    pub static FULL: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

#[cfg(test)]
lazy_static::lazy_static! {
    static ref STORE: std::sync::Mutex<std::collections::HashMap<String, String>> =
        Default::default();
}

#[cfg(test)]
pub fn load(key: &str) -> String {
    STORE.lock().unwrap().get(key).cloned().unwrap_or_default()
}

#[cfg(test)]
pub fn store(key: &str, value: String) {
    STORE.lock().unwrap().insert(key.to_owned(), value);
}

/// True when the client runs as SYSTEM (Windows) or root, as the
/// installed service does.
pub fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        crate::platform::windows::is_root()
    }
    #[cfg(unix)]
    {
        unsafe { hbb_common::libc::geteuid() == 0 }
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

pub(super) fn can_run_admin_tasks() -> bool {
    // Full rights there are for the screen alone (telemetry.rs)
    if crate::common::serves_sign_in_screen() {
        return false;
    }
    super::identity::can_run_admin(is_elevated(), std::env::consts::OS) && crate::server_rights::granted()
}

pub use super::quote::{ps_quote, sh_quote};
