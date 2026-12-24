//! Whether the server of this computer may use the full rights its service
//! has here.
//!
//! The service runs as LocalSystem or root, and takes tasks from the
//! computer's server. Who sets the first server needs no rights, so people
//! can set up NeoDesk in the app. Such a server gets the screen, the
//! keyboard and the mouse, and learns how the computer is doing. Tasks with
//! full rights it gets only once an administrator allowed it: by setting the
//! server (the command line, an installer, an unlocked settings page), or
//! afterwards with `--allow-server` or the button on the Server page.
//!
//! The service keeps the public key of the server that was allowed in
//! [`OPTION`], which no other process can write (`keep`, as for
//! kx_minimum.rs). Another server has another key, so the question is open
//! again after a move. A new address of the same server changes nothing.
//!
//! The server of a computer from before this version counts as allowed
//! ([`settle`]): nobody can tell any more who set it.

use hbb_common::{
    config::{self, keys::OPTION_KEY, Config},
    log,
};
use std::collections::HashMap;

/// The service option that holds the key of the server an administrator
/// allowed, or [`OPEN`].
pub const OPTION: &str = "nd-allowed-server";

/// No server is allowed. Not the same as an empty option, which says that
/// this version hasn't looked yet.
const OPEN: &str = "none";

/// Whether the server may use the service's full rights.
pub fn granted() -> bool {
    #[cfg(test)]
    if let Some(granted) = TEST_GRANTED.with(|cell| cell.get()) {
        return granted;
    }
    fixed_by_install() || is_granted(&Config::get_option(OPTION), &Config::get_option(OPTION_KEY))
}

/// Whether this process has full rights that the server may not use. What it
/// does on the server's word is then the list for the sign-in screen
/// (telemetry.rs).
pub fn withheld() -> bool {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return false;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return crate::fleet::host_is_elevated() && !granted();
}

fn is_granted(allowed: &str, key: &str) -> bool {
    let key = key.trim();
    !key.is_empty() && allowed.trim() == key
}

/// Whether the build or its installer fixed the server: compiled in, or in
/// the install-time file, which only an administrator can write.
fn fixed_by_install() -> bool {
    config::OVERWRITE_SETTINGS
        .read()
        .unwrap()
        .get(OPTION_KEY)
        .map_or(false, |key| !key.trim().is_empty())
}

#[cfg(test)]
thread_local! {
    static TEST_GRANTED: std::cell::Cell<Option<bool>> = std::cell::Cell::new(None);
}

/// Sets the answer for this thread's tests until the guard drops.
#[cfg(test)]
pub fn test_granted(granted: bool) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_GRANTED.with(|cell| cell.set(None));
        }
    }
    TEST_GRANTED.with(|cell| cell.set(Some(granted)));
    Reset
}

/// At the start of the service: the first time this version runs, the server
/// that is set counts as allowed.
pub fn settle() {
    if Config::get_option(OPTION).is_empty() {
        Config::set_option(OPTION.to_owned(), settled(&Config::get_option(OPTION_KEY)));
    }
}

fn settled(key: &str) -> String {
    match key.trim() {
        "" => OPEN.to_owned(),
        key => key.to_owned(),
    }
}

/// An install took over the settings of a person's profile, before the
/// service starts. `by_administrator`: the profile is an administrator's.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn note_import(by_administrator: bool) {
    let key = if by_administrator { Config::get_option(OPTION_KEY) } else { String::new() };
    Config::set_option(OPTION.to_owned(), settled(&key));
}

/// An administrator allows the server with `key`, the one they were shown.
/// False when another one is set by now, or none.
pub fn allow(key: &str) -> bool {
    if key.trim().is_empty() || key.trim() != Config::get_option(OPTION_KEY).trim() {
        return false;
    }
    log::info!("An administrator allowed this computer's server to use full rights");
    Config::set_option(OPTION.to_owned(), settled(key));
    true
}

/// The server in `options` as an administrator is shown it before they allow
/// it: the host the app really connects to, in ASCII, and its key. None
/// without a server, or for an address that reads as another one.
pub fn shown(options: &HashMap<String, String>) -> Option<(String, String)> {
    let get = |name: &str| options.get(name).map_or("", |v| v.trim()).to_owned();
    let key = get(OPTION_KEY);
    let api = crate::common::get_api_server(get("api-server"), get("custom-rendezvous-server"));
    let host = real_host(&api)?;
    (!key.is_empty()).then_some((host, key))
}

/// Whether the Server page offers to allow the server: the service of this
/// computer has full rights and says that no administrator allowed the server
/// that is set. Only Windows for now: the other systems' windows belong to
/// services that take no such tasks, or have none.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn offer(options: &HashMap<String, String>) -> bool {
    let get = |name: &str| options.get(name).map_or("", String::as_str);
    !fixed_by_install()
        && !get(OPTION).is_empty()
        && !get(OPTION_KEY).trim().is_empty()
        && !is_granted(get(OPTION), get(OPTION_KEY))
}

