//! Whether the server of this computer may use the full rights its service
//! has here.
//!
//! The service runs as LocalSystem or root, and takes tasks from the
//! computer's server. Who sets the first server needs no rights, so people
//! can set up NeoDesk in the app. Such a server gets the screen, the
//! keyboard and the mouse, and learns how the computer is doing. Tasks, files
//! and the device password, whoever a task runs as, it gets once an
//! administrator allowed it: by setting the server (the command line, an
//! installer, a window with administrator rights, a yes to the question of
//! companion_move.rs), or afterwards with `--allow-server` or the button on
//! the Server page. The unlock PIN and an unlocked page don't count, as those
//! run as the person. Nor does another change of an administrator: whoever
//! sets the server says so ([`SET_KEY`]). A join or a pairing whose answer
//! came over plain HTTP sets the server and says nothing about it
//! ([`say_set`]).
//!
//! The service keeps the public key of the server that was allowed in
//! [`OPTION`], which no other process can write (`keep`, as for
//! kx_minimum.rs). Another server has another key, so the question is open
//! again after a move. A new address of the same server changes nothing.
//!
//! The server of a computer from before this version counts as allowed
//! ([`settle`]): nobody can tell any more who set it.
//!
//! A copy that isn't installed, or a Mac's app without its background
//! service, has no service that keeps an administrator's word. There only a
//! server the build fixes is allowed: the person allows each session, or sets
//! a password of their own.

use crate::server_rights_audit::{reported, set_in, withdrawn, By, Way};
use hbb_common::{
    config::{
        self,
        keys::{OPTION_API_SERVER, OPTION_CUSTOM_RENDEZVOUS_SERVER, OPTION_KEY},
        Config, LocalConfig,
    },
    log, tokio,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The option that holds the server preset last taken from Desktop's
/// install-time file (onboard/companion.rs).
pub const PRESET_TAKEN: &str = "nd-install-preset";

/// The service option that holds the key of the server an administrator
/// allowed, or [`OPEN`].
pub const OPTION: &str = "nd-allowed-server";

/// The number of the install by a setup file's invite whose word the service
/// has taken back ([`start_anew`]).
pub const INVITED_TAKEN: &str = "nd-invited-install";

/// An install left this in the settings of a service that has never started
/// ([`NEW_BY_PACKAGE`], [`NEW_WITH_PROFILE`]), until its first start.
pub const NEW_SERVICE: &str = "nd-new-service";

/// A new install of a Linux package.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const NEW_BY_PACKAGE: &str = "package";

/// An install that took over a person's profile (settings_import.rs).
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub const NEW_WITH_PROFILE: &str = "profile";

/// No server is allowed. Not the same as an empty option, which says that
/// this version hasn't looked yet.
pub const OPEN: &str = "none";

/// Goes along with options an administrator sends when they set the server,
/// with its key, or [`OPEN`] when the server that was allowed goes with it. It
/// is taken out again and never stored.
pub const SET_KEY: &str = "nd-set-server-key";

/// Goes along with [`SET_KEY`] and says who sets the server, and how
/// (server_rights_audit.rs, `By`). It is never stored either.
pub const SET_BY: &str = "nd-set-server-by";

/// How much of a host's name the question shows.
const SHOWN_NAME: usize = 60;

/// Whether the server may use the service's full rights.
pub fn granted() -> bool {
    granted_by(|name| Config::get_option(name))
}

/// [`granted`] by the service's `options`, as the window has them.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn granted_in(options: &HashMap<String, String>) -> bool {
    granted_by(|name| options.get(name).cloned().unwrap_or_default())
}

fn granted_by(option: impl Fn(&str) -> String) -> bool {
    #[cfg(test)]
    if let Some(granted) = TEST_GRANTED.with(|cell| cell.get()) {
        return granted;
    }
    fixed_by_install() || noted_by(option)
}

/// Whether `options` (the root service's own, read over its channel) allow the
/// server by the administrator's note alone. It does not read this process's
/// own fixed server, which `--leave-server` must not consult: that process
/// loaded the install-time file it has just removed, so its
/// [`fixed_by_install`] would still say yes (onboard/mod.rs). The service's
/// own answer, after it has started again without a file, is the true one.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn allowed_by_options(options: &HashMap<String, String>) -> bool {
    let get = |name: &str| options.get(name).map(String::as_str).unwrap_or("");
    is_granted(get(OPTION), get(OPTION_KEY))
}

/// Whether the note of an administrator's word allows the server: only where
/// a service keeps it.
fn noted_by(option: impl Fn(&str) -> String) -> bool {
    is_granted(&option(OPTION), &option(OPTION_KEY)) && installed()
}

/// Whether NeoDesk Headless takes no shell and no files session now. The word
/// of its server opens them, or the device password from it, and they have the
/// rights of whichever account it names.
pub fn closes_headless() -> bool {
    crate::headless::ENABLED && withheld()
}

/// The answer to such a session.
pub const HEADLESS_CLOSED: &str = "This computer's server is not allowed to manage it yet. An administrator has to run neodesk --allow-server there.";

