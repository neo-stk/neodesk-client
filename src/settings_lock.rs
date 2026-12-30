//! The lock of the settings that the Security and Server pages keep under
//! Unlock and the settings commands change only with administrator rights
//! (neodeskapp/neodesk#439). The window, the tray and the command line
//! keep them locked for the person, and the installed service on Windows
//! holds the lock as well: it takes a change to a locked setting only from
//! LocalSystem, an elevated administrator, or a process of the client that
//! was unlocked. A process is unlocked by an elevated process of the client
//! (Unlock with administrator rights) or by the unlock PIN, which the
//! service checks itself and never hands out.
//!
//! The rules here have no IPC of their own, so the tests reach them alone.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The options of the Security and Server pages, and those no page shows
/// that only an administrator sets (the command line, the MSI). Changing
/// one needs the rights of Unlock.
pub const LOCKED_OPTIONS: &[&str] = &[
    // Security: Permissions
    "access-mode",
    "enable-keyboard",
    "enable-remote-printer",
    "enable-clipboard",
    "enable-file-transfer",
    "enable-audio",
    "enable-camera",
    "enable-terminal",
    "enable-tunnel",
    "enable-remote-restart",
    "enable-record-session",
    "enable-block-input",
    "enable-privacy-mode",
    "privacy-mode-impl-key",
    "allow-remote-config-modification",
    "telemetry-activity-enabled",
    "telemetry-idle-enabled",
    // Security: Password
    "approve-mode",
    "verification-method",
    "temporary-password-length",
    "allow-numeric-one-time-password",
    // Security: 2FA, the Telegram bot, trusted devices
    "2fa",
    "bot",
    "enable-trusted-devices",
    // Security: Security
    "enable-lan-discovery",
    "direct-server",
    "direct-access-port",
    "whitelist",
    "ip-blacklist",
    "id-whitelist",
    "allow-auto-disconnect",
    "auto-disconnect-timeout",
    "keep-awake-during-incoming-sessions",
    "allow-only-conn-window-open",
    // Server: Connection
    "allow-websocket",
    "disable-udp",
    "allow-insecure-tls-fallback",
    // Advanced: Recording, where the service writes
    "allow-auto-record-incoming",
    "windows-service-video-save-directory",
    // On no page: what an administrator, the MSI or the server sets
    "allow-logon-screen-password",
    "allow-deep-link-password",
    "allow-deep-link-server-settings",
    "allow-hostname-as-id",
    "allow-https-21114",
    "use-raw-tcp-for-api",
    "ice-servers",
    "register-device",
    "terminal-persistent",
    "enable-perm-change-in-accept-window",
    "allow-scope-violation-close",
    "allow-scope-violation-alarm",
    "one-way-clipboard-redirection",
    "one-way-file-transfer",
    "nd-org-approval",
    "preset-address-book-name",
    "preset-address-book-tag",
    "preset-address-book-alias",
    "preset-address-book-password",
    "preset-address-book-note",
    "preset-device-username",
    "preset-device-name",
    "preset-device-group-name",
    "preset-note",
    "preset-user-name",
    "preset-strategy-name",
    // NeoDesk Headless installs updates by itself (updater/headless.rs)
    "allow-headless-auto-update",
    // The device audit file (device_audit.rs): a person can't switch it off
    "nd-audit-file",
    "nd-audit-file-names",
];

/// The options of the server the computer is on. The first setup is open
/// to everyone, and so is a change that keeps the computer on the server
/// it has (another port, a new key, a join to the same console): the rule
/// of the Server page and of `--join` (onboard/join_rights.rs). Moving the
/// computer to another server needs the rights of Unlock, and so does another
/// key or API address once an administrator allowed the server full rights
/// (server_rights.rs).
pub const SERVER_OPTIONS: &[&str] = &[
    "custom-rendezvous-server",
    "relay-server",
    "api-server",
    "key",
    "neodesk-console",
];

