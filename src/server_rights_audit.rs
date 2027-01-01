//! Tells the server when an administrator allows it to use full rights here,
//! or takes that back (server_rights.rs): a sealed record to
//! /api/audit/alarm, which waits with the other audit records
//! (server/audit_outbox.rs) while the server can't be reached or doesn't know
//! this computer yet (docs/hybrid-encryption.md in neodesk, Audit records).
//!
//! The server process sends it, as it has the sessions. On Linux and macOS a
//! command tells the root service first and then the server process. Where none
//! runs, the root service, or the command itself, leaves the record on the disk
//! for the next one (server/kept_records.rs).

use crate::server_rights::{OPEN, OPTION};
use hbb_common::config::{keys::OPTION_KEY, Config};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Mutex,
};

/// The types of the alarms that are none. A server takes them sealed only, and
/// one that doesn't know them refuses them.
const ALLOWED: i64 = 13;
const WITHDRAWN: i64 = 14;

/// The field of a waiting record with the key of the server it is about. It
/// is taken out before the record goes out ([`ready`]).
const ABOUT: &str = "about_server_key";

/// How many sessions the server reads.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const MAX_SESSIONS: usize = 50;

/// More connections than this are not followed.
const MAX_FOLLOWED: usize = 1000;

/// How an administrator did it.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    ServerPage,
    CommandLine,
    Installer,
}

/// How it was done, and by which account of the computer where that is known.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct By {
    way: Way,
    #[serde(default)]
    admin: Option<String>,
}

impl By {
    pub fn way(way: Way) -> Self {
        Self { way, admin: None }
    }

    /// The administrator who runs this process.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn this_process(way: Way) -> Self {
        Self { way, admin: crate::headless::invoking_user().filter(|admin| !admin.trim().is_empty()) }
    }

    /// The administrator whose command sets the server, such as `--join`. On
    /// Windows the window has a process of this kind do its joins.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn this_command() -> Self {
        #[cfg(windows)]
        if std::env::args().nth(1).as_deref() == Some(crate::onboard::companion_move::JOIN) {
            return Self::this_process(Way::ServerPage);
        }
        Self::this_process(Way::CommandLine)
    }

    /// For [`crate::server_rights::SET_BY`]. What has none there comes from a
    /// window with administrator rights.
    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    pub fn to_text(&self) -> String {
        json!(self).to_string()
    }

    pub fn from_text(text: &str) -> Self {
        serde_json::from_str(text).unwrap_or_else(|_| Self::way(Way::ServerPage))
    }

    /// `shown` ([`crate::server_rights::Shown::to_text`]) with this beside the
    /// server's fields, for the process that keeps the settings.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn beside(&self, shown: &str) -> String {
        match serde_json::from_str::<Value>(shown) {
            Ok(Value::Object(mut fields)) => {
                fields.insert("by".to_owned(), json!(self));
                Value::Object(fields).to_string()
            }
            _ => shown.to_owned(),
        }
    }

    /// What [`By::beside`] put there. Without it a command did it.
    pub fn of(shown: &str) -> Self {
        serde_json::from_str::<Value>(shown)
            .ok()
            .and_then(|fields| serde_json::from_value(fields.get("by")?.clone()).ok())
            .unwrap_or_else(|| Self::way(Way::CommandLine))
    }
}

fn allowed() -> bool {
    Config::get_option(OPTION) != OPEN && crate::server_rights::granted()
}

/// Runs `set`, which changes whether the server is allowed, and reports it when
/// it did: a command that is run again changes nothing.
pub fn reported(by: By, set: impl FnOnce()) {
    let before = allowed();
    set();
    match (before, allowed()) {
        (false, true) => report(ALLOWED, by, &Config::get_options(), None),
        (true, false) => report(WITHDRAWN, by, &Config::get_options(), None),
        _ => {}
    }
}

/// Runs `set`, with which `--leave-server` takes the note back, and reports it
/// when the server had full rights here and has none after it. The note alone
/// doesn't say that: the installer's file or the build can fix the server.
pub fn withdrawn(set: impl FnOnce()) {
    let file = leaving_file();
    let before = crate::server_rights::granted();
    set();
    if before && (file.is_some() || !crate::server_rights::granted()) {
        report(WITHDRAWN, By::way(Way::CommandLine), &Config::get_options(), file);
    }
}