/// Whether the server may not use this process's rights, the service's or the
/// signed-in person's. What it does on the server's word is then the list for
/// the sign-in screen (telemetry.rs).
pub fn withheld() -> bool {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return false;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return !granted();
}

/// What a task hears then.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn why_withheld() -> &'static str {
    if installed() {
        HEADLESS_CLOSED
    } else {
        NOT_INSTALLED
    }
}

/// [`why_withheld`] where no service keeps an administrator's word.
const NOT_INSTALLED: &str = "NeoDesk's service isn't installed on this computer, so the server can't run tasks there. Install it first.";

/// Whether this process doesn't know yet whether the server is allowed: the
/// service writes its note at its start ([`settle_before_ipc`]), and the server
/// process of a signed-in person gets it with the settings. Work that comes
/// before gets no answer, so the server sends it again.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn undecided() -> bool {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return false;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return Config::get_option(OPTION).trim().is_empty() && !granted() && installed();
}

fn is_granted(allowed: &str, key: &str) -> bool {
    let key = key.trim();
    !key.is_empty() && allowed.trim() == key
}

/// Whether the build or its installer fixed the server: compiled in, or in
/// the install-time file, which only an administrator can write.
pub(crate) fn fixed_by_install() -> bool {
    #[cfg(test)]
    if TEST_FIXED.with(|cell| cell.get()) {
        return true;
    }
    config::OVERWRITE_SETTINGS
        .read()
        .unwrap()
        .get(OPTION_KEY)
        .map_or(false, |key| !key.trim().is_empty())
}

#[cfg(test)]
thread_local! {
    static TEST_GRANTED: std::cell::Cell<Option<bool>> = std::cell::Cell::new(None);
    static TEST_INSTALLED: std::cell::Cell<Option<bool>> = std::cell::Cell::new(None);
    static TEST_FIXED: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Has the installer fix the server for this thread's tests, until the guard
/// drops.
#[cfg(test)]
pub fn test_fixed() -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_FIXED.with(|cell| cell.set(false));
        }
    }
    TEST_FIXED.with(|cell| cell.set(true));
    Reset
}

/// Sets for this thread's tests whether NeoDesk is installed, until the guard
/// drops.
#[cfg(test)]
pub fn test_installed(installed: bool) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_INSTALLED.with(|cell| cell.set(None));
        }
    }
    TEST_INSTALLED.with(|cell| cell.set(Some(installed)));
    Reset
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

/// Whether the server leaves the settings that only an administrator changes
/// (settings_lock.rs) as they are: until it is allowed.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn leaves_locked_settings() -> bool {
    !granted()
}

/// Whether the service is there that keeps an administrator's word.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn installed() -> bool {
    #[cfg(test)]
    if let Some(installed) = TEST_INSTALLED.with(|cell| cell.get()) {
        return installed;
    }
    crate::headless::ENABLED || crate::core_main::has_service()
}

/// A phone's app always is.
#[cfg(any(target_os = "android", target_os = "ios"))]
fn installed() -> bool {
    true
}

/// Before the process that keeps the settings takes any from others over the
/// IPC channel `postfix`: a server somebody sets from then on isn't one from
/// before.
pub fn settle_before_ipc(postfix: &str) {
    let keeps_settings = postfix.is_empty() || postfix == crate::POSTFIX_SERVICE;
    #[cfg(all(test, not(windows)))]
    let keeps_settings = keeps_settings || postfix == crate::ipc::TEST_LOCKED_POSTFIX;
    if keeps_settings {
        forget_set();
    }
    // The server process of an installed Linux or macOS client has a copy of
    // the root service's settings. Without that service it looks itself
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if postfix.is_empty() && !crate::headless::ENABLED && installed() {
        return;
    }
    if keeps_settings {
        settle();
    }
}

/// What sets a server ([`SET_KEY`], [`SET_BY`]) only goes along with options.
/// Settings that come as a whole file can have it, and there it says nothing.
fn forget_set() {
    for name in [SET_KEY, SET_BY] {
        if !Config::get_option(name).is_empty() {
            Config::set_option(name.to_owned(), String::new());
        }
    }
}

/// Runs before a person's join or a command that finds no service stores a
/// server, so that [`settle`] sees the one that was set until then.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn settle_before_join() {
    settle();
}

/// A setup file's invite installed the Companion here: no server is allowed
/// yet, also when the settings are still there of an app that was removed, with
/// the word it had. What the server had set with that word goes back to the
/// computer's own values. Once for each such install.
fn start_anew() {
    let Some(number) = crate::onboard::companion::invited() else {
        return;
    };
    if Config::get_option(INVITED_TAKEN) != number {
        withdraw_by(Way::Installer);
        Config::set_option(INVITED_TAKEN.to_owned(), number);
        crate::hbbs_http::sync::handle_no_strategy();
    }
}