/// What of a locked option comes from everybody's profile on an install.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy, Debug)]
pub enum Narrowing {
    /// This value.
    Value(&'static str),
    /// A list with a valid address or network in it, unless an entry lets
    /// everybody in.
    AllowedAddresses,
    /// The same for IDs and patterns of them.
    AllowedIds,
    /// A list with an entry in it.
    BlockList,
}

/// The locked options with a value that only narrows who gets in or what a
/// session may do. An install takes that value from everybody's profile, as it
/// takes an open setting; any other value comes from an administrator's
/// ([`leave_locked`]). "auto-disconnect-timeout" goes with
/// "allow-auto-disconnect".
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub const NARROWING: &[(&str, Narrowing)] = &[
    ("access-mode", Narrowing::Value("view")),
    ("enable-keyboard", Narrowing::Value("N")),
    ("enable-remote-printer", Narrowing::Value("N")),
    ("enable-clipboard", Narrowing::Value("N")),
    ("enable-file-transfer", Narrowing::Value("N")),
    ("enable-audio", Narrowing::Value("N")),
    ("enable-camera", Narrowing::Value("N")),
    ("enable-terminal", Narrowing::Value("N")),
    ("enable-tunnel", Narrowing::Value("N")),
    ("enable-remote-restart", Narrowing::Value("N")),
    ("enable-block-input", Narrowing::Value("N")),
    ("enable-privacy-mode", Narrowing::Value("N")),
    ("enable-trusted-devices", Narrowing::Value("N")),
    ("enable-lan-discovery", Narrowing::Value("N")),
    ("approve-mode", Narrowing::Value("click")),
    ("verification-method", Narrowing::Value("use-permanent-password")),
    ("allow-numeric-one-time-password", Narrowing::Value("N")),
    ("direct-server", Narrowing::Value("N")),
    ("whitelist", Narrowing::AllowedAddresses),
    ("id-whitelist", Narrowing::AllowedIds),
    ("ip-blacklist", Narrowing::BlockList),
    (AUTO_DISCONNECT, Narrowing::Value("Y")),
    ("allow-only-conn-window-open", Narrowing::Value("Y")),
];

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
const AUTO_DISCONNECT: &str = "allow-auto-disconnect";
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
const AUTO_DISCONNECT_TIMEOUT: &str = "auto-disconnect-timeout";

/// Whether `value` is the one of the option `name` that only narrows.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn narrows(name: &str, value: &str) -> bool {
    use crate::server::{ip_lists, is_id_rule, is_id_rule_for_everybody};
    let entries: Vec<_> = value.split(',').map(str::trim).filter(|entry| !entry.is_empty()).collect();
    let allows_some = |is_rule: fn(&str) -> bool, for_everybody: fn(&str) -> bool| {
        entries.iter().any(|entry| is_rule(entry)) && !entries.iter().any(|entry| for_everybody(entry))
    };
    NARROWING.iter().any(|(option, narrowing)| {
        *option == name
            && match narrowing {
                Narrowing::Value(narrow) => value == *narrow,
                Narrowing::AllowedAddresses => allows_some(ip_lists::is_rule, ip_lists::is_for_everybody),
                Narrowing::AllowedIds => allows_some(is_id_rule, is_id_rule_for_everybody),
                Narrowing::BlockList => !entries.is_empty(),
            }
    })
}

/// Takes out of `options`, those of a person's profile, the locked ones, for a
/// service that has the options `own`. What only narrows stays in
/// ([`NARROWING`]). Whether something was taken out that the service has no
/// value for.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn leave_locked(options: &mut HashMap<String, String>, own: &HashMap<String, String>) -> bool {
    // The time counts only with the switch it belongs to
    let disconnects = !own.contains_key(AUTO_DISCONNECT)
        && options.get(AUTO_DISCONNECT).map_or(false, |value| narrows(AUTO_DISCONNECT, value));
    let mut left = false;
    options.retain(|name, value| {
        let comes = !LOCKED_OPTIONS.contains(&name.as_str())
            || narrows(name, value)
            || name == AUTO_DISCONNECT_TIMEOUT && disconnects;
        left |= !comes && !value.is_empty() && !own.contains_key(name);
        comes
    });
    left
}

/// What an install does with the proxy of a person's profile.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileProxy {
    /// There is none.
    Unset,
    /// It comes over. Its host and port.
    Comes(String),
    /// It stays behind.
    Stays,
}