/// The ID of the record when the server is fixed by Desktop's install-time file,
/// which the command removes next. The root service and the person's server
/// process have the same one: when only root can read the file, the service
/// alone knows that the server had rights. So both report it, and the server
/// stores it once.
fn leaving_file() -> Option<String> {
    #[cfg(test)]
    if let Some(file) = TEST_LEAVING_FILE.with(|file| file.borrow().clone()) {
        return Some(file);
    }
    #[cfg(target_os = "linux")]
    if crate::onboard::companion::desktop_file_fixes_server() {
        let modified = std::fs::metadata(crate::headless::install_file_path()).and_then(|file| file.modified());
        let since = modified.ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        return Some(record_id(&["left", Config::get_option(OPTION_KEY).trim(), &since.as_nanos().to_string()]));
    }
    None
}

/// An ID that is the same wherever the record is about `parts`.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn record_id(parts: &[&str]) -> String {
    use hbb_common::sha2::{Digest, Sha256};
    let of = format!("NeoDesk server rights\n{}", parts.join("\n"));
    hex::encode(&Sha256::digest(of.as_bytes())[..16])
}

/// An administrator sets the server in `options`, by a join or by hand, and
/// `allows` it or not. The caller stores them right after, and waits for nothing
/// before that, so the record goes out when they are there.
pub fn set_in(options: &HashMap<String, String>, by: By, allows: bool) {
    let key = options.get(OPTION_KEY).map_or("", |key| key.trim());
    let before = allowed() && Config::get_option(OPTION_KEY).trim() == key;
    // Another server that was allowed until now is left and hears nothing
    if !key.is_empty() && before != allows {
        report(if allows { ALLOWED } else { WITHDRAWN }, by, options, None);
    }
}

/// Runs `set`, with which an install notes whether the server is allowed:
/// that of the settings it took over (`taken`), or the one its file fixes. An
/// install over another one, whose settings stay, changes nothing.
pub fn installed(taken: bool, set: impl FnOnce()) {
    let new = taken || Config::get_option(OPTION).is_empty() && !Config::get_key_confirmed();
    set();
    if new && crate::server_rights::granted() {
        report(ALLOWED, By::way(Way::Installer), &Config::get_options(), None);
    }
}

/// A new install took the server its rights ([`crate::server_rights::withdraw_for_new_install`]).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn withdrawn_by_install() {
    report(WITHDRAWN, By::way(Way::Installer), &Config::get_options(), None);
}

/// Runs `note`, with which a start notes the server that is set, and reports a
/// server that an install allowed without a step of its own that could: the one
/// its file or the build fixes, or the one of an administrator's profile it took
/// over. Only at the first start of a service that was never enrolled. The
/// confirmed key of a profile is that of the person's app.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn first_start(note: impl FnOnce()) {
    use crate::server_rights::{fixed_by_install, granted, installed, NEW_SERVICE, NEW_WITH_PROFILE};
    let new = Config::get_option(NEW_SERVICE);
    // The package of a new install has noted already that nobody allowed one
    let first = !new.is_empty() || Config::get_option(OPTION).is_empty();
    note();
    if !new.is_empty() {
        Config::set_option(NEW_SERVICE.to_owned(), String::new());
    }
    let with_profile = new == NEW_WITH_PROFILE;
    let enrolled = !with_profile && (Config::get_key_confirmed() || crate::hbbs_http::neodesk::enrollment_approved());
    let by_install = installed() && (with_profile || fixed_by_install()) && granted();
    // Headless gets its server by a command, which is reported
    if first && !enrolled && by_install && !crate::headless::ENABLED {
        report(ALLOWED, By::way(Way::Installer), &Config::get_options(), None);
    }
}

/// `--enroll` of NeoDesk Headless allows the server in the install-time file,
/// which the server process finds at its start. The command can't say so
/// itself: on Windows it has neither the service's settings nor its key.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn enrolled() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !crate::headless::ENABLED || !crate::is_server() {
        return;
    }
    ONCE.call_once(|| {
        if let Some(nonce) = crate::onboard::companion::install_file().and_then(|file| enrollment(&file)) {
            if Config::get_option(OPTION) != Config::get_option(OPTION_KEY) {
                report(ALLOWED, By::way(Way::CommandLine), &Config::get_options(), Some(nonce));
            }
        }
    });
}