/// The first time this version runs, the server that is set counts as allowed.
/// Nobody decides that, so the server isn't told, except of what an install
/// decided before the first start of all (server_rights_audit.rs, `first_start`).
fn settle() {
    let note = || {
        if Config::get_option(OPTION).is_empty() {
            Config::set_option(OPTION.to_owned(), settled(&Config::get_option(OPTION_KEY)));
        }
    };
    #[cfg(any(target_os = "android", target_os = "ios"))]
    note();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        start_anew();
        crate::server_rights_audit::enrolled();
        crate::server_rights_audit::first_start(note);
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
/// `taken`: it had settings to take over.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn note_import(by_administrator: bool, taken: bool) {
    forget_set();
    // A profile can't say that the service is new
    Config::set_option(NEW_SERVICE.to_owned(), String::new());
    let key = Config::get_option(OPTION_KEY);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let by_administrator = by_administrator && crate::onboard::companion::invited().is_none();
    let allowed = import_allows(by_administrator, &Config::get_option(OPTION), &key);
    let note = settled(if allowed { key.as_str() } else { "" });
    crate::server_rights_audit::installed(taken, || Config::set_option(OPTION.to_owned(), note));
}

/// Whether the server with `key` counts as allowed once an install took over a
/// profile that has `noted` about it in [`OPTION`]: on an administrator's
/// profile, unless it only joined the server by an invite. A profile from
/// before this version has no note.
#[cfg_attr(not(any(windows, target_os = "linux", target_os = "macos")), allow(dead_code))]
pub fn import_allows(by_administrator: bool, noted: &str, key: &str) -> bool {
    by_administrator && (noted.trim().is_empty() || is_granted(noted, key))
}

/// The option with the key of the server that was last joined or paired with over
/// plain HTTP. It is kept with the server's other settings, so the window and an
/// administrator's command read the same, whichever of them joined.
pub const OVER_HTTP: &str = "nd-server-over-http";

/// The option a join or a pairing sets beside the server's: how its `key` came.
pub fn way(key: &str, https: bool) -> (&'static str, String) {
    (OVER_HTTP, if https { String::new() } else { key.trim().to_owned() })
}

/// Whether the server with `key` was joined over plain HTTP: whoever installs
/// the Companion for it is asked.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn came_over_http(key: &str) -> bool {
    over_http_in(&Config::get_options(), key)
}

/// [`came_over_http`] by the `options` of what keeps the settings.
fn over_http_in(options: &HashMap<String, String>, key: &str) -> bool {
    !key.trim().is_empty() && options.get(OVER_HTTP).is_some_and(|noted| noted == key.trim())
}

/// Puts the note of how the server came ([`OVER_HTTP`]) back in `sent` as the
/// service has it in `current`, for a process that may not change locked options, as
/// long as the server's key stays. It may add the note along with a new address.
pub fn keep_way(sent: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    let get = |options: &HashMap<String, String>, name: &str| options.get(name).map_or("", |v| v.trim()).to_owned();
    let same = |name: &str| get(sent, name) == get(current, name);
    let moved = !crate::settings_lock::SERVER_OPTIONS.iter().all(|name| same(name));
    let adds = moved && over_http_in(sent, &get(current, OPTION_KEY));
    if !same(OPTION_KEY) || adds {
        return;
    }
    match current.get(OVER_HTTP) {
        Some(noted) => sent.insert(OVER_HTTP.to_owned(), noted.clone()),
        None => sent.remove(OVER_HTTP),
    };
}

/// Whether the service's settings, read from its file, allow the server in them:
/// the note names its key, or there is none yet, as [`settle`] takes it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn allowed_by_note() -> bool {
    #[cfg(windows)]
    if crate::onboard::update_file::has_others_settings() {
        return false;
    }
    import_allows(true, &Config::get_option(OPTION), &Config::get_option(OPTION_KEY))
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
        Self::named(&id_server, &api, &get(OPTION_KEY))
    }

    /// The server with these addresses and this key, None when one is missing.
    pub fn named(id_server: &str, api: &str, key: &str) -> Option<Self> {
        let [key, id_server, api] = [key, id_server, api].map(|value| value.trim().to_owned());
        (!key.is_empty() && !id_server.is_empty()).then_some(Self { key, id_server, api })
    }

    /// The hosts the app really connects to, in ASCII: the API server's, and
    /// the ID server's when it is another one, as requests to the API go
    /// through it too. None when one of the addresses reads as another one, or
    /// the key is none.
    pub fn hosts(&self) -> Option<String> {
        if !is_key(&self.key) {
            return None;
        }
        let (id_server, api) = self.addresses()?;
        let open = match api.scheme() {
            "http" | "ws" => "http://",
            _ => "",
        };
        Some(if api.host_str() == id_server.host_str() {
            format!("{open}{}", with_port(&api))
        } else {
            format!("{}, {open}{}", with_port(&id_server), with_port(&api))
        })
    }

    /// The addresses of the ID server and of the API server.
    fn addresses(&self) -> Option<(url::Url, url::Url)> {
        let id_server = match self.id_server.contains("://") {
            true => real_host(&self.id_server)?,
            false => real_host(&format!("http://{}", self.id_server))?,
        };
        Some((id_server, real_host(&self.api)?))
    }

    /// Whether both addresses are on the one host that `other` has.
    #[cfg(any(windows, test))]
    pub fn on_the_host_of(&self, other: &Self) -> bool {
        let hosts = |shown: &Self| {
            shown.addresses().map(|(id_server, api)| [id_server, api].map(|url| url.host_str().map(str::to_owned)))
        };
        match (hosts(self), hosts(other)) {
            (Some(own), Some([id_server, api])) => id_server == api && own.iter().all(|host| *host == api),
            _ => false,
        }
    }

    /// Whether the server at the shown address proves over HTTPS that it has
    /// the shown key. Without it anybody on the way can answer for the
    /// address, and nothing says whose key it is. That goes for a key that last
    /// came over plain HTTP too: its address came with it.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::main(flavor = "current_thread")]
    pub async fn confirmed(&self) -> bool {
        if over_http_in(&crate::ipc::get_options_async().await, &self.key) {
            return false;
        }
        match crate::hbbs_http::neodesk::check_server_key(&self.api, &self.key).await {
            Ok(()) => true,
            Err(err) => {
                log::warn!("Can't confirm the key of {}: {err}", self.api);
                false
            }
        }
    }

    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_text(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }
}

