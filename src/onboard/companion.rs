//! The installed Companion (Companion plan, step 5): the app on a supported
//! computer with its service and tray.
//!
//! - Its install-time file ([`install_file`]) makes it the Companion, gives
//!   it the server, and the token, group or admission it enrolls with at the
//!   first start of the service. The token goes from the file once the
//!   server answered ([`enrollment_answered`]).
//! - A support link of its own server runs in the service's process, with
//!   the computer's enrolled ID: the window passes the person's answers on
//!   over the service's pipe ([`ask_service`]), and the tray takes the links
//!   that a quick support file started later hands over
//!   ([`listen_for_handoffs`]). A link of another server still starts a
//!   quick support app of its own.
//! - Session approval and removing the app follow the server's policy
//!   ([`apply_policy`], [`companion_policy`]); a caller the server vouches
//!   for gets in without Allow when the rule allows it ([`unattended`]).

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

use hbb_common::{
    config::{self, keys, Config},
    log, password_security,
};
use serde_json::{json, Value};

use super::{
    caller, install_file::InstallFile, join::DeviceIdentity, link, companion_policy,
    session_policy::{Ranges, SessionPolicy, Switch},
    support, unattended, Grants, Kind, ServerSettings, GRANTS, OPTION_CONSOLE, REQUESTS, STATE,
    SUPPORT,
};

/// The install-time file this process took, with what is left of it.
static FILE: Mutex<Option<InstallFile>> = Mutex::new(None);
/// Set while a support session runs in the Companion's service process.
pub(super) static SESSION: AtomicBool = AtomicBool::new(false);
/// The organization's policy and the device's access policy, as the
/// unattended access rule takes them ([`unattended::Policy`]).
static POLICY: Mutex<unattended::Policy> = Mutex::new(unattended::Policy {
    org: None,
    access: None,
});
/// The policy applied last.
static APPLIED: Mutex<Option<companion_policy::Resolved>> = Mutex::new(None);
/// The session rules of the organization's policy (the features it
/// switched off, the allowed IP ranges) as applied last; None before this
/// process applied a policy, when the saved copy counts ([`session_rules`]).
static SESSION_RULES: Mutex<Option<SessionPolicy>> = Mutex::new(None);
/// Whether the uninstall entry follows the policy already (None: not
/// touched in this process).
static UNINSTALL_APPLIED: Mutex<Option<bool>> = Mutex::new(None);
/// The options a session in the service's process changes, as they were.
static SAVED_OPTIONS: Mutex<Option<Vec<(String, String)>>> = Mutex::new(None);
/// The fixed options the install-time file added.
static INSERTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Reads the install-time file in the app's folder, when the app may take
/// it, and applies it. Runs once at the start of every process, right after
/// the signed config, whose settings win.
pub fn load_install_file() {
    let Some(text) = install_file_text() else {
        return;
    };
    let file = InstallFile::parse(&text);
    #[cfg(windows)]
    let file = super::update_file::waiting_instead(&text).unwrap_or(file);
    // Desktop and Headless share /etc/neodesk/neodesk-install.txt but never
    // run together, so each reads only a file with its own marker and leaves
    // one the other left behind alone (install_file.rs product marker). A
    // legacy file with no marker stays Headless's.
    #[cfg(target_os = "linux")]
    {
        let ours = if crate::headless::ENABLED { file.is_headless() } else { file.is_desktop() };
        if !ours {
            return;
        }
    }
    apply_install_file(&file);
    *FILE.lock().unwrap() = Some(file);
}

/// The text of that file, when the app may take it.
fn install_file_text() -> Option<String> {
    // NeoDesk Headless on Windows has its own file, which --enroll writes
    #[cfg(windows)]
    let text = if crate::headless::ENABLED {
        crate::headless::install_file_text()
    } else {
        crate::platform::windows::companion_install_file_text()
    };
    #[cfg(target_os = "linux")]
    let text = crate::headless::install_file_text();
    #[cfg(target_os = "macos")]
    let text = crate::platform::macos::companion_install_file_text();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let text: Option<String> = None;
    text
}

/// Makes this process the Companion of the file's server. A value the
/// signed config fixes stays as the signed config has it.
pub(super) fn apply_install_file(file: &InstallFile) {
    let mut fixed = config::OVERWRITE_SETTINGS.write().unwrap();
    let before: Vec<String> = fixed.keys().cloned().collect();
    apply_to(
        file,
        crate::headless::ENABLED,
        &mut config::HARD_SETTINGS.write().unwrap(),
        &mut fixed,
    );
    let mut inserted = INSERTED.lock().unwrap();
    for key in fixed.keys() {
        if !before.contains(key) && !inserted.contains(key) {
            inserted.push(key.clone());
        }
    }
}

/// Whether the server is fixed by Desktop's install-time file, which
/// `--leave-server` removes. Not one that the build fixes, whose values win.
#[cfg(target_os = "linux")]
pub fn desktop_file_fixes_server() -> bool {
    let desktops = FILE.lock().unwrap().as_ref().map_or(false, InstallFile::is_desktop);
    desktops && INSERTED.lock().unwrap().iter().any(|name| name == keys::OPTION_KEY)
}

/// A quick support app started from the Companion's folder (a link of
/// another server) is not the Companion: what the install-time file set
/// goes again.
pub fn forget_install_file() {
    if FILE.lock().unwrap().take().is_none() {
        return;
    }
    let mut fixed = config::OVERWRITE_SETTINGS.write().unwrap();
    for key in INSERTED.lock().unwrap().drain(..) {
        fixed.remove(&key);
    }
}

/// `file` in the place of the one this process has.
#[cfg(any(windows, test))]
pub(super) fn adopt(file: InstallFile) {
    forget_install_file();
    apply_install_file(&file);
    *FILE.lock().unwrap() = Some(file);
}

/// Follows the service, which writes the file anew when the Companion moves
/// (companion_move.rs).
#[cfg(windows)]
pub(super) fn follow_move() {
    let now = install_file_text().map(|text| InstallFile::parse(&text));
    if let Some(now) = now.filter(|now| install_file().map_or(false, |file| file != *now)) {
        adopt(now);
    }
}

/// Why `--option` and `--config` can't change `key` when the install-time
/// file fixed it, and what does.
pub fn fixed_by_joining(key: &str) -> Option<String> {
    if !INSERTED.lock().unwrap().iter().any(|fixed| fixed == key) {
        return None;
    }
    let now = config::OVERWRITE_SETTINGS.read().unwrap().get(key).cloned()?;
    Some(fixed_text(key, &now, crate::headless::ENABLED))
}