/// The ID of the record for the `--enroll` that wrote `file`, None once the
/// server has answered it, which uses up the token. The same after each start
/// until then, so the server stores it once.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn enrollment(file: &crate::onboard::install_file::InstallFile) -> Option<String> {
    let token = file.token.trim();
    (!token.is_empty()).then(|| record_id(&["enrolled", file.key.trim(), token]))
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn report(_typ: i64, _by: By, _options: &HashMap<String, String>, _nonce: Option<String>) {}

/// `options`: the ones with the server it is about. `nonce`: the record's ID,
/// None for a new one. With an ID it can come from both processes.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn report(typ: i64, by: By, options: &HashMap<String, String>, nonce: Option<String>) {
    #[cfg(test)]
    TEST_ASKED.lock().unwrap().push((typ, options.get(OPTION_KEY).cloned().unwrap_or_default()));
    // The step of an installer can come before the service is there
    if by.way != Way::Installer && !crate::server_rights::installed() {
        return;
    }
    #[cfg(test)]
    TEST_REPORTED.with(|reported| reported.borrow_mut().extend(record(typ, &by, options, nonce, Some(sessions()))));
    #[cfg(not(test))]
    if crate::is_server() {
        let Some((url, body)) = record(typ, &by, options, nonce, Some(sessions())) else {
            return;
        };
        match hbb_common::tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if let Err(err) = crate::server::audit_outbox::post_kept(url, body).await {
                        hbb_common::log::error!("The server doesn't hear of its rights here: {err}");
                    }
                });
            }
            Err(err) => hbb_common::log::error!("The server doesn't hear of its rights here: {err}"),
        }
    } else if crate::platform::is_root() && (by.way == Way::Installer || nonce.is_some() || !crate::ipc::command::server_runs()) {
        if let Some((url, body)) = record(typ, &by, options, nonce, None) {
            if let Err(err) = crate::server::kept_records::leave(url, body) {
                hbb_common::log::error!("The server doesn't hear of its rights here: {err}");
            }
        }
    }
}

/// The record and where it goes, None without a server. `sessions`: the ones
/// that run, None where this process can't know.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn record(
    typ: i64,
    by: &By,
    options: &HashMap<String, String>,
    nonce: Option<String>,
    sessions: Option<Vec<Value>>,
) -> Option<(String, Value)> {
    let get = |name: &str| options.get(name).cloned().unwrap_or_default();
    let url = crate::get_audit_server(get("api-server"), get("custom-rendezvous-server"), "alarm".to_owned());
    if url.is_empty() {
        return None;
    }
    let mut info = json!({
        "at": chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "way": by.way,
    });
    if let Some(admin) = &by.admin {
        info["admin"] = json!(admin);
    }
    if let Some(sessions) = sessions {
        info["sessions"] = json!(sessions);
    }
    crate::server::audit_outbox::clip_texts(&mut info, crate::server::audit_outbox::MAX_NAME);
    let body = json!({
        "id": Config::get_id(),
        "uuid": crate::encode64(hbb_common::get_uuid()),
        "typ": typ,
        "info": info.to_string(),
        "nonce": nonce.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        ABOUT: get(OPTION_KEY).trim(),
    });
    Some((url, body))
}

/// Whether `record` is one of these, which go sealed or not at all.
pub fn is_report(record: &Value) -> bool {
    [ALLOWED, WITHDRAWN].iter().any(|typ| record["typ"] == json!(typ))
}

/// Makes a record of these ready to go out, and leaves any other as it is. The
/// computer may have got another ID since, when it was enrolled. False when it
/// has another server by now: that one never hears of it, also at the same
/// address.
pub fn ready(record: &mut Value) -> bool {
    if !is_report(record) {
        return true;
    }
    let about = record.as_object_mut().and_then(|fields| fields.remove(ABOUT));
    record["id"] = json!(Config::get_id());
    let now = Config::get_option(OPTION_KEY);
    // Without a server it waits
    now.trim().is_empty() || about.as_ref().and_then(Value::as_str) == Some(now.trim())
}

/// What the records of connections said of each: the server's reference and the
/// ID of the other computer.
#[derive(Default)]
struct Told {
    reference: String,
    peer_id: String,
}