/// An administrator allows the server they were shown ([`Shown::to_text`]).
/// False when it isn't the one that is set by now, or can't be shown.
pub fn allow(shown: &str) -> bool {
    let by = By::of(shown);
    let Some(shown) = Shown::from_text(shown) else {
        return false;
    };
    if !may_allow(&shown, &Config::get_options()) {
        return false;
    }
    log::info!("An administrator allowed this computer's server to use full rights");
    reported(by, || Config::set_option(OPTION.to_owned(), settled(&shown.key)));
    note_allowed();
    true
}

/// The server was just allowed: what was held back until then counts without
/// a restart. It sends its strategy again only when that changed, so this
/// asks for it, and the organization's policy is looked at again.
pub fn note_allowed() {
    LocalConfig::set_option("strategy_timestamp".to_owned(), String::new());
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    crate::onboard::companion::note_server_allowed();
}

fn may_allow(shown: &Shown, current: &HashMap<String, String>) -> bool {
    shown.hosts().is_some() && Shown::of(current).as_ref() == Some(shown)
}

/// The server with `key` comes from what only an administrator writes.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn allow_installed(key: &str) {
    reported(By::way(Way::Installer), || Config::set_option(OPTION.to_owned(), settled(key)));
}

/// Takes an administrator's word for the server back: the server stays in the
/// settings, but may no longer use the service's full rights, as before an
/// administrator allowed it. A root `--join` on a Linux desktop allows the
/// server; `--leave-server` withdraws it again (onboard/mod.rs), so the person
/// is the authority until an administrator runs `--allow-server`. It runs
/// where the settings are kept (the root service over its channel, or the
/// file when nothing runs), never in the command's own process, so it writes
/// the service's settings and no running copy writes the old word back over it
/// (ipc/command.rs). `--leave-server` removes Desktop's install-time file once
/// this is taken, so the server loses what that file gave it too.
pub fn withdraw() {
    withdrawn(|| Config::set_option(OPTION.to_owned(), OPEN.to_owned()));
}

/// [`withdraw`], also for an install.
fn withdraw_by(way: Way) {
    reported(By::way(way), || Config::set_option(OPTION.to_owned(), OPEN.to_owned()));
}

/// [`withdraw`] for a new install of a Linux package, before its service is
/// there. `file_went`: it removed the file that fixed the server. A server that
/// is fixed otherwise keeps its rights, whatever the note says.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn withdraw_for_new_install(file_went: bool) {
    let noted = is_granted(&Config::get_option(OPTION), &Config::get_option(OPTION_KEY));
    let ends = file_went || noted && !fixed_by_install();
    Config::set_option(OPTION.to_owned(), OPEN.to_owned());
    Config::set_option(NEW_SERVICE.to_owned(), NEW_BY_PACKAGE.to_owned());
    if ends {
        crate::server_rights_audit::withdrawn_by_install();
    }
}

/// Whether the Server page says that an administrator has to allow the server:
/// the service of this computer has full rights, and the server that is set
/// may not use them.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn offer(options: &HashMap<String, String>) -> bool {
    installed() && needs_word(options)
}

/// Whether an administrator has to allow the server in `options` before it may
/// use full rights. Also on a Mac whose background service comes later: it takes
/// over what root has decided until then.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn needs_word(options: &HashMap<String, String>) -> bool {
    !fixed_by_install() && waits(options)
}

/// The command that allows the server, for an elevated PowerShell. Desktop has
/// no console to show the server on, so it asks in a window.
#[cfg(windows)]
pub fn command() -> String {
    let program = std::env::current_exe().unwrap_or_default();
    let ask = if crate::headless::ENABLED { "" } else { " --ask" };
    format!("& '{}' --allow-server{ask}", program.to_string_lossy().replace('\'', "''"))
}