/// What a new install does with `proxy`, from the profile of a person who is no
/// administrator, for a service that has the options `options` then. It comes
/// over when the API address in effect is https, or there is no server.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn profile_proxy(proxy: &str, options: &HashMap<String, String>) -> ProfileProxy {
    if proxy.trim().is_empty() {
        return ProfileProxy::Unset;
    }
    match proxy_host_and_port(proxy) {
        Some(place) if api_takes_proxy(options) => ProfileProxy::Comes(place),
        _ => ProfileProxy::Stays,
    }
}

/// Whether the API address in effect with `options` is https, or there is no
/// server at all. The address is the one the app uses ([`crate::get_api_server`]).
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn api_takes_proxy(options: &HashMap<String, String>) -> bool {
    use hbb_common::config::{DEFAULT_SETTINGS, OVERWRITE_SETTINGS};
    // As Config::get_option reads them
    let get = |name: &str| {
        let fixed = OVERWRITE_SETTINGS.read().unwrap().get(name).cloned();
        fixed
            .or_else(|| options.get(name).cloned())
            .or_else(|| DEFAULT_SETTINGS.read().unwrap().get(name).cloned())
            .unwrap_or_default()
    };
    let (api, id_server) = (get("api-server"), get("custom-rendezvous-server"));
    if api.is_empty() && crate::get_custom_rendezvous_server(id_server.clone()).is_empty() {
        return true;
    }
    url::Url::parse(&crate::get_api_server(api, id_server))
        .is_ok_and(|address| address.scheme() == "https" && address.has_host())
}

/// The host and the port of a proxy as the settings hold it: a URL, or
/// `host:port` for SOCKS5. None for one that can't be read so.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn proxy_host_and_port(proxy: &str) -> Option<String> {
    let proxy = proxy.trim();
    let url = if proxy.contains("://") { proxy.to_owned() } else { format!("socks5://{proxy}") };
    let url = url::Url::parse(&url).ok()?;
    let port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        "socks5" => 1080,
        _ => return None,
    };
    let host = url.host_str().filter(|host| !host.is_empty())?;
    // Nothing but the user and the password has an @ before the host
    let rest = &url[url::Position::BeforePath..];
    (!rest.contains('@')).then(|| format!("{host}:{}", url.port().unwrap_or(port)))
}

/// The names of [`crate::ipc::Data::Config`] writes that change a locked
/// setting: Change ID, the permanent password and its salt, the unlock PIN
/// and 2FA.
pub const LOCKED_CONFIG: &[&str] = &["id", "permanent-password", "salt", "unlock-pin", "2fa"];

pub fn is_locked_config(name: &str) -> bool {
    LOCKED_CONFIG.contains(&name)
}

/// Puts the locked options in `sent` back as the service has them in
/// `current`, for a process that may not change them, and answers the ones
/// it put back. The server options stay as sent where the change keeps the
/// computer on its server ([`server_change_is_open`]). How the server came stays
/// with its key ([`crate::server_rights::keep_way`]).
pub fn keep_locked_options(
    sent: &mut HashMap<String, String>,
    current: &HashMap<String, String>,
) -> Vec<String> {
    let mut kept = Vec::new();
    let mut keep = |key: &str, sent: &mut HashMap<String, String>| {
        if sent.get(key) == current.get(key) {
            return;
        }
        match current.get(key) {
            Some(value) => {
                sent.insert(key.to_owned(), value.clone());
            }
            None => {
                sent.remove(key);
            }
        }
        kept.push(key.to_owned());
    };
    for key in LOCKED_OPTIONS {
        keep(key, sent);
    }
    if !server_change_is_open(sent, current) {
        for key in SERVER_OPTIONS {
            keep(key, sent);
        }
    }
    crate::server_rights::keep_way(sent, current);
    kept
}

/// The servers stay as they are in `current`, whatever `sent` says.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub fn keep_servers(sent: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    for key in SERVER_OPTIONS {
        match current.get(*key) {
            Some(value) => sent.insert((*key).to_owned(), value.clone()),
            None => sent.remove(*key),
        };
    }
}