fn fixed_text(key: &str, now: &str, headless: bool) -> String {
    if headless {
        format!("{key} was set when this computer joined its server and stays \"{now}\". To change it, join again: --enroll with the new values.")
    } else {
        // A managed Linux Desktop joined its server too, with sudo neodesk
        // --join, not an installer run; sudo neodesk --leave-server ends it.
        #[cfg(target_os = "linux")]
        return format!("{key} was set when this computer joined its server and stays \"{now}\". To change it, leave the server first with sudo neodesk --leave-server, then join the new one with sudo neodesk --join <link>.");
        #[cfg(not(target_os = "linux"))]
        format!("{key} was set when NeoDesk Companion was installed and stays \"{now}\". To change it, run the installer again with the new values.")
    }
}

/// [`apply_install_file`] on the maps of the hard settings and the fixed
/// options. `headless`: this is NeoDesk Headless.
fn apply_to(
    file: &InstallFile,
    headless: bool,
    hard: &mut std::collections::HashMap<String, String>,
    fixed: &mut std::collections::HashMap<String, String>,
) {
    if file.companion {
        hard.insert(super::COMPANION_KEY.to_owned(), "Y".to_owned());
    }
    if !fixes_server(file, headless) {
        return;
    }
    for (key, value) in [
        (keys::OPTION_CUSTOM_RENDEZVOUS_SERVER, file.server.trim().to_owned()),
        (keys::OPTION_KEY, file.key.trim().to_owned()),
        (keys::OPTION_API_SERVER, file.api_or_default()),
        (OPTION_CONSOLE, file.console_or_api()),
    ] {
        if !value.is_empty() && !fixed.contains_key(key) {
            fixed.insert(key.to_owned(), value);
        }
    }
}

/// Whether the install-time file's server settings become fixed options:
/// the Companion's file (companion=Y) and NeoDesk Headless's. Desktop's MSI
/// with SERVER= writes the file without companion=Y: there the server is a
/// preset the person can change later ([`apply_server_preset`]).
/// Nor does the Companion of an invite: its server comes with the join, and a
/// key in there would be an administrator's word (server_rights.rs).
fn fixes_server(file: &InstallFile, headless: bool) -> bool {
    // A managed Linux Desktop fixes its server from the file as well, marked
    // product=desktop in place of companion=Y (install_file.rs).
    file.companion && file.invited.is_empty() || headless || cfg!(target_os = "linux") && file.is_desktop()
}

/// The number of the install when a setup file's invite made this computer's
/// Companion ([`InstallFile::invited`]).
pub fn invited() -> Option<String> {
    FILE.lock().unwrap().as_ref().map(|file| file.invited.clone()).filter(|number| !number.is_empty())
}

/// The file of a Companion that an invite made, for the server in the
/// settings now: every process reads there whose support links it takes. None
/// when it says so already.
pub(super) fn following(file: &InstallFile, option: impl Fn(&str) -> String) -> Option<InstallFile> {
    let server = option(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER).trim().to_owned();
    if file.invited.is_empty() || server.is_empty() {
        return None;
    }
    let now = InstallFile {
        companion: true,
        invited: file.invited.clone(),
        api: crate::common::get_api_server(option(keys::OPTION_API_SERVER), server.clone()),
        console: option(OPTION_CONSOLE).trim().to_owned(),
        server,
        ..Default::default()
    };
    (now != *file).then_some(now)
}

/// [`following`] in the process that keeps the settings. Another server, which
/// waits again, doesn't keep the block on removing the app either.
pub fn follow_server() {
    if !Config::holds_secrets() || invited().is_none() {
        return;
    }
    follow_uninstall();
    let mut file = FILE.lock().unwrap();
    let Some(now) = file.as_ref().and_then(|file| following(file, Config::get_option)) else {
        return;
    };
    #[cfg(windows)]
    if let Err(err) = crate::platform::windows::write_companion_install_file(&now.render()) {
        log::warn!("The install-time file doesn't name the server of the join: {err}");
        return;
    }
    *file = Some(now);
}

use crate::server_rights::PRESET_TAKEN;

/// The options Desktop's install-time file presets, with the stamp
/// [`PRESET_TAKEN`] keeps: the ID server, the key and the API address, the
/// relay cleared and the console, as a join sets them. None when the file
/// fixes the server, names none, or its values are the ones `taken` already
/// (so a server the person picked later stays).
pub(super) fn preset_changes(
    file: &InstallFile,
    headless: bool,
    taken: &str,
) -> Option<(Vec<(&'static str, String)>, String)> {
    let server = file.server.trim();
    if fixes_server(file, headless) || server.is_empty() {
        return None;
    }
    let key = file.key.trim().to_owned();
    let api = file.api_or_default();
    let stamp = format!("{server}|{key}|{api}");
    if stamp == taken {
        return None;
    }
    Some((
        vec![
            (keys::OPTION_CUSTOM_RENDEZVOUS_SERVER, server.to_owned()),
            (keys::OPTION_RELAY_SERVER, String::new()),
            (keys::OPTION_API_SERVER, api),
            (keys::OPTION_KEY, key),
            (OPTION_CONSOLE, file.console_or_api()),
        ],
        stamp,
    ))
}

/// Desktop installed with SERVER= ([`fixes_server`]): the file's server
/// becomes the computer's once, even over a server it had before, and the
/// person can change it later on the Server page. Runs in the process that
/// keeps the config; true when it changed the server.
pub fn apply_server_preset() -> bool {
    if !Config::holds_secrets() || super::is_companion_package() {
        return false;
    }
    let Some(file) = install_file() else {
        return false;
    };
    apply_server_preset_of(&file)
}

/// [`apply_server_preset`] with `file` in this process's config: also the
/// installer's, for the file it writes (platform/windows.rs install_me).
pub fn apply_server_preset_of(file: &InstallFile) -> bool {
    if super::is_companion_package() {
        return false;
    }
    let Some((changes, stamp)) = preset_changes(
        file,
        crate::headless::ENABLED,
        &Config::get_option(PRESET_TAKEN),
    ) else {
        return false;
    };
    for (key, value) in changes {
        Config::set_option(key.to_owned(), value);
    }
    Config::set_option(PRESET_TAKEN.to_owned(), stamp);
    // Only an administrator writes that file
    crate::server_rights::allow_installed(&file.key);
    log::info!(
        "The install-time file set the server to {}",
        file.server.trim()
    );
    true
}

/// Whether the install-time file keeps its token or admission after the
/// server's answer: only when it refused the computer because another one
/// waits to join with the same ID (`id_taken`, A280). Once an admin clears
/// that in Join requests, the next registration brings the token again.
/// Every other answer used them up.
pub(crate) fn keeps_enrollment_secrets(status: &str, error: &str) -> bool {
    status == "rejected" && error.trim() == "id_taken"
}

/// The install-time file as this process has it.
pub fn install_file() -> Option<InstallFile> {
    FILE.lock().unwrap().clone()
}

#[cfg(test)]
pub(crate) fn set_test_install_file(file: Option<InstallFile>) {
    forget_install_file();
    *FILE.lock().unwrap() = file;
}

/// The fields the registration carries from the install-time file: the
/// token with the group, or the admission. Empty once the server answered.
pub fn enrollment_fields() -> Vec<(&'static str, String)> {
    install_file()
        .map(|file| file.enrollment_fields())
        .unwrap_or_default()
}

/// The server answered a registration that carried the install-time file's
/// token or admission: the file is written again without them, unless the
/// answer keeps them ([`keeps_enrollment_secrets`]).
pub fn enrollment_answered(status: &str, error: &str) {
    if status.is_empty() || keeps_enrollment_secrets(status, error) {
        return;
    }
    let mut file = FILE.lock().unwrap();
    let Some(current) = file.as_ref().filter(|f| f.has_secrets()) else {
        return;
    };
    let kept = current.without_secrets();
    #[cfg(windows)]
    match if crate::headless::ENABLED {
        crate::headless::write_install_file(&kept.render()).map_err(hbb_common::anyhow::Error::from)
    } else {
        crate::platform::windows::write_companion_install_file(&kept.render())
    } {
        Ok(()) => log::info!("The enrollment token left the install-time file"),
        Err(err) => log::warn!("The install-time file kept its token: {err}"),
    }
    #[cfg(target_os = "linux")]
    match crate::headless::write_install_file(&kept.render()) {
        Ok(()) => log::info!("The enrollment token left the install-time file"),
        Err(err) => log::warn!("The install-time file kept its token: {err}"),
    }
    *file = Some(kept);
}

/// True in a process of the installed Companion: the Companion runs from the
/// folder it was installed to.
pub fn installed() -> bool {
    #[cfg(test)]
    if TEST_INSTALLED.with(|cell| cell.get()) {
        return super::is_installed_companion();
    }
    #[cfg(windows)]
    {
        static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *INSTALLED.get_or_init(|| {
            super::is_installed_companion() && crate::platform::windows::is_cur_exe_the_installed()
        })
    }
    #[cfg(not(windows))]
    false
}

#[cfg(test)]
thread_local! {
    static TEST_INSTALLED: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// For this thread's tests the Companion runs from the folder it was
/// installed to, until the guard drops.
#[cfg(test)]
pub(crate) fn test_installed() -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_INSTALLED.with(|cell| cell.set(false));
        }
    }
    TEST_INSTALLED.with(|cell| cell.set(true));
    Reset
}