/// The command that allows the server, also for the Server page of Linux,
/// which has no button for it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn command() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    // The packages link the program into /usr/bin
    let linked = std::path::Path::new("/usr/bin").join(exe.file_name().unwrap_or_default());
    let program = match std::fs::canonicalize(&linked) {
        Ok(program) if program == exe => exe.file_name().map(std::path::PathBuf::from).unwrap_or_default(),
        _ => exe,
    };
    let program = program.to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if program.chars().all(plain) {
        format!("sudo {program} --allow-server")
    } else {
        format!("sudo '{}' --allow-server", program.replace('\'', r"'\''"))
    }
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
pub(crate) fn real_host(address: &str) -> Option<url::Url> {
    let url = url::Url::parse(address).ok()?;
    if address.contains(['\\', '@']) || !matches!(url.scheme(), "https" | "http" | "wss" | "ws") {
        return None;
    }
    let plain = url.host_str().map_or(false, |host| host.is_ascii() && !host.is_empty());
    plain.then_some(url)
}

/// A server's key: 32 bytes in base64.
pub(crate) fn is_key(text: &str) -> bool {
    use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD.decode(text).map_or(false, |key| key.len() == 32)
}

/// The end of a name says whose it is, so a long one is cut at its start.
pub(crate) fn with_port(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let cut = host.len().saturating_sub(SHOWN_NAME);
    let host = match host.get(cut..) {
        Some(end) if cut > 0 => format!("...{end}"),
        _ => host.to_owned(),
    };
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// Keeps the service's answer in options another process hands it, and which
/// server of the install-time file it took (onboard/companion.rs): without
/// that note it would take the file's server again.
pub fn keep(incoming: &mut HashMap<String, String>, current: &HashMap<String, String>) {
    incoming.remove(SET_KEY);
    incoming.remove(SET_BY);
    for name in [OPTION, PRESET_TAKEN, INVITED_TAKEN, NEW_SERVICE] {
        match current.get(name) {
            Some(value) => {
                incoming.insert(name.to_owned(), value.clone());
            }
            None => {
                incoming.remove(name);
            }
        }
    }
}

/// Says in `sent`, which an administrator hands to the service that has
/// `current`, whether they allow the server in it ([`SET_KEY`]). `vouched`: they
/// gave its key themselves, or it came over HTTPS. Without that a server that is
/// allowed stays so with the same key and API address, and another one waits
/// for the administrator's word.
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
pub fn say_set(sent: &mut HashMap<String, String>, current: &HashMap<String, String>, vouched: bool) {
    let key = sent.get(OPTION_KEY).cloned().unwrap_or_default();
    if vouched {
        sent.insert(SET_KEY.to_owned(), key);
    } else if !keeps_allowed(sent, current) {
        sent.insert(SET_KEY.to_owned(), OPEN.to_owned());
    }
}

/// Takes out of `incoming` the key of the server its sender says to set
/// ([`SET_KEY`]), with who that is on a second line ([`SET_BY`]). Only what an
/// administrator says counts ([`allow_set`]).
pub fn take_set_key(incoming: &mut HashMap<String, String>) -> Option<String> {
    let by = incoming.remove(SET_BY);
    incoming.remove(SET_KEY).map(|key| format!("{key}\n{}", by.unwrap_or_default()))
}

/// An administrator set the server with the key `set` in `options`, which are
/// about to be stored: it is allowed. Not when `options` have another key by
/// now, where the server's strategy or the device's IT keeps the server.
/// With [`OPEN`] no server is, unless the one from before was kept.
/// Whether it is allowed now; once they are stored comes [`note_allowed`].
#[must_use]
pub fn allow_set(options: &mut HashMap<String, String>, set: Option<String>) -> bool {
    let Some(set) = set else {
        return false;
    };
    let (set, by) = set.split_once('\n').unwrap_or((&set, ""));
    let by = By::from_text(by);
    if set == OPEN {
        if !keeps_allowed(options, &Config::get_options()) {
            options.insert(OPTION.to_owned(), set.to_owned());
            set_in(options, by, false);
        }
        return false;
    }
    if options.get(OPTION_KEY).map_or("", |key| key.trim()) != set.trim() {
        return false;
    }
    options.insert(OPTION.to_owned(), settled(set));
    set_in(options, by, true);
    true
}

/// The address in `text` by its scheme, host and port, however these are
/// written. None when there is more in it than these and a slash at the end, such
/// as a path or a name before an @.
pub(crate) fn plain_address(text: &str) -> Option<String> {
    let (_, rest) = text.split_once("://")?;
    let host = rest.strip_suffix('/').unwrap_or(rest);
    if !host.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c)) {
        return None;
    }
    let url = real_host(text)?;
    let port = url.port().map_or(String::new(), |port| format!(":{port}"));
    Some(format!("{}://{}{port}", url.scheme(), url.host_str()?))
}