/// Whether the server options in `sent` keep the computer on the server it
/// has in `current`: it has none yet (the first setup), or the ID server
/// stays on the same host and the relay and API servers, where set, are on
/// that host as well. A server that is allowed full rights keeps its key and
/// API address too.
pub fn server_change_is_open(
    sent: &HashMap<String, String>,
    current: &HashMap<String, String>,
) -> bool {
    let get = |options: &HashMap<String, String>, key: &str| {
        options
            .get(key)
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    let current_server = get(current, "custom-rendezvous-server");
    if current_server.is_empty() {
        return true;
    }
    let host = host_of(&current_server);
    if host_of(&get(sent, "custom-rendezvous-server")) != host || !crate::server_rights::keeps_allowed(sent, current) {
        return false;
    }
    ["relay-server", "api-server"].iter().all(|key| {
        let value = get(sent, key);
        value.is_empty() || value == get(current, key) || host_of(&value) == host
    })
}

/// The host of a server address, as the Server page and `--join` compare
/// them; empty for an empty address.
fn host_of(address: &str) -> String {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return crate::onboard::join_rights::server_host(address);
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return address.trim().to_lowercase();
}

/// Wrong PINs in a row before the service takes no PIN for a while.
const PIN_TRIES: u32 = 5;
/// How long the service takes no PIN after [`PIN_TRIES`] wrong ones.
const PIN_PAUSE: Duration = Duration::from_secs(30);

/// The service's check of the unlock PIN, which slows down guessing: after
/// five wrong PINs in a row it takes none for 30 seconds.
#[derive(Default)]
pub struct PinCheck {
    wrong: u32,
    paused_until: Option<Instant>,
}

impl PinCheck {
    /// Whether `given` is the unlock PIN `pin` (empty when none is set).
    pub fn check(&mut self, pin: &str, given: &str, now: Instant) -> bool {
        if self.paused_until.map_or(false, |until| now < until) {
            return false;
        }
        self.paused_until = None;
        let given = given.trim();
        if !pin.is_empty() && !given.is_empty() && same(pin, given) {
            self.wrong = 0;
            return true;
        }
        self.wrong += 1;
        if self.wrong >= PIN_TRIES {
            self.wrong = 0;
            self.paused_until = Some(now + PIN_PAUSE);
        }
        false
    }
}

/// Compares in a time that does not depend on where the two differ.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as usize;
    }
    diff == 0
}

/// The processes of the client that were unlocked, each with a handle `H`
/// that tells whether it still runs. On Windows the handle is the process
/// itself, which also keeps its ID from going to another process while the
/// service holds it; elsewhere it knows when the process started.
pub struct Unlocked<H> {
    processes: Vec<(u32, H)>,
}

impl<H> Default for Unlocked<H> {
    fn default() -> Self {
        Self {
            processes: Vec::new(),
        }
    }
}

impl<H> Unlocked<H> {
    pub fn add(&mut self, pid: u32, process: H) {
        // An entry with this ID may be of a process that ended
        self.processes.retain(|(id, _)| *id != pid);
        self.processes.push((pid, process));
    }