/// Whether the option stop-service (connections off) is cleared: always on
/// the Companion, installed or not. Its window and tray can neither turn connections off nor
/// on again, so a pause in its config came from somewhere else and nothing
/// would end it: a quick support session leaves the option set in its config
/// folder when it ends, and the install after quick support copies that
/// config into the service.
pub(crate) fn lifts_pause(companion: bool, stop_service: &str) -> bool {
    companion && config::option2bool("stop-service", stop_service)
}

/// Clears a pause in the Companion's config ([`lifts_pause`]), in the process
/// that registers with the server. True when it cleared one.
pub fn lift_pause() -> bool {
    if !lifts_pause(super::is_companion_package(), &Config::get_option("stop-service")) {
        return false;
    }
    log::info!("The Companion's config had connections turned off; they are on again");
    Config::set_option("stop-service".to_owned(), "".to_owned());
    true
}

/// True in the installed Companion's window and tray: the service's process
/// runs the support sessions and keeps the device token.
pub fn forwards_to_service() -> bool {
    !super::is_quick_support() && installed() && !Config::holds_secrets()
}

/// Whether a support link of the console at `host` belongs to the server
/// this Companion was installed for.
pub fn takes_link_of(host: &str) -> bool {
    // The tray runs since before the Companion moved
    #[cfg(windows)]
    follow_move();
    install_file().map_or(false, |file| file.takes_link_of(host))
}

/// The support link of `text` when the installed Companion runs its session
/// itself: a support link or a bare code of its own server.
pub fn own_support_link(text: &str) -> Option<String> {
    let invite = link::parse(text).ok()?;
    if invite.kind == Some(Kind::Join) {
        return None;
    }
    let console = invite.console.clone().or_else(super::known_console)?;
    if !takes_link_of(&console.host_port()) {
        return None;
    }
    Some(format!("{}/s/{}", console.base(), invite.code))
}

/// Sends a request to the service's process and returns its answer.
pub async fn ask_service_async(request: Value) -> Option<Value> {
    let mut conn = crate::ipc::connect(1_000, "").await.ok()?;
    conn.send(&crate::ipc::Data::NdSupport(request.to_string()))
        .await
        .ok()?;
    match conn.next_timeout(3_000).await {
        Ok(Some(crate::ipc::Data::NdSupport(answer))) => serde_json::from_str(&answer).ok(),
        _ => None,
    }
}

/// [`ask_service_async`] for a caller outside any async runtime.
pub fn ask_service(request: Value) -> Option<Value> {
    super::block_on(ask_service_async(request)).flatten()
}

/// Answers a request of the Companion's window or tray in the service's
/// process (ipc.rs, `Data::NdSupport`).
pub fn service_request(request: &str) -> String {
    let request: Value = serde_json::from_str(request).unwrap_or(Value::Null);
    let flag = |name: &str| request.get(name).and_then(Value::as_bool) == Some(true);
    let ok = |ok: bool| json!({ "ok": ok }).to_string();
    if !super::is_installed_companion() || super::is_quick_support() || !Config::holds_secrets() {
        return ok(false);
    }
    follow_server();
    match request.get("do").and_then(Value::as_str) {
        Some("start") => ok(start_in_service(
            request.get("link").and_then(Value::as_str).unwrap_or(""),
        )),
        Some("state") => super::local_state_json(),
        // The window asks whether the service (the process that registers) is
        // registered at the server: its key is confirmed and it is online.
        Some("registered") => serde_json::json!({
            "registered": Config::get_key_confirmed() && hbb_common::config::get_online_state() > 0
        })
        .to_string(),
        Some("consent") => {
            super::consent(
                flag("allow"),
                Grants {
                    clipboard: flag("clipboard"),
                    file_transfer: flag("file_transfer"),
                },
            );
            ok(true)
        }
        Some("end") => {
            super::end_support();
            ok(true)
        }
        Some("feedback") => {
            super::send_feedback(
                request
                    .get("answers")
                    .and_then(Value::as_str)
                    .unwrap_or("{}")
                    .to_owned(),
            );
            ok(true)
        }
        Some("dismiss") => {
            super::dismiss_support();
            ok(true)
        }
        _ => ok(false),
    }
}