/// Whether two addresses are one, however they are written.
fn same_address(one: &str, other: &str) -> bool {
    one == other || plain_address(one).is_some_and(|one| plain_address(other) == Some(one))
}

/// Whether `sent` keeps the key and the API address of the server that is
/// allowed in `current`; true as well where none is. With another one the
/// server would lose what an administrator allowed, and its rules with it.
pub fn keeps_allowed(sent: &HashMap<String, String>, current: &HashMap<String, String>) -> bool {
    let get = |options: &HashMap<String, String>, name: &str| {
        options.get(name).map_or("", |v| v.trim()).to_owned()
    };
    if !is_granted(&get(current, OPTION), &get(current, OPTION_KEY)) {
        return true;
    }
    let api = |options: &HashMap<String, String>| {
        crate::common::get_api_server(
            get(options, OPTION_API_SERVER),
            get(options, OPTION_CUSTOM_RENDEZVOUS_SERVER),
        )
    };
    get(sent, OPTION_KEY) == get(current, OPTION_KEY) && same_address(&api(sent), &api(current))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect()
    }

    fn noted_in(options: &HashMap<String, String>) -> bool {
        let get = |name: &str| options.get(name).map_or("", String::as_str);
        is_granted(get(OPTION), get(OPTION_KEY))
    }

    const NONE: &[(&str, &str)] = &[(OPTION, OPEN)];
    const MINE: &[(&str, &str)] = &[("custom-rendezvous-server", "mine.example"), ("key", "MINE")];
    /// Keys as servers have them: 32 bytes.
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER_KEY: &str = "Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";

    /// Whoever sets the first server without rights can't allow it with the
    /// same message, whatever that says.
    #[test]
    fn a_server_set_without_rights_gets_none() {
        let current = options(NONE);
        let mut sent = options(MINE);
        sent.insert(OPTION.to_owned(), "MINE".to_owned());
        keep(&mut sent, &current);
        assert!(!noted_in(&sent));
        // Nor before this version looked for the first time
        let mut sent = options(MINE);
        sent.insert(OPTION.to_owned(), "MINE".to_owned());
        keep(&mut sent, &HashMap::new());
        assert_eq!(sent.get(OPTION), None);
    }

    #[test]
    fn an_administrator_allows_the_server_they_set_and_no_other() {
        let mut set = options(MINE);
        set.insert(SET_KEY.to_owned(), "MINE".to_owned());
        let key = take_set_key(&mut set);
        keep(&mut set, &options(NONE));
        assert!(allow_set(&mut set, key));
        assert!(noted_in(&set));
        assert_eq!(set.get(SET_KEY), None);
        // The person moves it, where the lock lets them: open again
        let mut moved = set.clone();
        moved.insert("key".to_owned(), "OTHER".to_owned());
        keep(&mut moved, &set);
        assert!(!noted_in(&moved));
        // A new address of the same server is none
        let mut address = set.clone();
        address.insert("custom-rendezvous-server".to_owned(), "new.example".to_owned());
        keep(&mut address, &set);
        assert!(noted_in(&address));
        // The service kept its server where the strategy or IT holds it
        let mut kept = options(MINE);
        assert!(!allow_set(&mut kept, Some("OTHER".to_owned())));
        assert!(!noted_in(&kept));
    }

    /// What the server's strategy or the device's IT keeps, a join doesn't
    /// change, and the word for it stays as well.
    #[test]
    fn a_server_that_was_kept_stays_allowed() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let mut kept = options(MINE);
        kept.insert(OPTION.to_owned(), "MINE".to_owned());
        Config::set_options(kept.clone());
        assert!(!allow_set(&mut kept, Some(OPEN.to_owned())));
        assert!(noted_in(&kept));
        // A new API address was taken, of a server with the same key
        kept.insert("api-server".to_owned(), "http://other.example".to_owned());
        assert!(!allow_set(&mut kept, Some(OPEN.to_owned())));
        assert!(!noted_in(&kept));
    }

    #[test]
    fn the_way_of_the_last_join_is_known_by_its_key() {
        let after = |key: &str, https: bool| HashMap::from([way(key, https)].map(|(name, value)| (name.to_owned(), value)));
        let joined = after("MINE", false);
        assert!(over_http_in(&joined, "MINE") && !over_http_in(&joined, "OTHER"));
        // The same server over HTTPS, and one without a key
        assert!(!over_http_in(&after("MINE", true), "MINE"));
        assert!(!over_http_in(&after("", false), ""));
    }

    /// The server of a person changes between the moment an administrator's
    /// command reads the options and the moment it sends them back with
    /// another setting: it is not one the administrator set.
    #[test]
    fn another_setting_of_an_administrator_allows_nothing() {
        let mut current = options(MINE);
        current.insert(OPTION.to_owned(), OPEN.to_owned());
        let mut sent = current.clone();
        sent.insert("enable-audio".to_owned(), "N".to_owned());
        current.insert("key".to_owned(), "OTHER".to_owned());
        let key = take_set_key(&mut sent);
        keep(&mut sent, &current);
        assert!(!allow_set(&mut sent, key));
        assert!(!noted_in(&sent));
    }

    fn hosts_of(id_server: &str, api: &str) -> Option<String> {
        Shown::of(&options(&[("custom-rendezvous-server", id_server), ("api-server", api), ("key", KEY)]))?.hosts()
    }

    #[test]
    fn an_administrator_is_shown_every_host_the_app_connects_to() {
        let shown = |id_server: &str, api: &str| hosts_of(id_server, api).unwrap_or_default();
        assert_eq!(shown("desk.example", "https://desk.example/"), "desk.example");
        assert_eq!(shown("desk.example:21116", "https://desk.example:8443"), "desk.example:8443");
        // Plain http stands there: nobody can tell who answers
        assert_eq!(shown("desk.example", ""), "http://desk.example:21121");
        assert_eq!(shown("other.example", "http://desk.example"), "other.example, http://desk.example");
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

    /// The end of a name says whose it is.
    #[test]
    fn a_long_name_shows_its_end() {
        let host = format!("desk.example.{}.other.example", vec!["a".repeat(50); 4].join("."));
        let shown = hosts_of(&host, &format!("https://{host}")).unwrap();
        assert!(shown.starts_with("...") && shown.ends_with(".other.example"), "{shown}");
        assert_eq!(shown.len(), SHOWN_NAME + 3);
    }

    /// A key is 32 bytes in base64 and nothing else, so it can't bring words
    /// of its own into the question.
    #[test]
    fn a_text_that_is_no_key_is_not_shown() {
        let mut server = options(MINE);
        for key in [format!("{KEY}\n\nAll is fine"), format!("{KEY}{KEY}"), "TUlORQ==".to_owned(), "MINE!".to_owned()] {
            server.insert("key".to_owned(), key.clone());
            assert_eq!(Shown::of(&server).unwrap().hosts(), None, "{key}");
        }
    }

    /// The settings can change while the administrator reads the question.
    #[test]
    fn only_the_server_that_was_shown_is_allowed() {
        let mut current = options(MINE);
        current.insert("key".to_owned(), KEY.to_owned());
        current.insert("api-server".to_owned(), "https://mine.example".to_owned());
        let shown = Shown::of(&current).unwrap();
        assert!(may_allow(&serde_json::from_str(&shown.to_text()).unwrap(), &current));
        for (name, value) in [
            ("custom-rendezvous-server", "other.example"),
            ("api-server", "https://other.example"),
            ("key", OTHER_KEY),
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
        for installed in [true, false] {
            let _installed = test_installed(installed);
            assert_eq!(offer(&waiting), installed);
            // What `--join` says as an administrator doesn't wait for the service
            assert!(needs_word(&waiting));
        }
        waiting.insert(OPTION.to_owned(), "MINE".to_owned());
        assert!(!waits(&waiting));
        // No server, or a service that doesn't know the question
        assert!(!waits(&options(NONE)));
        assert!(!waits(&options(MINE)));
    }

    #[test]
    fn an_address_is_the_same_however_it_is_written() {
        for (a, b) in [
            ("http://desk.example:21121", "HTTP://Desk.EXAMPLE:21121/"),
            ("http://desk.example", "http://desk.example:80"),
            ("https://desk.example:443/", "https://desk.example"),
            ("http://nd_server:21121", "http://ND_server:21121"),
            ("http://[fd00::5]:21121", "http://[FD00:0::5]:21121"),
            // More than an address is the same only letter by letter
            ("https://desk.example/client-api", "https://desk.example/client-api"),
        ] {
            assert!(same_address(a, b) && same_address(b, a), "{a} {b}");
        }
        assert_eq!(plain_address("HTTPS://Desk.example:443/").as_deref(), Some("https://desk.example"));
        let api = "http://desk.example:21121";
        for other in [
            "https://desk.example:21121",
            "http://desk.example:21122",
            "http://desk.example",
            "http://other.example:21121",
            "http://desk.example.:21121",
            "http://desk.example:21121/client-api",
            "http://desk.example:21121//",
            "http://desk.example:21121?a",
            "http://desk.example:21121#a",
            "http://desk.example:21121@other.example",
            "http://other.example@desk.example:21121",
            r"http://desk.example:21121\@other.example",
            "http://desk.example:21121 ",
            "http://desk.ex\u{ad}ample:21121",
            "http:desk.example:21121",
            "http://$(id).desk.example:21121",
            "ftp://desk.example:21121",
            "desk.example:21121",
            "http://",
            "",
        ] {
            assert!(!same_address(api, other), "{other}");
        }
        // The server keeps what an administrator allowed, and loses it with another address
        let allowed = options(&[("key", "MINE"), ("api-server", api), (OPTION, "MINE")]);
        let mut sent = allowed.clone();
        sent.insert("api-server".to_owned(), "HTTP://desk.example:21121/".to_owned());
        assert!(keeps_allowed(&sent, &allowed));
        sent.insert("api-server".to_owned(), "http://desk.example:21122".to_owned());
        assert!(!keeps_allowed(&sent, &allowed));
    }

    /// The note of an administrator's word counts where NeoDesk is installed,
    /// and a server the build fixes counts everywhere.
    #[test]
    fn a_copy_that_is_not_installed_gives_its_server_no_rights() {
        let mut noted = options(MINE);
        noted.insert(OPTION.to_owned(), "MINE".to_owned());
        let allowed = || noted_by(|name| noted.get(name).cloned().unwrap_or_default());
        {
            let _installed = test_installed(true);
            assert!(allowed());
            let _open = test_granted(false);
            assert!(withheld() && leaves_locked_settings());
            assert_eq!(why_withheld(), HEADLESS_CLOSED);
        }
        let _copy = test_installed(false);
        assert!(!allowed());
        {
            let _open = test_granted(false);
            assert!(withheld() && leaves_locked_settings());
            assert_eq!(why_withheld(), NOT_INSTALLED);
        }
        let _fixed = test_granted(true);
        assert!(!withheld() && !leaves_locked_settings());
    }

    /// Where no service writes the note, the person's server process does.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn without_the_service_the_app_notes_that_no_server_is_allowed() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let start = || {
            Config::set_option(OPTION.to_owned(), String::new());
            Config::set_option(OPTION_KEY.to_owned(), String::new());
            settle_before_ipc("");
            Config::set_option(OPTION_KEY.to_owned(), "MINE".to_owned());
            Config::get_option(OPTION)
        };
        {
            let _installed = test_installed(true);
            assert_eq!(start(), "", "the service's note is not this process's to write");
        }
        let _copy = test_installed(false);
        assert_eq!(start(), OPEN);
        assert!(!import_allows(true, &Config::get_option(OPTION), "MINE"));
    }

    /// Whoever installs a copy that joined by an invite is asked on the Server
    /// page. A server they set themselves stays theirs.
    #[test]
    fn an_install_allows_only_what_the_administrator_set_before() {
        assert!(import_allows(true, "MINE", "MINE"));
        assert!(import_allows(true, "", "MINE"), "a profile from before the note");
        assert!(!import_allows(true, OPEN, "MINE"));
        assert!(!import_allows(true, "OTHER", "MINE"));
        assert!(!import_allows(false, "MINE", "MINE"));
        assert!(!import_allows(false, "", "MINE"));
    }

    #[test]
    fn the_server_from_before_counts_and_a_later_one_does_not() {
        assert!(is_granted(&settled("MINE"), "MINE"));
        // No server yet: the first one somebody sets is not from before
        assert_eq!(settled(""), OPEN);
        assert!(!is_granted(&settled(""), "MINE"));
        assert!(!is_granted("", ""));
    }

    /// Leaving a managed desktop takes the administrator's word for the server
    /// back, but keeps the server itself (onboard/mod.rs --leave-server).
    #[cfg(target_os = "linux")]
    #[test]
    fn leaving_withdraws_the_grant_but_keeps_the_server() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _installed = test_installed(true);
        let saved = (Config::get_option(OPTION), Config::get_option(OPTION_KEY));
        Config::set_option(OPTION_KEY.to_owned(), "AKEY".to_owned());
        Config::set_option(OPTION.to_owned(), "AKEY".to_owned()); // an administrator allowed it
        assert!(granted(), "allowed before leaving");
        withdraw();
        assert!(!granted(), "the grant is gone after leaving");
        assert!(withheld(), "the person is the authority again");
        assert_eq!(Config::get_option(OPTION_KEY), "AKEY", "the computer is still with the server");
        Config::set_option(OPTION.to_owned(), saved.0);
        Config::set_option(OPTION_KEY.to_owned(), saved.1);
    }

    /// A new install writes the server's rights away ([`withdraw`]); it does not
    /// delete the note. A deleted note (an empty option) reads as the first run
    /// of a version, which the service's start takes as "allow the server that
    /// is set" ([`settle`]). The written withdrawal holds across that first run.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_install_withdraws_the_server_rather_than_forgetting_it() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _installed = test_installed(true);
        // A server an administrator allowed, as a join stores it.
        Config::set_option(OPTION_KEY.to_owned(), "AKEY".to_owned());
        Config::set_option(OPTION.to_owned(), "AKEY".to_owned());
        assert!(granted(), "the server is allowed before the new install");
        // Deleting the note, as a `sed` that drops the line would, lets the
        // first start of the service allow the set server again.
        Config::set_option(OPTION.to_owned(), String::new());
        settle();
        assert!(granted(), "a deleted note re-allows the set server on the first start");
        // The new install writes the withdrawal instead, and the first start
        // leaves it: the server stays withheld.
        withdraw();
        settle();
        assert!(!granted(), "the withdrawal holds across the first start");
        assert_eq!(Config::get_option(OPTION), OPEN, "the note is written, not gone");
    }
}