    /// Whether the process `pid` was unlocked and still runs. Forgets the
    /// processes that ended.
    pub fn holds(&mut self, pid: u32, runs: impl Fn(&H) -> bool) -> bool {
        self.processes.retain(|(_, process)| runs(process));
        self.processes.iter().any(|(id, _)| *id == pid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_servers_of_an_isolated_computer_stay() {
        let options = |list: &[(&str, &str)]| -> HashMap<String, String> {
            list.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
        };
        let current = options(&[("custom-rendezvous-server", "desk.example"), ("theme", "dark")]);
        let mut sent = options(&[("relay-server", "elsewhere.example"), ("custom-rendezvous-server", "x"), ("theme", "light")]);
        keep_servers(&mut sent, &current);
        assert_eq!(sent, options(&[("custom-rendezvous-server", "desk.example"), ("theme", "light")]));
    }

    /// Each option of the table comes with the value that narrows and stays
    /// behind with the one that opens.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn what_only_narrows_comes_from_everybody() {
        let cases = [
            ("access-mode", "view", "full"),
            ("enable-keyboard", "N", "Y"),
            ("enable-remote-printer", "N", "Y"),
            ("enable-clipboard", "N", "Y"),
            ("enable-file-transfer", "N", "Y"),
            ("enable-audio", "N", "Y"),
            ("enable-camera", "N", "Y"),
            ("enable-terminal", "N", "Y"),
            ("enable-tunnel", "N", "Y"),
            ("enable-remote-restart", "N", "Y"),
            ("enable-block-input", "N", "Y"),
            ("enable-privacy-mode", "N", "Y"),
            ("enable-trusted-devices", "N", "Y"),
            ("enable-lan-discovery", "N", "Y"),
            ("approve-mode", "click", "password"),
            ("verification-method", "use-permanent-password", "use-both-passwords"),
            ("allow-numeric-one-time-password", "N", "Y"),
            ("direct-server", "N", "Y"),
            ("whitelist", "10.0.0.0/8, 192.0.2.7", "10.0.0.0/8, 0.0.0.0"),
            ("id-whitelist", "123456789,9*", "123456789, *"),
            ("ip-blacklist", "192.0.2.7", " , "),
            ("allow-auto-disconnect", "Y", "N"),
            ("allow-only-conn-window-open", "Y", "N"),
        ];
        assert!(NARROWING.iter().map(|(name, _)| *name).eq(cases.iter().map(|(name, ..)| *name)));
        for (name, narrow, open) in cases {
            assert!(LOCKED_OPTIONS.contains(&name), "{name}");
            for (value, comes) in [(narrow, true), (open, false)] {
                let mut sent = options(&[(name, value), ("theme", "dark")]);
                assert_eq!(leave_locked(&mut sent, &HashMap::new()), !comes, "{name} = {value}: the notice");
                assert_eq!(sent.get(name).map(String::as_str), comes.then_some(value), "{name} = {value}");
                assert!(sent.contains_key("theme"));
            }
        }
        for (name, value) in [("enable-record-session", "N"), ("bot", "b")] {
            let mut sent = options(&[(name, value)]);
            assert!(leave_locked(&mut sent, &HashMap::new()) && sent.is_empty(), "{name} = {value}");
        }
    }

    /// A list of who may connect comes with a valid entry in it. One without,
    /// or with an entry for everybody, stays behind, and the notice says so.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_list_of_who_may_connect_comes_only_when_it_lets_some_in() {
        for (name, comes, lists) in [
            ("whitelist", true, ["192.0.2.7", "2001:db8::/32", "192.0.2.7-9, nonsense, 10.0.0.0/8"]),
            ("whitelist", false, ["nonsense", "192.0.2.300, 10.0.0.0/33", "desk.example.com,192.0.2.7-9"]),
            ("whitelist", false, ["0.0.0.0/0", "10.0.0.1, 10.0.0.0/0", "10.0.0.1, ::/0"]),
            ("whitelist", false, ["::ffff:0.0.0.0/96", " , ", ","]),
            ("id-whitelist", true, ["123456789", "anna-pc*", "12345????@desk.example.com, !"]),
            ("id-whitelist", false, ["!", "12/34, a b", "--install,@desk.example.com"]),
            ("id-whitelist", false, ["**", "123456789, ?*", "*@desk.example.com"]),
        ] {
            for list in lists {
                let mut sent = options(&[(name, list)]);
                assert_eq!(leave_locked(&mut sent, &HashMap::new()), !comes, "{name} = {list}: the notice");
                assert_eq!(sent.contains_key(name), comes, "{name} = {list}");
            }
        }
    }