/// The host and port of an http(s) address, as the address parser of the HTTP
/// client reads them. A name before an @ and a backslash make an address look
/// like another one, so there is none for these.
fn real_host(address: &str) -> Option<String> {
    let url = url::Url::parse(address.trim()).ok()?;
    if address.contains(['\\', '@']) || !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = url.host_str().filter(|host| host.is_ascii() && !host.is_empty())?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// Keeps the service's answer in options another process hands it.
pub fn keep(incoming: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    match current.get(OPTION) {
        Some(value) => {
            incoming.insert(OPTION.to_owned(), value.clone());
        }
        None => {
            incoming.remove(OPTION);
        }
    }
}

/// [`keep`] for options that somebody with administrator rights sends. When
/// they set another server with them, they allow it.
pub fn keep_or_allow(incoming: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    let moves = crate::settings_lock::SERVER_OPTIONS.iter().any(|name| {
        let of = |options: &HashMap<String, String>| options.get(*name).map_or("", |v| v.trim()).to_owned();
        of(incoming) != of(current)
    });
    keep(incoming, current);
    if moves {
        let key = incoming.get(OPTION_KEY).cloned().unwrap_or_default();
        incoming.insert(OPTION.to_owned(), settled(&key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
    }

    fn granted_in(options: &HashMap<String, String>) -> bool {
        let get = |name: &str| options.get(name).map_or("", String::as_str);
        is_granted(get(OPTION), get(OPTION_KEY))
    }

    const NONE: &[(&str, &str)] = &[(OPTION, OPEN)];
    const MINE: &[(&str, &str)] = &[("custom-rendezvous-server", "mine.example"), ("key", "MINE")];

    /// Whoever sets the first server without rights can't allow it with the
    /// same message, whatever that says.
    #[test]
    fn a_server_set_without_rights_gets_none() {
        let current = options(NONE);
        let mut sent = options(MINE);
        sent.insert(OPTION.to_owned(), "MINE".to_owned());
        keep(&mut sent, &current);
        assert!(!granted_in(&sent));
        // Nor before this version looked for the first time
        let mut sent = options(MINE);
        sent.insert(OPTION.to_owned(), "MINE".to_owned());
        keep(&mut sent, &HashMap::new());
        assert_eq!(sent.get(OPTION), None);
    }

    #[test]
    fn an_administrator_allows_the_server_they_set_and_no_other() {
        let mut set = options(MINE);
        keep_or_allow(&mut set, &options(NONE));
        assert!(granted_in(&set));
        // The person moves it, where the lock lets them: open again
        let mut moved = set.clone();
        moved.insert("key".to_owned(), "OTHER".to_owned());
        keep(&mut moved, &set);
        assert!(!granted_in(&moved));
        // A new address of the same server is none
        let mut address = set.clone();
        address.insert("custom-rendezvous-server".to_owned(), "new.example".to_owned());
        keep(&mut address, &set);
        assert!(granted_in(&address));
    }

    /// An administrator who changes something else doesn't allow a server
    /// without knowing.
    #[test]
    fn another_setting_of_an_administrator_allows_nothing() {
        let mut current = options(MINE);
        current.insert(OPTION.to_owned(), OPEN.to_owned());
        let mut sent = current.clone();
        sent.insert("enable-audio".to_owned(), "N".to_owned());
        keep_or_allow(&mut sent, &current);
        assert!(!granted_in(&sent));
    }

    #[test]
    fn an_administrator_is_shown_the_host_the_app_connects_to() {
        assert_eq!(real_host("https://desk.example/").as_deref(), Some("desk.example"));
        assert_eq!(real_host("http://desk.example:21114").as_deref(), Some("desk.example:21114"));
        // Letters that look like others show as what they are
        assert_eq!(real_host("https://d\u{435}sk.example").as_deref(), Some("xn--dsk-rdd.example"));
        for address in [
            r"https://evil.example\@good.example",
            "https://good.example@evil.example",
            "ftp://good.example",
            "good.example",
            "",
        ] {
            assert_eq!(real_host(address), None, "{address}");
        }
    }

    #[test]
    fn the_page_offers_to_allow_a_server_that_waits() {
        let mut waiting = options(MINE);
        waiting.insert(OPTION.to_owned(), OPEN.to_owned());
        assert!(offer(&waiting));
        waiting.insert(OPTION.to_owned(), "MINE".to_owned());
        assert!(!offer(&waiting));
        // No server, or a service that doesn't know the question
        assert!(!offer(&options(NONE)));
        assert!(!offer(&options(MINE)));
    }

    #[test]
    fn the_server_from_before_counts_and_a_later_one_does_not() {
        assert!(is_granted(&settled("MINE"), "MINE"));
        // No server yet: the first one somebody sets is not from before
        assert_eq!(settled(""), OPEN);
        assert!(!is_granted(&settled(""), "MINE"));
        assert!(!is_granted("", ""));
    }
}
