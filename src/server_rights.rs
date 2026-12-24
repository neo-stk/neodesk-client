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
    config::{
        self,
        keys::{OPTION_API_SERVER, OPTION_CUSTOM_RENDEZVOUS_SERVER, OPTION_KEY},
        Config,
    },
    log,
};
use serde::{Deserialize, Serialize};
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

/// Whether NeoDesk Headless takes no shell and no files session now. The word
/// of its server opens them, or the device password from it, and they have the
/// rights of whichever account it names.
pub fn closes_headless() -> bool {
    crate::headless::ENABLED && withheld()
}

/// The answer to such a session.
pub const HEADLESS_CLOSED: &str = "This computer's server is not allowed to manage it yet. An administrator has to run neodesk --allow-server there.";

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

/// The server an administrator is shown, as the settings name it. It is handed
/// to the service as a whole, so what they saw is what they allow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub key: String,
    id_server: String,
    api: String,
}

impl Shown {
    /// The server in `options`, None without one.
    pub fn of(options: &HashMap<String, String>) -> Option<Self> {
        let get = |name: &str| options.get(name).map_or("", |v| v.trim()).to_owned();
        let id_server = crate::common::get_custom_rendezvous_server(get(OPTION_CUSTOM_RENDEZVOUS_SERVER));
        let api = crate::common::get_api_server(get(OPTION_API_SERVER), get(OPTION_CUSTOM_RENDEZVOUS_SERVER));
        let shown = Self { key: get(OPTION_KEY), id_server, api };
        (!shown.key.is_empty() && !shown.id_server.is_empty()).then_some(shown)
    }

    /// The hosts the app really connects to, in ASCII: the API server's, and
    /// the ID server's when it is another one, as requests to the API go
    /// through it too. None when one of the addresses reads as another one.
    pub fn hosts(&self) -> Option<String> {
        let api = real_host(&self.api)?;
        let id_server = match self.id_server.contains("://") {
            true => real_host(&self.id_server)?,
            false => real_host(&format!("http://{}", self.id_server))?,
        };
        let name = |url: &url::Url| url.host_str().unwrap_or_default().to_owned();
        Some(if name(&api) == name(&id_server) {
            with_port(&api)
        } else {
            format!("{}, {}", with_port(&id_server), with_port(&api))
        })
    }

    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// An administrator allows the server they were shown ([`Shown::to_text`]).
/// False when it isn't the one that is set by now, or can't be shown.
pub fn allow(shown: &str) -> bool {
    let Ok(shown) = serde_json::from_str::<Shown>(shown) else {
        return false;
    };
    if !may_allow(&shown, &Config::get_options()) {
        return false;
    }
    log::info!("An administrator allowed this computer's server to use full rights");
    Config::set_option(OPTION.to_owned(), settled(&shown.key));
    true
}

fn may_allow(shown: &Shown, current: &HashMap<String, String>) -> bool {
    shown.hosts().is_some() && Shown::of(current).as_ref() == Some(shown)
}

/// The server that is set comes from what only an administrator writes.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn allow_installed() {
    Config::set_option(OPTION.to_owned(), settled(&Config::get_option(OPTION_KEY)));
}

/// Whether the Server page offers to allow the server: the service of this
/// computer has full rights and says that no administrator allowed the server
/// that is set. Only Windows for now: the other systems' windows belong to
/// services that take no such tasks, or have none.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn offer(options: &HashMap<String, String>) -> bool {
    !fixed_by_install() && waits(options)
}

/// Whether `options` name a server that no administrator allowed.
fn waits(options: &HashMap<String, String>) -> bool {
    let get = |name: &str| options.get(name).map_or("", String::as_str);
    !get(OPTION).is_empty()
        && !get(OPTION_KEY).trim().is_empty()
        && !is_granted(get(OPTION), get(OPTION_KEY))
}

/// An address as the address parser of the HTTP client reads it. A name before
/// an @ and a backslash make an address look like another one, so there is none
/// for these.
fn real_host(address: &str) -> Option<url::Url> {
    let url = url::Url::parse(address).ok()?;
    if address.contains(['\\', '@']) || !matches!(url.scheme(), "https" | "http" | "wss" | "ws") {
        return None;
    }
    let plain = url.host_str().map_or(false, |host| host.is_ascii() && !host.is_empty());
    plain.then_some(url)
}

fn with_port(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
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

    fn hosts_of(id_server: &str, api: &str) -> Option<String> {
        Shown::of(&options(&[("custom-rendezvous-server", id_server), ("api-server", api), ("key", "MINE")]))?.hosts()
    }

    #[test]
    fn an_administrator_is_shown_every_host_the_app_connects_to() {
        let shown = |id_server: &str, api: &str| hosts_of(id_server, api).unwrap_or_default();
        assert_eq!(shown("desk.example", "https://desk.example/"), "desk.example");
        assert_eq!(shown("desk.example:21116", "https://desk.example:8443"), "desk.example:8443");
        assert_eq!(shown("desk.example", ""), "desk.example:21121");
        // The API's address alone doesn't name the server
        assert_eq!(shown("other.example", "https://desk.example"), "other.example, desk.example");
        // Letters that look like others show as what they are
        assert_eq!(shown("d\u{435}sk.example", "https://desk.example"), "xn--dsk-rdd.example, desk.example");
        for (id_server, api) in [
            ("desk.example", r"https://other.example\@desk.example"),
            ("desk.example", "https://desk.example@other.example"),
            ("desk.example", "ftp://desk.example"),
            ("desk.example", "desk.example"),
            ("desk.example@other.example", "https://desk.example"),
            (r"other.example\desk.example", "https://desk.example"),
            ("ftp://desk.example", "https://desk.example"),
            ("", "https://desk.example"),
        ] {
            assert_eq!(hosts_of(id_server, api), None, "{id_server} {api}");
        }
    }

    /// The settings can change while the administrator reads the question.
    #[test]
    fn only_the_server_that_was_shown_is_allowed() {
        let mut current = options(MINE);
        current.insert("api-server".to_owned(), "https://mine.example".to_owned());
        let shown = Shown::of(&current).unwrap();
        assert!(may_allow(&serde_json::from_str(&shown.to_text()).unwrap(), &current));
        for (name, value) in [
            ("custom-rendezvous-server", "other.example"),
            ("api-server", "https://other.example"),
            ("key", "OTHER"),
        ] {
            let mut changed = current.clone();
            changed.insert(name.to_owned(), value.to_owned());
            assert!(!may_allow(&shown, &changed), "{name}");
        }
        // Nor one that can't be shown plainly
        current.insert("api-server".to_owned(), "https://mine.example@other.example".to_owned());
        assert!(!may_allow(&Shown::of(&current).unwrap(), &current));
        assert!(!allow("MINE"));
    }

    #[test]
    fn the_page_offers_to_allow_a_server_that_waits() {
        let mut waiting = options(MINE);
        waiting.insert(OPTION.to_owned(), OPEN.to_owned());
        assert!(waits(&waiting));
        waiting.insert(OPTION.to_owned(), "MINE".to_owned());
        assert!(!waits(&waiting));
        // No server, or a service that doesn't know the question
        assert!(!waits(&options(NONE)));
        assert!(!waits(&options(MINE)));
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