    /// The proxy comes with an https API address in effect, or without a server.
    /// An address that is made from the ID server is http.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_proxy_comes_with_an_https_api_or_no_server() {
        let comes = ProfileProxy::Comes("192.0.2.7:1080".to_owned());
        for (api, id_server, takes) in [
            ("https://desk.example.com", "desk.example.com", true),
            ("HTTPS://desk.example.com:21114/", "", true),
            ("http://desk.example.com", "desk.example.com", false),
            ("http://desk.example.com:443", "", false),
            ("desk.example.com", "", false),
            ("https://", "desk.example.com", false),
            ("httpsx://desk.example.com", "", false),
            (" ", "", false),
            ("", "desk.example.com", false),
            ("", "desk.example.com:443", false),
            ("", "https://desk.example.com", false),
            ("", "", true),
        ] {
            let options = options(&[("api-server", api), ("custom-rendezvous-server", id_server)]);
            let expected = if takes { &comes } else { &ProfileProxy::Stays };
            assert_eq!(&profile_proxy("192.0.2.7:1080", &options), expected, "{api:?}, {id_server:?}");
        }
        assert_eq!(profile_proxy("192.0.2.7:1080", &HashMap::new()), comes);
        assert_eq!(profile_proxy(" ", &HashMap::new()), ProfileProxy::Unset);
    }

    /// Host and port, and nothing of the user and the password.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_proxy_is_named_by_its_host_and_port() {
        for (proxy, place) in [
            ("192.0.2.7:1080", "192.0.2.7:1080"),
            ("proxy.example.com", "proxy.example.com:1080"),
            ("proxy.example.com:3128", "proxy.example.com:3128"),
            ("anna:hidden@proxy.example.com:3128", "proxy.example.com:3128"),
            ("socks5://anna:hidden@192.0.2.7", "192.0.2.7:1080"),
            ("http://anna:hidden@proxy.example.com/hidden?hidden", "proxy.example.com:80"),
            ("https://anna:hid@den@proxy.example.com:443", "proxy.example.com:443"),
            ("socks5://[2001:db8::1]:1080", "[2001:db8::1]:1080"),
        ] {
            assert_eq!(profile_proxy(proxy, &HashMap::new()), ProfileProxy::Comes(place.to_owned()), "{proxy}");
        }
        for proxy in ["socks5://anna:12/hidden@proxy.example.com", "anna:12#hidden@proxy.example.com", "ftp://proxy.example.com", "socks5://", "a b"] {
            assert_eq!(profile_proxy(proxy, &HashMap::new()), ProfileProxy::Stays, "{proxy}");
        }
    }

    /// Accepting any certificate is a locked setting, whatever its value.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_insecure_tls_fallback_stays_behind() {
        for value in ["Y", "N"] {
            let mut sent = options(&[("allow-insecure-tls-fallback", value), ("api-server", "https://desk.example.com")]);
            assert!(leave_locked(&mut sent, &HashMap::new()), "{value}: the notice");
            assert_eq!(sent, options(&[("api-server", "https://desk.example.com")]), "{value}");
        }
    }

    /// The time of the automatic disconnect comes with the switch, unless the
    /// service has its own.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_time_goes_with_the_automatic_disconnect() {
        let on = options(&[("allow-auto-disconnect", "Y")]);
        for (switch, own, comes) in [("Y", HashMap::new(), true), ("N", HashMap::new(), false), ("Y", on, false)] {
            let mut sent = options(&[("allow-auto-disconnect", switch), ("auto-disconnect-timeout", "600")]);
            leave_locked(&mut sent, &own);
            assert_eq!(sent.contains_key("auto-disconnect-timeout"), comes, "{switch}, {own:?}");
        }
    }

    #[test]
    fn a_person_cannot_switch_the_device_audit_file_off() {
        let current = options(&[("nd-audit-file", "Y"), ("nd-audit-file-names", "Y")]);
        let mut sent = options(&[("nd-audit-file", "N")]);
        let kept = keep_locked_options(&mut sent, &current);
        assert_eq!(sent.get("nd-audit-file").map(String::as_str), Some("Y"));
        assert_eq!(sent.get("nd-audit-file-names").map(String::as_str), Some("Y"));
        assert_eq!(kept.len(), 2, "{kept:?}");
    }

    /// The update channel is a plain setting, not under Unlock: a person
    /// without administrator rights steers it, so keep_locked_options leaves
    /// it as sent. (An unallowed server is held back in sync.rs instead.)
    #[test]
    fn a_person_can_change_the_update_channel() {
        let current = options(&[("update-channel", "stable")]);
        let mut sent = options(&[("update-channel", "beta")]);
        let kept = keep_locked_options(&mut sent, &current);
        assert_eq!(sent.get("update-channel").map(String::as_str), Some("beta"));
        assert!(kept.is_empty(), "{kept:?}");
    }

    #[test]
    fn a_locked_option_keeps_the_services_value() {
        let current = options(&[
            ("enable-keyboard", "N"),
            ("approve-mode", "click"),
            ("theme", "dark"),
        ]);
        let mut sent = options(&[
            ("enable-keyboard", "Y"),
            ("windows-service-video-save-directory", "D:\\other"),
            ("whitelist", "0.0.0.0/0"),
            ("theme", "light"),
            ("enable-check-update", "N"),
        ]);
        let kept = keep_locked_options(&mut sent, &current);
        assert_eq!(sent.get("enable-keyboard").map(String::as_str), Some("N"));
        assert_eq!(sent.get("approve-mode").map(String::as_str), Some("click"));
        assert_eq!(sent.get("whitelist"), None, "a new allow list was taken");
        // What the other pages change goes through
        assert_eq!(sent.get("theme").map(String::as_str), Some("light"));
        assert_eq!(
            sent.get("enable-check-update").map(String::as_str),
            Some("N")
        );
        for key in ["enable-keyboard", "approve-mode", "whitelist", "windows-service-video-save-directory"] {
            assert!(kept.contains(&key.to_owned()), "{key} not named: {kept:?}");
        }
        assert_eq!(kept.len(), 4, "{kept:?}");
    }

    #[test]
    fn options_sent_as_they_are_change_nothing() {
        let current = options(&[
            ("enable-keyboard", "N"),
            ("custom-rendezvous-server", "a.example"),
        ]);
        let mut sent = current.clone();
        assert!(keep_locked_options(&mut sent, &current).is_empty());
        assert_eq!(sent, current);
    }

    #[test]
    fn another_server_stays_locked() {
        let current = options(&[
            ("custom-rendezvous-server", "desk.example.com"),
            ("relay-server", "desk.example.com"),
            ("api-server", "https://desk.example.com"),
            ("key", "K"),
        ]);
        let mut sent = current.clone();
        sent.insert("custom-rendezvous-server".into(), "evil.example".into());
        sent.insert("key".into(), "E".into());
        let kept = keep_locked_options(&mut sent, &current);
        assert_eq!(sent, current, "the server moved: {kept:?}");

        // Only the relay or the API server on another host is a move too
        for key in ["relay-server", "api-server"] {
            let mut sent = current.clone();
            sent.insert(key.into(), "https://evil.example:21117".into());
            keep_locked_options(&mut sent, &current);
            assert_eq!(sent, current, "{key} moved");
        }

        // So is taking the server away
        let mut sent = current.clone();
        sent.remove("custom-rendezvous-server");
        keep_locked_options(&mut sent, &current);
        assert_eq!(sent, current);
    }

    #[test]
    fn the_first_setup_and_the_same_server_stay_open() {
        // No server yet: the first setup, step by step as the dialog sets it
        let mut current = HashMap::new();
        for (key, value) in [
            ("custom-rendezvous-server", "desk.example.com"),
            ("relay-server", "desk.example.com"),
            ("api-server", "https://desk.example.com:3375"),
            ("key", "K"),
        ] {
            let mut sent = current.clone();
            sent.insert(key.to_owned(), value.to_owned());
            assert!(keep_locked_options(&mut sent, &current).is_empty(), "{key}");
            current = sent;
        }
        // The same server on another port, with a new key and console
        let mut sent = current.clone();
        sent.insert(
            "custom-rendezvous-server".into(),
            "DESK.example.com:21116".into(),
        );
        sent.insert("api-server".into(), "https://desk.example.com".into());
        sent.insert("key".into(), "K2".into());
        sent.insert(
            "neodesk-console".into(),
            "https://console.example.com".into(),
        );
        let wanted = sent.clone();
        assert!(keep_locked_options(&mut sent, &current).is_empty());
        assert_eq!(sent, wanted);
    }

    /// Without an administrator nobody takes from an allowed server what it
    /// may do here: its key and API address stay, and with them its rules.
    #[test]
    fn an_allowed_server_keeps_its_key_and_api_address() {
        use crate::server_rights::OVER_HTTP;
        let mut current = options(&[
            ("custom-rendezvous-server", "desk.example.com"),
            ("api-server", "https://desk.example.com"),
            ("key", "K"),
            (crate::server_rights::OPTION, "K"),
        ]);
        for (key, value) in [
            ("key", "K2"),
            ("api-server", "http://desk.example.com"),
            ("api-server", "https://desk.example.com:8443"),
        ] {
            let mut sent = current.clone();
            sent.insert(key.into(), value.into());
            sent.insert(OVER_HTTP.into(), "K2".into());
            keep_locked_options(&mut sent, &current);
            assert_eq!(sent, current, "{key} {value}");
        }
        // The same address, and what isn't part of it, stays open
        let mut sent = current.clone();
        sent.insert("api-server".into(), "https://desk.example.com/".into());
        sent.insert("relay-server".into(), "desk.example.com:21117".into());
        assert!(keep_locked_options(&mut sent, &current).is_empty());
        // And all of it until the server is allowed
        current.insert(crate::server_rights::OPTION.into(), "none".into());
        let mut sent = current.clone();
        sent.insert("key".into(), "K2".into());
        sent.insert(OVER_HTTP.into(), "K2".into());
        assert!(keep_locked_options(&mut sent, &current).is_empty());
        assert_eq!(sent[OVER_HTTP], "K2");
        // How the server came stays with its key, and a new address may add the note
        const SAME: &str = "https://desk.example.com";
        const NEW: &str = "http://desk.example.com:21121";
        for (had, note, api, then) in [
            ("K", "", SAME, "K"),
            ("K", "K2", SAME, "K"),
            ("K", "", NEW, "K"),
            ("", "K", SAME, ""),
            ("", "K", NEW, "K"),
            ("K2", "K", NEW, "K"),
        ] {
            current.insert(OVER_HTTP.into(), had.into());
            let mut sent = current.clone();
            sent.insert(OVER_HTTP.into(), note.into());
            sent.insert("api-server".into(), api.into());
            assert!(keep_locked_options(&mut sent, &current).is_empty());
            assert_eq!(sent[OVER_HTTP], then, "{had:?} {note:?} {api}");
        }
    }

    #[test]
    fn the_locked_config_writes() {
        for name in ["id", "permanent-password", "salt", "unlock-pin", "2fa"] {
            assert!(is_locked_config(name), "{name}");
        }
        for name in [
            "temporary-password",
            "voice-call-input",
            "neodesk-joined-device-token",
        ] {
            assert!(!is_locked_config(name), "{name}");
        }
    }

    #[test]
    fn the_pin_check_slows_down_guessing() {
        let now = Instant::now();
        let mut check = PinCheck::default();
        assert!(check.check("4321", "4321", now));
        assert!(check.check("4321", " 4321 ", now), "pasted blanks");
        assert!(!check.check("4321", "432", now));
        assert!(!check.check("4321", "43210", now));
        assert!(!check.check("", "", now), "no PIN set");
        assert!(!check.check("4321", "0000", now));
        // The fifth wrong PIN in a row pauses the check, for the right one too
        assert!(!check.check("4321", "1111", now));
        assert!(!check.check("4321", "4321", now));
        assert!(!check.check("4321", "4321", now + Duration::from_secs(29)));
        assert!(check.check("4321", "4321", now + Duration::from_secs(31)));
    }

    #[test]
    fn an_unlocked_process_stays_unlocked_while_it_runs() {
        let mut unlocked = Unlocked::default();
        unlocked.add(10, true);
        unlocked.add(11, false);
        assert!(unlocked.holds(10, |runs| *runs));
        assert!(!unlocked.holds(11, |runs| *runs), "a process that ended");
        assert!(
            !unlocked.holds(12, |runs| *runs),
            "a process never unlocked"
        );
        assert!(!unlocked.holds(10, |_| false), "the process ended");
    }
}