static CONNECTIONS: Mutex<BTreeMap<i64, Told>> = Mutex::new(BTreeMap::new());

/// Notes what `record`, on its way to `url`, says of its connection.
pub fn note_connection(url: &str, record: &Value) {
    let Some(conn_id) = record["conn_id"].as_i64().filter(|_| url.ends_with("/audit/conn")) else {
        return;
    };
    let mut connections = CONNECTIONS.lock().unwrap();
    if record["action"] == "close" {
        connections.remove(&conn_id);
        return;
    }
    let told = connections.entry(conn_id).or_default();
    if let Some(reference) = record["conn_audit_ref"].as_str() {
        told.reference = reference.to_owned();
    }
    if let Some(peer_id) = record["peer"][0].as_str() {
        told.peer_id = peer_id.to_owned();
    }
    if connections.len() > MAX_FOLLOWED {
        connections.pop_first();
    }
}

/// The sessions that run now. Whose they are the server knows better.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn sessions() -> Vec<Value> {
    let running: Vec<i32> = crate::server::AUTHED_CONNS.lock().unwrap().iter().map(|conn| conn.conn_id).collect();
    running_sessions(&running)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn running_sessions(running: &[i32]) -> Vec<Value> {
    let connections = CONNECTIONS.lock().unwrap();
    let session = |conn_id: &i32| {
        let mut session = json!({ "conn_id": conn_id });
        if let Some(told) = connections.get(&i64::from(*conn_id)) {
            for (name, value) in [("conn_audit_ref", &told.reference), ("peer_id", &told.peer_id)] {
                if !value.is_empty() {
                    session[name] = json!(value);
                }
            }
        }
        session
    };
    running.iter().take(MAX_SESSIONS).map(session).collect()
}

/// Says for this thread's tests that the server is fixed by Desktop's file,
/// whose record has this ID, until the guard drops.
#[cfg(test)]
pub fn test_leaving_file(id: &str) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_LEAVING_FILE.with(|file| *file.borrow_mut() = None);
        }
    }
    TEST_LEAVING_FILE.with(|file| *file.borrow_mut() = Some(id.to_owned()));
    Reset
}

#[cfg(test)]
thread_local! {
    static TEST_LEAVING_FILE: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
    static TEST_REPORTED: std::cell::RefCell<Vec<(String, Value)>> = std::cell::RefCell::new(Vec::new());
}

/// Every report of this process, also of an IPC server's thread and where
/// NeoDesk isn't installed: its type and the server's key.
#[cfg(test)]
static TEST_ASKED: Mutex<Vec<(i64, String)>> = Mutex::new(Vec::new());

/// The types of the reports about the server with `key` since the last call.
#[cfg(test)]
pub fn take_test_asked(key: &str) -> Vec<i64> {
    let mut asked = TEST_ASKED.lock().unwrap();
    let (about, others): (Vec<_>, _) = asked.drain(..).partition(|(_, of)| of == key);
    *asked = others;
    about.into_iter().map(|(typ, _)| typ).collect()
}