/// Starts the session of a support link of this Companion's server in the
/// service's process. A link while a session runs changes nothing.
fn start_in_service(link: &str) -> bool {
    let Ok(invite) = link::parse(link) else {
        return false;
    };
    if invite.kind != Some(Kind::Support) {
        return false;
    }
    let Some(console) = invite.console.clone().or_else(super::known_console) else {
        return false;
    };
    if !takes_link_of(&console.host_port()) {
        log::info!("A support link of another server is not the Companion's");
        return false;
    }
    if SUPPORT.lock().unwrap().is_some() {
        return true;
    }
    STATE.update(|s| {
        *s = super::State::default();
        s.server = Some(console.host.clone());
        s.link = Some(link.to_owned());
    });
    log::info!("The Companion runs a support session with its own ID");
    super::start_support(console, invite.code);
    true
}

/// The Companion in its service's process, as quick support sees it: the
/// server and the enrolled ID stay, the session's password and grants
/// apply while it runs.
pub(super) struct ServiceHost;

impl support::SupportHost for ServiceHost {
    fn company(&self) -> Option<String> {
        Some(super::branding_company()).filter(|c| !c.is_empty())
    }

    fn device(&self) -> DeviceIdentity {
        DeviceIdentity::of_this_device(Config::get_id())
    }

    fn apply_server(&self, _server: &ServerSettings) {
        // The server stays the Companion's; only the way in changes for the
        // session: the one-time password that goes to the supporter
        let options = super::quick_support_options();
        let mut saved = SAVED_OPTIONS.lock().unwrap();
        if saved.is_none() {
            *saved = Some(
                options
                    .iter()
                    .map(|(key, _)| (key.to_string(), Config::get_option(key)))
                    .collect(),
            );
        }
        for (key, value) in options {
            Config::set_option(key.to_owned(), value.to_owned());
        }
        password_security::update_temporary_password();
    }

    fn set_grants(&self, grants: Grants) {
        *GRANTS.lock().unwrap() = grants;
    }

    fn password(&self) -> String {
        password_security::temporary_password()
    }