/// What this thread reported since the last call, and where it goes.
#[cfg(test)]
pub fn take_test_reported() -> Vec<(String, Value)> {
    TEST_REPORTED.with(|reported| std::mem::take(&mut *reported.borrow_mut()))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use hbb_common::config::LocalConfig;
    use crate::ipc::command::{write, Change};
    use crate::server_rights::{
        allow, allow_installed, note_import, settle_before_join, test_fixed, test_installed, withdraw,
        withdraw_for_new_install, Shown, NEW_BY_PACKAGE, NEW_SERVICE, NEW_WITH_PROFILE,
    };

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const OTHER_KEY: &str = "Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";
    const ALARM: &str = "https://desk.example/api/audit/alarm";

    fn with_server(key: &str) {
        for (name, value) in [
            ("custom-rendezvous-server", "desk.example"),
            ("api-server", "https://desk.example"),
            (OPTION_KEY, key),
            (OPTION, OPEN),
        ] {
            Config::set_option(name.to_owned(), value.to_owned());
        }
    }

    /// The one record since the last call: its type and `info`.
    fn told() -> (i64, Value) {
        let mut reported = take_test_reported();
        assert_eq!(reported.len(), 1, "{reported:?}");
        let (url, body) = reported.remove(0);
        assert_eq!(url, ALARM);
        assert!(body["nonce"].as_str().is_some_and(|nonce| !nonce.is_empty()));
        (body["typ"].as_i64().unwrap(), serde_json::from_str(body["info"].as_str().unwrap()).unwrap())
    }

    #[test]
    fn the_server_hears_how_it_was_allowed_and_withdrawn() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _installed = test_installed(true);
        with_server(KEY);
        take_test_reported();

        let shown = Shown::of(&Config::get_options()).unwrap().to_text();
        let by = By { way: Way::ServerPage, admin: Some("ada".to_owned()) };
        assert!(allow(&by.beside(&shown)));
        let (typ, info) = told();
        assert_eq!((typ, &info["way"], &info["admin"]), (13, &json!("server_page"), &json!("ada")));
        assert!(chrono::DateTime::parse_from_rfc3339(info["at"].as_str().unwrap()).is_ok());
        // Again, and for a server that isn't the one that is set
        assert!(allow(&by.beside(&shown)));
        assert!(!allow(&shown.replace(KEY, OTHER_KEY)));
        assert!(take_test_reported().is_empty());

        withdraw();
        let (typ, info) = told();
        assert_eq!((typ, &info["way"], info.get("admin")), (14, &json!("command_line"), None));
        withdraw();
        assert!(take_test_reported().is_empty());

        assert!(allow(&shown));
        assert_eq!(told().1["way"], "command_line");
        withdraw_for_new_install(false);
        assert_eq!((told().1)["way"], "installer");
        Config::set_option(NEW_SERVICE.to_owned(), String::new());
        allow_installed(KEY);
        let (typ, info) = told();
        assert_eq!((typ, &info["way"]), (13, &json!("installer")));
    }

    /// `--join` hands its options over this way, also to the running service.
    #[test]
    fn a_join_that_allows_the_server_is_reported() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _installed = test_installed(true);
        with_server("");
        take_test_reported();
        let join = |api: &str, key: &str, vouched: bool| {
            let changes = [("custom-rendezvous-server", "desk.example"), ("api-server", api), (OPTION_KEY, key)];
            write(&Change::Join(changes.map(|(name, value)| (name.to_owned(), value.to_owned())).into(), vouched)).unwrap();
        };
        // Over plain HTTP it waits for the administrator's word
        join("https://desk.example", KEY, false);
        assert!(take_test_reported().is_empty());
        join("https://desk.example", KEY, true);
        let (typ, info) = told();
        assert_eq!((typ, &info["way"]), (13, &json!("command_line")));
        assert_eq!(Config::get_option(crate::server_rights::SET_BY), "");
        join("https://desk.example", KEY, true);
        assert!(take_test_reported().is_empty());

        // Another server, which hears of itself only
        join("https://new.example", OTHER_KEY, true);
        let (url, mut record) = take_test_reported().remove(0);
        assert_eq!((url.as_str(), &record["typ"]), ("https://new.example/api/audit/alarm", &json!(13)));
        assert!(ready(&mut record));
        // The same one by an address nobody vouched for loses it
        join("http://other.example", OTHER_KEY, false);
        let reported = take_test_reported();
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].1["typ"], 14);
    }

    /// Once at the install, whichever step allows the server, and never at a
    /// start: nobody decides anything there.
    #[test]
    fn an_install_is_reported_once_and_a_first_start_never() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _installed = test_installed(true);
        with_server(KEY);
        Config::set_option(OPTION.to_owned(), String::new());
        take_test_reported();
        settle_before_join();
        assert_eq!(Config::get_option(OPTION), KEY);
        assert!(take_test_reported().is_empty());

        // The profile already has the note, as the installer set it there
        note_import(true, true);
        allow_installed(KEY);
        settle_before_join();
        assert_eq!(told().1["way"], "installer");
        // An install over it, whose settings stay, and a profile of a person
        note_import(true, false);
        note_import(false, true);
        assert!(take_test_reported().is_empty());
        // The first install of an app that brings its server without a profile
        for enrolled in [true, false] {
            Config::set_option(OPTION.to_owned(), String::new());
            Config::set_key_confirmed(enrolled);
            note_import(true, false);
            assert_eq!(take_test_reported().len(), usize::from(!enrolled));
        }
    }

    /// Puts the status of the enrollment back as another test left it.
    struct EnrollmentStatus(String);

    impl EnrollmentStatus {
        const NAME: &'static str = "neodesk-enrollment-status";

        fn keep() -> Self {
            Self(LocalConfig::get_option(Self::NAME))
        }

        fn set(status: &str) {
            LocalConfig::set_option(Self::NAME.to_owned(), status.to_owned());
        }
    }

    impl Drop for EnrollmentStatus {
        fn drop(&mut self) {
            Self::set(&self.0);
        }
    }

    /// What an install decided and no step of it could say is told at the first
    /// start of all, once.
    #[test]
    fn the_first_start_tells_what_the_install_decided() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _installed = test_installed(true);
        let _status = EnrollmentStatus::keep();
        // Whether the installer fixes the server, the mark of the install, the
        // note, whether a server confirmed the key and approved the enrollment,
        // and whether it is told
        for (fixed, new, note, confirmed, approved, tells) in [
            // The MSI, and a Mac without a profile
            (true, "", "", false, false, true),
            // A Linux package
            (true, NEW_BY_PACKAGE, OPEN, false, false, true),
            // An administrator's profile, whose app was enrolled, and a person's
            (false, NEW_WITH_PROFILE, "", true, false, true),
            (false, NEW_WITH_PROFILE, OPEN, true, false, false),
            (true, NEW_WITH_PROFILE, OPEN, true, false, true),
            // A new version on a computer that has been running
            (true, "", "", true, false, false),
            (false, "", "", true, false, false),
            (false, "", "", false, false, false),
            // Approved, before a server confirmed the key
            (true, "", "", false, true, false),
            (true, NEW_BY_PACKAGE, OPEN, false, true, false),
            // It has a note
            (true, "", KEY, false, false, false),
            (true, "", OPEN, false, false, false),
            // A package installed again over the settings of an enrolled one, and one
            // whose server nobody fixed
            (true, NEW_BY_PACKAGE, OPEN, true, false, false),
            (false, NEW_BY_PACKAGE, OPEN, false, false, false),
        ] {
            let case = format!("fixed {fixed}, {new:?}, note {note:?}, confirmed {confirmed}, approved {approved}");
            with_server(KEY);
            Config::set_option(OPTION.to_owned(), note.to_owned());
            Config::set_option(NEW_SERVICE.to_owned(), new.to_owned());
            Config::set_key_confirmed(confirmed);
            EnrollmentStatus::set(if approved { "approved" } else { "" });
            take_test_reported();
            let _fixed = fixed.then(test_fixed);
            settle_before_join();
            let first = take_test_reported();
            assert_eq!(first.len(), usize::from(tells), "{case}");
            for (_, body) in first {
                assert_eq!(body["typ"], 13, "{case}");
                assert!(body["info"].as_str().unwrap().contains(r#""way":"installer""#), "{case}");
            }
            settle_before_join();
            assert!(take_test_reported().is_empty(), "{case}: the second start");
        }
        // A copy that isn't installed, of a build that has its server
        let (_installed, _fixed) = (test_installed(false), test_fixed());
        Config::set_option(OPTION.to_owned(), String::new());
        Config::set_key_confirmed(false);
        EnrollmentStatus::set("");
        settle_before_join();
        assert!(take_test_reported().is_empty());
    }

    /// `--leave-server` is told when the server had full rights and loses them,
    /// whatever gave it them.
    #[test]
    fn leaving_is_told_when_the_servers_rights_end() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _installed = test_installed(true);
        // The note, whether something fixes the server, whether that is Desktop's
        // file, which goes, and whether it is told
        for (note, fixed, file, tells) in [
            (KEY, false, false, true),
            // The installer named the server: a new package notes that nobody
            // allowed one
            (OPEN, true, true, true),
            // A root --join leaves both
            (KEY, true, true, true),
            // The build fixes it, so it keeps its rights
            (OPEN, true, false, false),
            (KEY, true, false, false),
            // It had none, also where the person can't read the file
            (OPEN, false, false, false),
        ] {
            let case = format!("note {note:?}, fixed {fixed}, by the file {file}");
            with_server(KEY);
            Config::set_option(OPTION.to_owned(), note.to_owned());
            take_test_reported();
            let _fixed = fixed.then(test_fixed);
            let _file = file.then(|| test_leaving_file("the file's"));
            withdraw();
            let reported = take_test_reported();
            assert_eq!(reported.len(), usize::from(tells), "{case}");
            for (_, body) in reported {
                assert_eq!(body["typ"], 14, "{case}");
                assert!(body["info"].as_str().unwrap().contains(r#""way":"command_line""#), "{case}");
                // Both processes say it with the one ID
                assert_eq!(body["nonce"] == "the file's", file, "{case}");
            }
            assert_eq!(Config::get_option(OPTION), OPEN, "{case}");
        }
        assert_eq!(record_id(&["left", KEY, "1"]), record_id(&["left", KEY, "1"]));
        assert_ne!(record_id(&["left", KEY, "1"]), record_id(&["left", KEY, "2"]));
    }

    /// A new package takes the server its rights, but not one the build fixes.
    #[test]
    fn a_new_package_tells_only_of_rights_that_end() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        // The package runs this before its service is there
        let _installed = test_installed(false);
        for (fixed, file_went, note, tells) in [
            (false, false, KEY, true),
            (false, false, "", false),
            (true, false, KEY, false),
            (true, false, "", false),
            (true, true, "", true),
        ] {
            with_server(KEY);
            Config::set_option(OPTION.to_owned(), note.to_owned());
            take_test_reported();
            let _fixed = fixed.then(test_fixed);
            withdraw_for_new_install(file_went);
            let types: Vec<_> = take_test_reported().iter().map(|(_, body)| body["typ"].as_i64().unwrap()).collect();
            assert_eq!(types, if tells { vec![14] } else { vec![] }, "fixed {fixed}, file went {file_went}, {note:?}");
            assert_eq!(Config::get_option(OPTION), OPEN);
        }
    }

    #[test]
    fn an_enrollment_has_one_record_until_its_token_is_used_up() {
        let of = |text: &str| enrollment(&crate::onboard::install_file::InstallFile::parse(text));
        let fresh = of("server=desk.example\nkey=K\ntoken=one\n").unwrap();
        assert_eq!(of("server=desk.example\nkey=K\ntoken=one\n"), Some(fresh.clone()));
        assert_ne!(of("server=desk.example\nkey=K\ntoken=two\n"), Some(fresh));
        assert_eq!(of("server=desk.example\nkey=K\n"), None);
    }

    #[test]
    fn a_running_session_comes_with_the_servers_reference() {
        let (first, second) = (i32::MAX - 1512, i32::MAX - 1513);
        let conn = "https://desk.example/api/audit/conn";
        note_connection(conn, &json!({"conn_id": first, "action": "new", "conn_audit_ref": "ref-1"}));
        note_connection(conn, &json!({"conn_id": first, "peer": ["900200001", "Ada's PC"], "type": 0}));
        // The records of files and alarms have a conn_id, too
        note_connection("https://desk.example/api/audit/file", &json!({"conn_id": second, "conn_audit_ref": "no"}));
        assert_eq!(
            running_sessions(&[first, second]),
            [json!({"conn_id": first, "conn_audit_ref": "ref-1", "peer_id": "900200001"}), json!({"conn_id": second})]
        );
        note_connection(conn, &json!({"conn_id": first, "action": "close"}));
        assert_eq!(running_sessions(&[first]), [json!({"conn_id": first})]);
    }

    /// Another server can take the place of the allowed one at the same
    /// address, which the outbox can't tell by the record's URL.
    #[test]
    fn a_record_is_ready_only_for_the_server_it_is_about() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        with_server(KEY);
        let (_, waiting) = record(ALLOWED, &By::way(Way::Installer), &Config::get_options(), None, None).unwrap();
        let mut sent = waiting.clone();
        sent["id"] = json!("the one before it was enrolled");
        assert!(ready(&mut sent));
        assert_eq!(sent["id"], json!(Config::get_id()));
        assert!(!sent.to_string().contains(KEY), "{sent}");
        assert_eq!(sent["info"], waiting["info"]);

        Config::set_option(OPTION_KEY.to_owned(), OTHER_KEY.to_owned());
        assert!(!ready(&mut waiting.clone()));
        let mut other = json!({"typ": 12, "id": "1"});
        assert!(ready(&mut other));
        assert_eq!(other, json!({"typ": 12, "id": "1"}));
    }
}