    fn registered(&self) -> bool {
        // The service keeps the Companion's own, already-registered server;
        // read its registration over the pipe, not this window's copy.
        ask_service(serde_json::json!({ "do": "registered" }))
            .and_then(|v| v.get("registered").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    fn in_session(&self) -> bool {
        !crate::server::AUTHED_CONNS.lock().unwrap().is_empty()
    }

    fn asking(&self) -> Option<String> {
        REQUESTS.newest()
    }

    fn caller_channel(&self, channel: Option<caller::Channel>) {
        match channel {
            Some(channel) => caller::open(channel),
            None => caller::close(),
        }
    }

    fn shut_down(&self) {
        caller::close();
        if let Some(saved) = SAVED_OPTIONS.lock().unwrap().take() {
            // The Companion's own way in, also when the session began before
            // the policy was read
            let console_password = crate::nd_device_password::console_password_active();
            for (key, value) in
                companion_policy::options_after_session_with(saved, super::is_installed_companion(), console_password)
            {
                Config::set_option(key, value);
            }
        }
        crate::hbbs_http::sync::disconnect(crate::Connection::alive_conns());
        password_security::update_temporary_password();
    }
}

/// Keeps the access policy of a sealed heartbeat answer (`access_policy`,
/// None when the answer had none), with every field of the contract.
pub fn note_access_policy(policy: Option<&Value>) {
    POLICY.lock().unwrap().access = Some(policy.map(unattended::access_policy_of));
    if !super::is_companion_package() && !super::is_quick_support() {
        note_full_client_approval();
    }
}

/// The full client's option that says which rule of the organization's
/// policy is in force, for the line on its settings page (empty for none).
pub const ORG_APPROVAL_OPTION: &str = "nd-org-approval";

/// The full desktop client (not the Companion) applies the answer of
/// GET /api/nd/device-policy: the organization's session approval mode and
/// allowed operators, for the vouched path and ask_always, and its session
/// rules (the features it switched off, the allowed IP ranges,
/// [`session_rules_of`]). Its own settings stay as the person set them; no
/// other setting applies.
pub fn apply_full_client_policy(answer: &Value) {
    let org = unattended::OrgPolicy::of(answer);
    let before = POLICY.lock().unwrap().org.replace(org.clone());
    if before.as_ref() != Some(&org) {
        log::info!(
            "Organization policy: session approval {}, {} allowed operators",
            org.mode.as_deref().unwrap_or("not set"),
            org.operators.len()
        );
    }
    note_full_client_approval();
    note_session_rules(answer);
    note_managed(true);
}

/// The full client lost its device token or its HTTPS server: no
/// organization policy applies any more.
pub fn forget_full_client_policy() {
    let had = POLICY.lock().unwrap().org.take().is_some();
    if had {
        log::info!("Organization policy no longer applies");
        note_full_client_approval();
    }
    forget_session_rules();
    note_managed(false);
}

/// The client option that keeps the session rules of the policy applied
/// last, as the policy's own JSON, so a service that starts again applies
/// them before it has read the policy.
pub const SESSION_RULES_OPTION: &str = "nd-org-session-rules";

/// The session rules in an answer of GET /api/nd/device-policy:
/// `policies.features` (each switch true, false or missing; a group or a
/// switch of another kind counts as off) and
/// `policies.network.ip_allowlist` (a list of texts or missing; anything
/// else lets nobody in).
pub fn session_rules_of(answer: &Value) -> SessionPolicy {
    let features = answer.pointer("/policies/features");
    let switch = |name: &str| match features {
        None | Some(Value::Null) => Switch::NotSet,
        Some(Value::Object(group)) => match group.get(name) {
            None | Some(Value::Null) => Switch::NotSet,
            Some(Value::Bool(true)) => Switch::On,
            Some(Value::Bool(false)) => Switch::Off,
            Some(_) => Switch::Malformed,
        },
        Some(_) => Switch::Malformed,
    };
    let ranges = |pointer: &str| match answer.pointer(pointer) {
        None | Some(Value::Null) => Ranges::NotSet,
        Some(Value::Array(list)) => Ranges::List(
            list.iter()
                .map(|entry| entry.as_str().unwrap_or_default().to_owned())
                .collect(),
        ),
        Some(_) => Ranges::Malformed,
    };
    SessionPolicy::of(switch, ranges("/policies/network/ip_allowlist"))
        .blocking(ranges("/policies/network/ip_blocklist"))
}

/// Applies the session rules of an answer of GET /api/nd/device-policy to
/// the sessions that start from now on, and keeps them in
/// [`SESSION_RULES_OPTION`].
fn note_session_rules(answer: &Value) {
    let rules = session_rules_of(answer);
    let before = SESSION_RULES.lock().unwrap().replace(rules.clone());
    if before.as_ref() != Some(&rules) {
        log::info!(
            "Organization session rules: off {:?}, allowed IP ranges {}, blocked {:?}",
            rules.off,
            rules
                .ranges
                .as_ref()
                .map_or("not set".to_owned(), |ranges| ranges.len().to_string()),
            rules.blocked.as_ref().map(Vec::len)
        );
    }
    let saved = if rules.is_empty() {
        String::new()
    } else {
        json!({ "policies": {
            "features": answer.pointer("/policies/features"),
            "network": {
                "ip_allowlist": answer.pointer("/policies/network/ip_allowlist"),
                "ip_blocklist": answer.pointer("/policies/network/ip_blocklist"),
            },
        } })
        .to_string()
    };
    if Config::get_option(SESSION_RULES_OPTION) != saved {
        Config::set_option(SESSION_RULES_OPTION.to_owned(), saved);
    }
}

/// No session rule applies any more, also after a restart.
fn forget_session_rules() {
    let before = SESSION_RULES.lock().unwrap().replace(SessionPolicy::default());
    if before.map_or(false, |rules| !rules.is_empty()) {
        log::info!("Organization session rules no longer apply");
    }
    if !Config::get_option(SESSION_RULES_OPTION).is_empty() {
        Config::set_option(SESSION_RULES_OPTION.to_owned(), String::new());
    }
}

/// The session rules in force: those applied last, or before this process
/// applied a policy, the saved ones ([`SESSION_RULES_OPTION`]). Saved rules
/// that can't be read let nobody in and switch every feature off, so a
/// broken copy never opens what the policy closed.
pub fn session_rules() -> SessionPolicy {
    let mut rules = SESSION_RULES.lock().unwrap();
    if rules.is_none() {
        let saved = Config::get_option(SESSION_RULES_OPTION);
        *rules = Some(if saved.trim().is_empty() {
            SessionPolicy::default()
        } else {
            match serde_json::from_str::<Value>(&saved) {
                Ok(answer) => session_rules_of(&answer),
                Err(err) => {
                    log::warn!("The saved session rules can't be read: {err}");
                    SessionPolicy::of(|_| Switch::Malformed, Ranges::Malformed)
                }
            }
        });
    }
    rules.clone().unwrap_or_default()
}

/// Keeps whether the full client follows its server's device policy
/// ([`super::OPTION_ORG_MANAGED`]).
fn note_managed(managed: bool) {
    let value = if managed { "Y" } else { "" };
    if Config::get_option(super::OPTION_ORG_MANAGED) != value {
        log::info!("Managed by the organization's server: {managed}");
        Config::set_option(super::OPTION_ORG_MANAGED.to_owned(), value.to_owned());
    }
}

/// Keeps the full client's approval in its option for the settings page.
fn note_full_client_approval() {
    let policy = unattended_policy();
    let approval = unattended::full_client_approval_of(&policy);
    let value = if approval == unattended::offered_approval_of(&policy) {
        companion_policy::approval_option(approval)
    } else {
        APPROVAL_WAITS
    };
    if Config::get_option(ORG_APPROVAL_OPTION) != value {
        Config::set_option(ORG_APPROVAL_OPTION.to_owned(), value.to_owned());
    }
}

/// [`ORG_APPROVAL_OPTION`] while the organization lets staff in without Allow
/// and no administrator allowed its server yet, for the Server page.
const APPROVAL_WAITS: &str = "waits";

/// An administrator allowed the server: its approval counts from now on.
pub fn note_server_allowed() {
    if super::is_installed_companion() {
        follow_uninstall();
    }
    let known = POLICY.lock().unwrap().org.is_some();
    if known && !super::is_companion_package() && !super::is_quick_support() {
        note_full_client_approval();
    }
}

/// The policy the unattended access rule takes.
pub fn unattended_policy() -> unattended::Policy {
    POLICY.lock().unwrap().clone()
}

/// Applies the answer of GET /api/nd/device-policy: session approval (the
/// organization's mode and allowed operators for the unattended access
/// rule), the session rules ([`session_rules_of`]), and whether the app may
/// be removed.
pub fn apply_policy(answer: &Value) {
    let org = unattended::OrgPolicy::of(answer);
    let resolved = companion_policy::resolve(
        answer
            .pointer("/policies/security/allow_uninstall")
            .and_then(Value::as_bool),
    );
    let before = POLICY.lock().unwrap().org.replace(org.clone());
    let applied_before = APPLIED.lock().unwrap().replace(resolved);
    note_session_rules(answer);
    if before.as_ref() != Some(&org) || applied_before != Some(resolved) {
        log::info!(
            "Companion policy: session approval {}, {} allowed operators, removing allowed {}",
            org.mode.as_deref().unwrap_or("not set"),
            org.operators.len(),
            resolved.allow_uninstall
        );
    }
    apply_connection_options();
    follow_uninstall();
}

/// Sets how a caller gets in to match the console password in force now: a
/// password the server's console set lets a caller in without the person's
/// click; without one it stays the click and a temporary password. A running
/// session sets its own way in and puts these back when it ends, so this
/// leaves the options untouched while a session is on.
pub fn apply_connection_options() {
    if SESSION.load(Ordering::Relaxed) {
        return;
    }
    let console_password = crate::nd_device_password::console_password_active();
    for (key, value) in companion_policy::connection_options_with(console_password) {
        if Config::get_option(key) != value {
            Config::set_option(key.to_owned(), value.to_owned());
        }
    }
}

/// Lets the person remove the app or not, as the policy applied last says. A
/// server that waits for an administrator ([`super::waits_for_administrator`])
/// blocks it for nobody: whoever installed the app from its invite can take it
/// off again.
fn follow_uninstall() {
    let policy = APPLIED.lock().unwrap().map(|policy| policy.allow_uninstall);
    let allowed = if super::waits_for_administrator() { Some(true) } else { policy };
    let Some(allowed) = allowed else {
        return;
    };
    let mut uninstall = UNINSTALL_APPLIED.lock().unwrap();
    if *uninstall == Some(allowed) {
        return;
    }
    #[cfg(windows)]
    if let Err(err) = crate::platform::windows::set_companion_uninstall_allowed(allowed) {
        log::warn!("The app's uninstall entry was not changed: {err}");
        return;
    }
    *uninstall = Some(allowed);
}

/// Whether the uninstall entry lets the person remove the app, for tests.
#[cfg(test)]
pub(super) fn removing_allowed() -> Option<bool> {
    *UNINSTALL_APPLIED.lock().unwrap()
}

/// The policy applied last, for tests.
#[cfg(test)]
pub fn applied() -> Option<companion_policy::Resolved> {
    *APPLIED.lock().unwrap()
}

/// The pipe a quick support file started in this Windows session hands its
/// link to: the installed Companion's tray listens on it.
pub fn handoff_postfix(session: u32) -> String {
    format!("_qs_handoff_{session}")
}

/// The answers on the hand-off pipe.
const TAKEN: &str = "taken";
const DECLINED: &str = "declined";

/// Serves the hand-off pipe `postfix`: each link goes to `take`, and the
/// sender hears whether it was taken.
pub async fn serve_handoffs(
    postfix: String,
    take: std::sync::Arc<dyn Fn(String) -> bool + Send + Sync>,
) {
    let incoming = match crate::ipc::new_listener(&postfix).await {
        Ok(incoming) => incoming,
        Err(err) => {
            log::error!("The Companion takes no support links from other apps: {err}");
            return;
        }
    };
    serve_handoff_connections(incoming, take).await;
}

/// Answers hand-off connections on an already-bound listener. Split from
/// [`serve_handoffs`] so a caller can bind the listener first and know it is
/// accepting before anything connects (the hand-off test relied on racing the
/// listener's start-up against a retry budget, which failed on a busy runner,
/// neodeskapp/neodesk-client#600).
async fn serve_handoff_connections(
    mut incoming: crate::ipc::Incoming,
    take: std::sync::Arc<dyn Fn(String) -> bool + Send + Sync>,
) {
    #[allow(unused_imports)]
    use hbb_common::futures::StreamExt as _;
    while let Some(conn) = incoming.next().await {
        let Ok(conn) = conn else {
            continue;
        };
        let take = take.clone();
        hbb_common::tokio::spawn(async move {
            let mut conn = crate::ipc::Connection::new(conn);
            match conn.next_timeout(2_000).await {
                Ok(Some(crate::ipc::Data::UrlLink(link))) => {
                    let taken = hbb_common::tokio::task::spawn_blocking(move || take(link))
                        .await
                        .unwrap_or(false);
                    let answer = if taken { TAKEN } else { DECLINED };
                    conn.send(&crate::ipc::Data::UrlLink(answer.to_owned()))
                        .await
                        .ok();
                }
                Ok(_) => log::warn!("A hand-off connection sent no link"),
                Err(err) => log::warn!("A hand-off connection sent no link in time: {err}"),
            }
        });
    }
}

/// Hands `link` to the app serving the hand-off pipe `postfix`; true when
/// it took it.
pub async fn send_handoff(postfix: &str, link: &str) -> bool {
    let path = crate::ipc::unnamespaced_ipc_path(postfix);
    let mut conn = match crate::ipc::connect_unnamespaced(1_000, postfix).await {
        Ok(conn) => conn,
        Err(err) => {
            log::warn!("Hand-off to {path} did not connect: {err}");
            return false;
        }
    };
    if let Err(err) = conn.send(&crate::ipc::Data::UrlLink(link.to_owned())).await {
        log::warn!("Hand-off to {path} did not send the link: {err}");
        return false;
    }
    match conn.next_timeout(5_000).await {
        Ok(Some(crate::ipc::Data::UrlLink(answer))) => answer == TAKEN,
        Ok(_) => {
            log::warn!("Hand-off to {path} got no answer on the pipe");
            false
        }
        Err(err) => {
            log::warn!("Hand-off to {path} had no answer in time: {err}");
            false
        }
    }
}

/// In a quick support app: hands `link` to the installed Companion of this
/// Windows session, which runs the session with the computer's own ID.
/// True when it took it.
pub fn hand_to_companion(link: &str) -> bool {
    #[cfg(windows)]
    {
        let Some(session) = crate::platform::windows::get_current_process_session_id() else {
            return false;
        };
        let postfix = handoff_postfix(session);
        let link = link.to_owned();
        let taken = super::block_on(async move { send_handoff(&postfix, &link).await })
            .unwrap_or(false);
        if taken {
            log::info!("The installed Companion took the support link");
        }
        taken
    }
    #[cfg(not(windows))]
    {
        let _ = link;
        false
    }
}

/// In the installed Companion's tray: takes the support links quick support
/// files started in this session hand over, for links of its own server.
pub fn listen_for_handoffs() {
    #[cfg(windows)]
    {
        if !installed() {
            return;
        }
        let Some(session) = crate::platform::windows::get_current_process_session_id() else {
            return;
        };
        std::thread::spawn(move || {
            let take: std::sync::Arc<dyn Fn(String) -> bool + Send + Sync> =
                std::sync::Arc::new(|link: String| take_link(&link));
            super::block_on(serve_handoffs(handoff_postfix(session), take));
        });
    }
}

/// Runs the session of a handed-over link in the service's process and
/// brings up the Companion's window, which shows it.
fn take_link(link: &str) -> bool {
    let Some(link) = own_support_link(link) else {
        return false;
    };
    let started = ask_service(json!({ "do": "start", "link": link }))
        .and_then(|answer| answer.get("ok").and_then(Value::as_bool))
        == Some(true);
    if started {
        open_window();
    }
    started
}

/// Starts the Companion's window unless one runs; a running one comes up by
/// itself when the session asks the person.
pub fn open_window() {
    if !crate::check_process("", true) {
        if let Err(err) = crate::run_me::<&str>(vec![]) {
            log::warn!("The Companion's window did not start: {err}");
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn the_companion_clears_a_pause_and_nothing_else_does() {
        // The config of a quick support session that ended, in the Companion
        assert!(lifts_pause(true, "Y"));
        // Nothing to clear
        assert!(!lifts_pause(true, ""));
        assert!(!lifts_pause(true, "N"));
        // The full client and quick support keep their pause
        assert!(!lifts_pause(false, "Y"));
    }

    #[test]
    fn the_install_file_makes_the_companion_of_its_server() {
        let file = InstallFile::parse(
            "receiver=Y
server=rcv-test.example.com:21116
key=a2V5
token=tok-1
group=4
",
        );
        let (mut hard, mut fixed) = (Default::default(), Default::default());
        // The signed config's key wins
        let mut signed = std::collections::HashMap::new();
        signed.insert(keys::OPTION_KEY.to_owned(), "c2lnbmVk".to_owned());
        apply_to(&file, false, &mut hard, &mut signed);
        assert_eq!(signed.get(keys::OPTION_KEY).map(String::as_str), Some("c2lnbmVk"));
        apply_to(&file, false, &mut hard, &mut fixed);
        let get = |key: &str| fixed.get(key).map(String::as_str);
        assert_eq!(hard.get("companion").map(String::as_str), Some("Y"));
        assert_eq!(
            get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
            Some("rcv-test.example.com:21116")
        );
        assert_eq!(get(keys::OPTION_KEY), Some("a2V5"));
        assert_eq!(get(keys::OPTION_API_SERVER), Some("https://rcv-test.example.com"));
        assert_eq!(get(OPTION_CONSOLE), Some("https://rcv-test.example.com"));
        // Without companion=Y the app stays what it was
        let (mut hard, mut fixed) = (Default::default(), Default::default());
        apply_to(&InstallFile::parse("server=x"), false, &mut hard, &mut fixed);
        assert!(hard.is_empty());
    }

    /// The whole way for an installed Linux Desktop, as load_install_file runs
    /// it: a file's text, through the Desktop's ownership gate, into the fixed
    /// settings. A product=desktop file fixes the server; a Headless or legacy
    /// file the Desktop finds is left alone. (load_custom_client now runs this
    /// for the installed Desktop, common.rs; the real settings map is proven in
    /// the lab.)
    #[cfg(target_os = "linux")]
    #[test]
    fn a_desktop_takes_only_its_own_files_server() {
        use std::collections::HashMap;
        let fixed_of = |text: &str| -> HashMap<String, String> {
            let file = InstallFile::parse(text);
            let (mut hard, mut fixed) = (HashMap::new(), HashMap::new());
            // Desktop is headless=false and takes only a product=desktop file.
            if !crate::headless::ENABLED && file.is_desktop() {
                apply_to(&file, false, &mut hard, &mut fixed);
            }
            fixed
        };
        let desktop =
            fixed_of("product=desktop\nserver=desk.example.com:21116\nkey=a2V5\napi=https://desk.example.com\n");
        assert_eq!(
            desktop.get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER).map(String::as_str),
            Some("desk.example.com:21116"),
        );
        assert_eq!(desktop.get(keys::OPTION_KEY).map(String::as_str), Some("a2V5"));
        // A Headless or legacy file (no product marker) is not the Desktop's.
        assert!(fixed_of("server=other.example.com\nkey=b3RoZXI=\ntoken=t\n").is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_desktop_file_fixes_the_server_without_making_a_companion() {
        let file = InstallFile::parse(
            "product=desktop
server=desk-test.example.com:21116
key=a2V5
api=https://desk-test.example.com
",
        );
        let (mut hard, mut fixed) = (std::collections::HashMap::new(), std::collections::HashMap::new());
        apply_to(&file, false, &mut hard, &mut fixed);
        let get = |key: &str| fixed.get(key).map(String::as_str);
        assert_eq!(get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER), Some("desk-test.example.com:21116"));
        assert_eq!(get(keys::OPTION_KEY), Some("a2V5"));
        assert_eq!(get(keys::OPTION_API_SERVER), Some("https://desk-test.example.com"));
        // product=desktop is not companion=Y: the managed desktop keeps its
        // own window and is never made incoming-only.
        assert!(hard.is_empty(), "a managed desktop is no Companion: {hard:?}");
        assert!(!fixed.contains_key("conn-type"), "a managed desktop is not incoming-only");
    }

    #[test]
    fn a_setting_fixed_by_joining_says_how_to_change_it() {
        let key = "test-fixed-by-joining";
        assert_eq!(fixed_by_joining(key), None);
        // Fixed by the signed config: joining again wouldn't change it
        config::OVERWRITE_SETTINGS.write().unwrap().insert(key.to_owned(), "https://a.example".to_owned());
        assert_eq!(fixed_by_joining(key), None);
        INSERTED.lock().unwrap().push(key.to_owned());
        let why = fixed_by_joining(key);
        INSERTED.lock().unwrap().retain(|k| k != key);
        config::OVERWRITE_SETTINGS.write().unwrap().remove(key);
        assert!(why.is_some_and(|why| why.contains(key) && why.contains("https://a.example")));
        assert!(fixed_text(key, "", true).contains("--enroll"));
        // A non-headless install is the Mac/Windows Companion's installer,
        // but a managed Linux Desktop joined with sudo neodesk --join.
        #[cfg(target_os = "linux")]
        assert!(fixed_text(key, "", false).contains("--join"));
        #[cfg(not(target_os = "linux"))]
        assert!(fixed_text(key, "", false).contains("installer"));
    }

    #[test]
    fn desktops_install_file_presets_the_server_without_fixing_it() {
        // Desktop's MSI with SERVER= (neodeskapp/neodesk#423)
        let file = InstallFile::parse(
            "server=desk.example.com:21116
key=a2V5
token=tok-1
",
        );
        let (mut hard, mut fixed) = (Default::default(), Default::default());
        apply_to(&file, false, &mut hard, &mut fixed);
        assert!(hard.is_empty(), "Desktop became the Companion: {hard:?}");
        assert!(fixed.is_empty(), "Desktop's server is fixed: {fixed:?}");

        let (changes, stamp) = preset_changes(&file, false, "").expect("a preset");
        let get = |key: &str| {
            changes
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
            Some("desk.example.com:21116")
        );
        assert_eq!(get(keys::OPTION_RELAY_SERVER), Some(""));
        assert_eq!(get(keys::OPTION_KEY), Some("a2V5"));
        assert_eq!(get(keys::OPTION_API_SERVER), Some("https://desk.example.com"));
        assert_eq!(get(OPTION_CONSOLE), Some("https://desk.example.com"));
        // Taken once: a server the person picks later stays
        assert_eq!(preset_changes(&file, false, &stamp), None);
        // Another install with other values presets again
        let other = InstallFile::parse("server=other.example.com");
        assert!(preset_changes(&other, false, &stamp).is_some());
        // The Companion and Headless keep their fixed server
        let (mut hard, mut fixed) = (Default::default(), Default::default());
        apply_to(&file, true, &mut hard, &mut fixed);
        assert_eq!(
            fixed.get(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER).map(String::as_str),
            Some("desk.example.com:21116")
        );
        assert_eq!(preset_changes(&file, true, ""), None);
        let companion = InstallFile::parse("companion=Y\nserver=desk.example.com");
        assert_eq!(preset_changes(&companion, false, ""), None);
        assert_eq!(preset_changes(&InstallFile::parse("key=a2V5"), false, ""), None);
    }

    #[test]
    fn the_registration_carries_the_token_once() {
        let _lock = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let file = InstallFile::parse(
            "receiver=Y
server=rcv-test.example.com:21116
key=a2V5
token=tok-1
group=4
",
        );
        *FILE.lock().unwrap() = Some(file);
        assert!(takes_link_of("rcv-test.example.com"));
        assert!(!takes_link_of("other.example.com"));
        let mut body = json!({"device_id": "123456789"});
        crate::hbbs_http::neodesk::add_enrollment_fields(&mut body, &enrollment_fields());
        assert_eq!(body["token"], "tok-1");
        assert_eq!(body["group"], "4");
        assert!(body.get("admission").is_none());
        enrollment_answered("", "");
        assert_eq!(enrollment_fields().len(), 2, "no answer, no change");
        // Another computer waits to join with this ID (A280): the token
        // stays for the registration after an admin cleared that
        enrollment_answered("rejected", "id_taken");
        assert_eq!(enrollment_fields().len(), 2, "id_taken keeps the token");
        assert_eq!(install_file().unwrap().token, "tok-1");
        enrollment_answered("pending", "");
        assert!(enrollment_fields().is_empty());
        let mut body = json!({"device_id": "123456789"});
        crate::hbbs_http::neodesk::add_enrollment_fields(&mut body, &enrollment_fields());
        assert!(body.get("token").is_none(), "the token went again: {body}");
        let kept = install_file().unwrap();
        assert!(kept.companion);
        assert_eq!(kept.server, "rcv-test.example.com:21116");
        assert_eq!(kept.token, "");
        // Any other refusal uses the token up, as before
        assert!(!keeps_enrollment_secrets("rejected", "device_banned"));
        assert!(!keeps_enrollment_secrets("rejected", ""));
        assert!(!keeps_enrollment_secrets("pending", "id_taken"));
        assert!(keeps_enrollment_secrets("rejected", "id_taken"));

        // The offer after quick support enrolls with the admission
        *FILE.lock().unwrap() = Some(InstallFile::parse("receiver=Y
server=x
admission=3f9c"));
        let mut body = json!({});
        crate::hbbs_http::neodesk::add_enrollment_fields(&mut body, &enrollment_fields());
        assert_eq!(body["admission"], "3f9c");
        *FILE.lock().unwrap() = None;
    }

    /// The tests that change the process's policy run one at a time.
    pub(in crate::onboard) static POLICY_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn the_full_client_keeps_its_own_settings_and_names_the_rule() {
        let _allowed = crate::server_rights::test_granted(true);
        let _one = POLICY_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // The IPC tests replace the whole config meanwhile otherwise
        let _config = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Config::set_option("approve-mode".to_owned(), "password".to_owned());
        note_access_policy(None);
        apply_full_client_policy(&json!({"policies": {"connection": {"mode": "ask_always"},
            "security": {"allow_uninstall": false, "allowed_operators": ["anna"]}}}));
        // The person's own settings stay; only the rule is noted
        assert_eq!(Config::get_option("approve-mode"), "password");
        assert_eq!(Config::get_option(ORG_APPROVAL_OPTION), "ask_always");
        assert_eq!(unattended_policy().org.unwrap().operators, ["anna"]);
        // A device policy answered: the device counts as managed. Its server
        // stands for the callers only once it is allowed
        assert!(super::super::device_managed());
        assert!(super::super::server_stands_for_callers());
        assert!(super::super::server_stands_for_callers_in(&Config::get_options()));
        {
            let _open = crate::server_rights::test_granted(false);
            assert!(super::super::device_managed());
            assert!(!super::super::server_stands_for_callers());
            assert!(!super::super::server_stands_for_callers_in(&Config::get_options()));
        }
        let _allowed = crate::server_rights::test_granted(true);
        // Attended with the device's unattended access: the vouched path
        note_access_policy(Some(&json!({"unattended_enabled": true})));
        apply_full_client_policy(&json!({"policies": {"connection": {"mode": "attended"}}}));
        assert_eq!(Config::get_option(ORG_APPROVAL_OPTION), "vouched");
        assert_eq!(Config::get_option("approve-mode"), "password");
        // No device token any more: nothing applies
        forget_full_client_policy();
        assert_eq!(Config::get_option(ORG_APPROVAL_OPTION), "");
        assert_eq!(unattended_policy().org, None);
        assert!(!super::super::device_managed(), "no longer managed");
        note_access_policy(None);
        Config::set_option("approve-mode".to_owned(), "".to_owned());
    }

    #[test]
    fn the_policy_sets_the_way_in() {
        let _one = POLICY_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // The IPC tests replace the whole config meanwhile otherwise
        let _config = crate::ipc::device_key_tests::DEVICE_KEY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        note_access_policy(None);
        apply_policy(&json!({"policies": {"connection": {"mode": "ask_always"}, "security": {"allow_uninstall": false}}}));
        assert_eq!(applied(), Some(companion_policy::Resolved { allow_uninstall: false }));
        assert_eq!(removing_allowed(), Some(false), "a Companion no invite made follows at once");
        assert_eq!(Config::get_option("approve-mode"), "click");
        // Unattended for the organization: still the click, and no password;
        // a vouched caller skips the click in the connection itself
        note_access_policy(Some(&json!({"unattended_enabled": true, "schedule_enabled": true,
            "schedule_days": ["mon"], "schedule_start": "08:00", "schedule_end": "18:00",
            "schedule_timezone": "Europe/Berlin", "allowed_operators": ["anna"]})));
        apply_policy(&json!({"policies": {"connection": {"mode": "unattended"},
            "security": {"allow_uninstall": true, "allowed_operators": ["anna", "bert"]}}}));
        assert_eq!(applied(), Some(companion_policy::Resolved { allow_uninstall: true }));
        assert_eq!(Config::get_option("approve-mode"), "click");
        assert_eq!(Config::get_option("verification-method"), "use-temporary-password");
        // The rule gets the whole policy
        let policy = unattended_policy();
        let org = policy.org.unwrap();
        assert_eq!(org.mode.as_deref(), Some("unattended"));
        assert_eq!(org.operators, ["anna", "bert"]);
        let access = policy.access.unwrap().unwrap();
        assert_eq!(access.schedule_timezone, "Europe/Berlin");
        assert_eq!(access.allowed_operators, ["anna"]);
        note_access_policy(None);
        assert_eq!(unattended_policy().access, Some(None));
    }

    #[test]
    fn a_handed_link_reaches_the_running_companion() {
        // Serialize with the tests that flip this process to the installed
        // Companion: that switch rewrites the hand-off socket name (to the
        // Companion's), so a hand-off connect landing in that window reaches a
        // socket that does not exist and the link is lost (neodeskapp/neodesk-client#600).
        let _turn = crate::ipc::device_key_tests::lock();
        let postfix = format!("_qs_handoff_test_{}", std::process::id());
        let seen: std::sync::Arc<Mutex<Vec<String>>> = Default::default();
        let take: std::sync::Arc<dyn Fn(String) -> bool + Send + Sync> = {
            let seen = seen.clone();
            std::sync::Arc::new(move |link: String| {
                let ours = link.contains("support.example.com");
                seen.lock().unwrap().push(link);
                ours
            })
        };
        let runtime = hbb_common::tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        // Bind the listener before the hand-off runs, so the test does not
        // depend on the listener task winning a scheduling slice within the
        // retry budget: that race was the flake on a busy runner (#600).
        let incoming = runtime
            .block_on(crate::ipc::new_listener(&postfix))
            .expect("bind the hand-off listener");
        runtime.spawn(serve_handoff_connections(incoming, take));
        let link = "neodesk://support/support.example.com/K7Q2M9XD";
        let taken = runtime.block_on(async {
            for _ in 0..50 {
                if send_handoff(&postfix, link).await {
                    return true;
                }
                hbb_common::tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            false
        });
        assert!(taken, "the Companion did not take its own server's link");
        assert_eq!(seen.lock().unwrap().as_slice(), [link.to_owned()]);
        // Another server's link is declined: the quick support app goes on
        let other = "neodesk://support/other.example.com/K7Q2M9XD";
        assert!(!runtime.block_on(send_handoff(&postfix, other)));
        assert_eq!(seen.lock().unwrap().len(), 2);
        // Nobody listening: nothing is taken
        assert!(!runtime.block_on(send_handoff("_qs_handoff_nobody_listens", link)));
        runtime.shutdown_background();
    }
}
