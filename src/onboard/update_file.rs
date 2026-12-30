//! The install-time file of an update on Windows, where the service's note
//! allows no server (server_rights.rs). At the start of the service it becomes
//! the file of a Companion that an invite made ([`InstallFile::invited`]): the
//! computer stays with its server, which waits for an administrator.
//!
//! Only a file with every sign of such an update ([`came_by_update`]); any
//! other one stays an administrator's word. The service's processes decide
//! when they read the file ([`waiting_instead`]), and write the new one once
//! their log is there ([`settle`]). A start that was cut short or couldn't
//! write it is made up for by the next one.
//!
//! The copy beside the service's settings has a line of its own at the top.
//! With it the file counts wherever an administrator puts it back.

// The tests of what decides run on every system
#![cfg_attr(not(windows), allow(dead_code, unused_imports))]

use super::{companion, install_file::InstallFile, OPTION_CONSOLE};
use hbb_common::{
    bail,
    chrono::{DateTime, Duration, Utc},
    config::{self, keys, Config},
    log, toml, ResultType,
};
use std::{path::Path, sync::Mutex};

/// The copy's name in the folder of the service's settings.
const KEPT: &str = "neodesk-install-from-update.txt";
const KEPT_LINE: &str = "# The file an update had added. An administrator can copy it back to the app's folder as neodesk-install.txt.\n";
/// What the update wrote into its log before it made the file.
const LOGGED: &str = "The update adds the Companion's install-time file to ";

/// The text of the file that this process took as one that waits.
static BEFORE: Mutex<Option<String>> = Mutex::new(None);

/// What there is to tell where the file came from.
#[derive(Clone)]
struct Found {
    /// The generic Companion build, installed by its setup program.
    by_setup: bool,
    /// The service's note of the server that is allowed.
    note: String,
    /// The server and key in the service's settings.
    server: String,
    key: String,
    /// The app's folder, the file's text there and when it was written.
    folder: String,
    text: String,
    written: DateTime<Utc>,
    /// The settings came from the folder of the app's old name, and it isn't as
    /// the app keeps one ([`Others::Same`]).
    others: bool,
    /// The service's own logs of its updates, none that others can change.
    logs: Vec<String>,
}

/// Whether an update made the file, and the note allows no server.
fn came_by_update(found: &Found) -> bool {
    let file = InstallFile::parse(&found.text);
    // A process that has read the file stores the settings without the values
    // the file fixes, so they can be missing there
    let same = |stored: &str, value: &str| stored.trim().is_empty() || stored.trim() == value;
    found.by_setup
        && found.note == crate::server_rights::OPEN
        && !file.server.is_empty()
        && !file.key.is_empty()
        && is_plain(&found.text)
        && same(&found.server, &file.server)
        && same(&found.key, &file.key)
        && (found.others
            || found.logs.iter().flat_map(|log| log.lines()).any(|line| {
                added_at(line, &found.folder).is_some_and(|at| in_that_run(found.written, at))
            }))
}

/// Whether `text` is line by line what an update writes, and nothing else.
fn is_plain(text: &str) -> bool {
    text == plain(&InstallFile::parse(text)).render()
}

/// The values an update wrote.
fn plain(file: &InstallFile) -> InstallFile {
    InstallFile {
        companion: true,
        server: file.server.clone(),
        key: file.key.clone(),
        api: file.api.clone(),
        console: file.console.clone(),
        ..Default::default()
    }
}

/// When the update that logged `line` added the file to `folder`.
fn added_at(line: &str, folder: &str) -> Option<DateTime<Utc>> {
    let (time, message) = info(line)?;
    let normal = |path: &str| path.trim().trim_end_matches('\\').to_lowercase();
    if normal(message.strip_prefix(LOGGED)?) != normal(folder) {
        return None;
    }
    let time = DateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S%.f %:z").ok()?;
    Some(time.with_timezone(&Utc))
}

/// The time and the message of a log's `line` of information.
fn info(line: &str) -> Option<(&str, &str)> {
    let (time, rest) = line.strip_prefix('[')?.split_once("] ")?;
    let (_, message) = rest.strip_prefix("INFO [")?.split_once("] ")?;
    Some((time, message))
}

/// Whether a file `written` then is the one of the update that logged `at`.
/// The update writes the file right after the line and copies it later, which
/// keeps that time: seconds are for a slow disk. A file's time comes from a
/// coarser clock than the log's and can be some milliseconds behind.
fn in_that_run(written: DateTime<Utc>, at: DateTime<Utc>) -> bool {
    written >= at - Duration::seconds(1) && written <= at + Duration::seconds(10)
}

/// The file with `text` as that of a Companion that waits, when it came by an
/// update and this process is one of the service's.
#[cfg(windows)]
pub(super) fn waiting_instead(text: &str) -> Option<InstallFile> {
    if !service_process() || !came_by_update(&find(text)?) {
        return None;
    }
    *BEFORE.lock().unwrap() = Some(text.to_owned());
    Some(waiting(&InstallFile::parse(text)))
}

/// `file` as an invite's: a number of its own and no key.
fn waiting(file: &InstallFile) -> InstallFile {
    InstallFile { invited: uuid::Uuid::new_v4().simple().to_string(), key: String::new(), ..plain(file) }
}

#[cfg(windows)]
fn service_process() -> bool {
    matches!(std::env::args().nth(1).as_deref(), Some("--service" | "--server")) && crate::platform::is_root()
}

#[cfg(windows)]
fn find(text: &str) -> Option<Found> {
    let mut note = Config::get_option_from_disk(crate::server_rights::OPTION);
    // Nearly every computer is done here, without a look at the logs
    if !is_plain(text) {
        return None;
    }
    let others = others_settings();
    if others != Others::No {
        note = crate::server_rights::OPEN.to_owned();
    }
    if note != crate::server_rights::OPEN {
        return None;
    }
    let path = install_file_path()?;
    Some(Found {
        // An install whose kind isn't known got no file from an update
        by_setup: crate::common::is_generic_support_client()
            && !crate::common::has_embedded_support_config()
            && crate::platform::windows::is_msi_installed().is_ok_and(|msi| !msi),
        note,
        others: others == Others::Same,
        server: Config::get_option_from_disk(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER),
        key: Config::get_option_from_disk(keys::OPTION_KEY),
        folder: path.parent()?.to_string_lossy().into_owned(),
        text: text.to_owned(),
        written: std::fs::metadata(&path).ok()?.modified().ok()?.into(),
        logs: update_logs(&Config::log_path().join("update")),
    })
}

#[cfg(windows)]
fn install_file_path() -> Option<std::path::PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join(super::install_file::FILE_NAME))
}

/// The logs in `folder`, when only the system and administrators can change
/// them, `folder` and the two folders above it, the last one the service's own.
#[cfg(windows)]
fn update_logs(folder: &Path) -> Vec<String> {
    use crate::platform::windows::admins_alone;
    if !folder.ancestors().take(3).all(|folder| admins_alone(folder).is_ok()) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|kind| kind == "log") && admins_alone(path).is_ok())
        .filter_map(|path| std::fs::read(path).ok())
        .map(|log| String::from_utf8_lossy(&log).into_owned())
        .collect()
}

/// The file beside the service's settings that says [`settle_settings`] is done,
/// and what it found. Not one of the settings, which can come from the folder of
/// the app's old name.
const SETTLED: &str = "settings-settled.txt";

/// Whether the service took its settings from a folder of the app's old name
/// that isn't as the app keeps one. They count as a person's profile then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Others {
    No,
    /// A log says that it took settings, and that folder isn't there.
    Logged,
    /// Such a folder has the service's own key pair.
    Same,
}

/// [`others_settings`], as a yes or no.
#[cfg(windows)]
pub fn has_others_settings() -> bool {
    others_settings() != Others::No
}

/// Asked until [`settle_settings`] is done.
#[cfg(windows)]
fn others_settings() -> Others {
    let name = crate::get_app_name();
    let Some(old_name) = config::app_rename::old_app_name(&name) else {
        return Others::No;
    };
    match Config::log_path().parent() {
        Some(root) if root.join(SETTLED).symlink_metadata().is_err() => {
            others_settings_in(root, old_name, &Config::file())
        }
        _ => Others::No,
    }
}

/// [`others_settings`] for the service's folder `root` and its file `own` with
/// the key pair.
#[cfg(windows)]
fn others_settings_in(root: &Path, old_name: &str, own: &Path) -> Others {
    let (old, name) = (root.with_file_name(old_name), old_name.to_owned());
    // A program that uses the folder can keep this from ending
    let (done, looked) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(kept(&old, &name)));
    let same = match looked.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok(Kept::AsMade) => return Others::No,
        Ok(Kept::Changed(text)) => std::fs::read_to_string(own).is_ok_and(|own| same_key_pair(&own, &text)),
        _ => false,
    };
    if same {
        Others::Same
    } else if first_logs(&root.join("log")).iter().any(|log| took_config_of(log, old_name)) {
        Others::Logged
    } else {
        Others::No
    }
}

/// Whether the settings files `own` and `other` have the same key pair.
fn same_key_pair(own: &str, other: &str) -> bool {
    let key_pair = |text: &str| -> Option<toml::Value> {
        let pair = text.parse::<toml::Table>().ok()?.remove("key_pair")?;
        let whole = pair.as_array()?.iter().all(|key| key.as_array().is_some_and(|key| !key.is_empty()));
        whole.then_some(pair)
    };
    key_pair(own).is_some_and(|own| Some(own) == key_pair(other))
}

/// What the folder of the app's old name holds.
#[cfg(windows)]
enum Kept {
    /// Settings, the system's and administrators' alone.
    AsMade,
    /// Something else, with the text of the settings file there.
    Changed(String),
    /// No settings.
    Without,
}

#[cfg(windows)]
fn kept(old: &Path, old_name: &str) -> Kept {
    use crate::platform::windows::admins_alone;
    use std::{io::Read, os::windows::fs::OpenOptionsExt};
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const MOST: u64 = 1024 * 1024;
    let config = old.join("config");
    let file = config.join(format!("{old_name}.toml"));
    let mut alone = true;
    // From the top, so nothing is looked up through a link
    for (path, folder) in [(old, true), (config.as_path(), true), (file.as_path(), false)] {
        match path.symlink_metadata() {
            Ok(found) if found.is_dir() == folder && !found.is_symlink() => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Kept::Without,
            _ => return Kept::Changed(String::new()),
        }
        alone = alone && admins_alone(path).is_ok();
    }
    if alone {
        return Kept::AsMade;
    }
    let mut text = Vec::new();
    if let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(OPEN_REPARSE_POINT).open(&file) {
        file.take(MOST).read_to_end(&mut text).ok();
    }
    Kept::Changed(String::from_utf8_lossy(&text).into_owned())
}

/// The first lines of each log in the service's log folder `logs` and the
/// folders in it: what a process did with the settings stands there.
#[cfg(windows)]
fn first_logs(logs: &Path) -> Vec<String> {
    use crate::platform::windows::admins_alone;
    use std::io::Read;
    const FIRST: u64 = 64 * 1024;
    if !logs.ancestors().take(2).all(|folder| admins_alone(folder).is_ok()) {
        return Vec::new();
    }
    let entries = |folder: &Path| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(folder).map_or(Vec::new(), |all| all.flatten().map(|entry| entry.path()).collect())
    };
    let (folders, files): (Vec<_>, Vec<_>) = entries(logs).into_iter().partition(|path| path.is_dir());
    files
        .into_iter()
        .chain(folders.iter().flat_map(|folder| entries(folder)))
        .filter(|path| path.extension().is_some_and(|kind| kind == "log"))
        .filter_map(|path| {
            let mut text = Vec::new();
            std::fs::File::open(path).ok()?.take(FIRST).read_to_end(&mut text).ok()?;
            Some(String::from_utf8_lossy(&text).into_owned())
        })
        .collect()
}

/// Whether `log` says that the service took the settings of the app `old_name`
/// (hbb_common config/service_dir.rs).
fn took_config_of(log: &str, old_name: &str) -> bool {
    let line = format!("The service took the config of {old_name}");
    log.lines().filter_map(info).any(|(_, message)| message.trim_end() == line)
}

/// Once, at the start of the service, before anything goes online: settings that
/// count as a person's profile ([`has_others_settings`]) stay as an install
/// takes one over.
#[cfg(windows)]
pub fn settle_settings() {
    if !service_process() || config::app_rename::old_app_name(&crate::get_app_name()).is_none() {
        return;
    }
    if let Some(root) = Config::log_path().parent() {
        settle_settings_in(&root.join(SETTLED), has_others_settings);
    }
}

/// [`settle_settings`] with its file `done`, which comes last.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn settle_settings_in(done: &Path, others: impl FnOnce() -> bool) {
    if done.symlink_metadata().is_ok() {
        return;
    }
    let others = others();
    if others {
        leave_as_a_profile();
        if Config::get_option_from_disk(crate::server_rights::OPTION) != crate::server_rights::OPEN {
            log::error!("The settings can't be written, the next start tries it again");
            return;
        }
        log::info!("The service keeps its settings like those of a person's profile: the server of this computer waits for an administrator to allow it");
    }
    let found = if others { "Settings kept like those of a person's profile" } else { "Settings kept" };
    if let Err(err) = std::fs::write(done, format!("{found}\n{}\n", crate::VERSION)) {
        log::error!("{} can't be written: {err}", done.display());
    }
}

/// Leaves of the service's settings what an install takes from the profile of a
/// person who is no administrator (settings_lock.rs leave_locked): the server,
/// the ID, the key, the open settings and what only narrows access.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn leave_as_a_profile() {
    /// The device audit file only adds a record.
    const AUDIT_FILE: &str = "nd-audit-file";
    use crate::settings_lock::{leave_locked, profile_proxy, ProfileProxy};
    crate::hbbs_http::sync::handle_no_strategy();
    let mut options = Config::get_options();
    let audit_file = options.get(AUDIT_FILE).filter(|value| *value == "Y").cloned();
    leave_locked(&mut options, &Default::default());
    if let Some(value) = audit_file {
        options.insert(AUDIT_FILE.to_owned(), value);
    }
    options.remove(super::OPTION_ORG_MANAGED);
    options.insert(crate::server_rights::OPTION.to_owned(), crate::server_rights::OPEN.to_owned());
    let proxy = Config::get_socks().map(|socks| socks.proxy).unwrap_or_default();
    if profile_proxy(&proxy, &options) == ProfileProxy::Stays {
        Config::set_socks(None);
    }
    Config::set_permanent_password("");
    Config::set_unlock_pin("");
    Config::clear_trusted_devices();
    // Last, as it says that the rest is done
    Config::set_options(options);
}

/// Writes the file anew that this process took as one that waits, before
/// anything goes online.
#[cfg(windows)]
pub fn settle() {
    let (Some(text), Some(file)) = (BEFORE.lock().unwrap().take(), companion::install_file()) else {
        return;
    };
    let kept = Config::file().with_file_name(KEPT);
    match replace(&text, &file, &kept, crate::platform::windows::write_companion_install_file) {
        Ok(()) => log::info!("The server of this computer waits for an administrator to allow it"),
        Err(err) => log::error!("The install-time file can't be written, the next start tries it again: {err}"),
    }
}

/// Writes `file` with `write` in the place of the one with `text`, which stays
/// as a copy at `kept`.
fn replace(text: &str, file: &InstallFile, kept: &Path, write: impl FnOnce(&str) -> ResultType<()>) -> ResultType<()> {
    // The computer stays with its server, whose values the settings can lack
    let before = InstallFile::parse(text);
    let server = [(keys::OPTION_CUSTOM_RENDEZVOUS_SERVER, &before.server), (keys::OPTION_KEY, &before.key)];
    for (name, value) in server.into_iter().chain([(keys::OPTION_API_SERVER, &before.api), (OPTION_CONSOLE, &before.console)]) {
        if Config::get_option(name).trim().is_empty() {
            Config::set_option(name.to_owned(), value.clone());
        }
    }
    if server.iter().any(|(name, value)| Config::get_option_from_disk(name).trim() != value.as_str()) {
        bail!("the settings don't have its server");
    }
    std::fs::write(kept, format!("{KEPT_LINE}{text}"))?;
    // As the service keeps it from then on
    write(&companion::following(file, Config::get_option).unwrap_or_else(|| file.clone()).render())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_rights::{granted, test_installed, OPEN, OPTION};

    const FOLDER: &str = r"C:\Program Files\NeoDesk Companion";
    const TEXT: &str = "companion=Y\nserver=desk.example.com\nkey=a2V5PQ==\napi=https://desk.example.com\nconsole=https://desk.example.com\n";

    fn time(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc)
    }

    fn line(at: &str, folder: &str) -> String {
        format!("[{at}] INFO [src\\platform\\windows.rs:4902] {LOGGED}{folder}\n")
    }

    /// A file with every sign: another update ran before that one.
    fn found() -> Found {
        Found {
            by_setup: true,
            note: OPEN.to_owned(),
            server: "desk.example.com".to_owned(),
            key: "a2V5PQ==".to_owned(),
            folder: FOLDER.to_owned(),
            text: TEXT.to_owned(),
            written: time("2026-12-20T09:11:13Z"),
            others: false,
            logs: vec![
                line("2026-12-10 10:00:00.000000 +01:00", FOLDER),
                format!(
                    "[2026-12-20 10:11:12.100000 +01:00] DEBUG [src\\core_main.rs:1] start\n{}[2026-12-20 10:11:40.000000 +01:00] INFO [src\\core_main.rs:2] end\n",
                    line("2026-12-20 10:11:12.123456 +01:00", FOLDER)
                ),
            ],
        }
    }

    /// `change` takes one sign away, and the file stays.
    #[track_caller]
    fn stays(change: impl FnOnce(&mut Found)) {
        let mut found = found();
        assert!(came_by_update(&found));
        change(&mut found);
        assert!(!came_by_update(&found));
    }

    #[test]
    fn a_file_of_another_kind_of_install_stays() {
        stays(|found| found.by_setup = false);
    }

    #[test]
    fn a_file_stays_when_the_note_names_a_server_or_nothing() {
        for note in ["a2V5PQ==", "b3RoZXI=", ""] {
            stays(|found| found.note = note.to_owned());
        }
    }

    #[test]
    fn a_file_with_other_lines_than_an_update_writes_stays() {
        for more in ["invited=17", "token=t", "group=12", "admission=a", "shell-user=ops", "allow-root-shell=Y", "product=desktop", "# note"] {
            stays(|found| found.text.push_str(&format!("{more}\n")));
        }
        for less in ["companion=Y\n", "key=a2V5PQ==\n", "server=desk.example.com\n"] {
            stays(|found| found.text = TEXT.replace(less, ""));
        }
        stays(|found| found.text = TEXT.replace('\n', "\r\n"));
        // The copy that was kept, put back
        stays(|found| found.text = format!("{KEPT_LINE}{TEXT}"));
        assert_eq!(InstallFile::parse(&format!("{KEPT_LINE}{TEXT}")), InstallFile::parse(TEXT));
    }

    #[test]
    fn a_file_for_another_server_than_the_settings_have_stays() {
        stays(|found| found.server = "other.example.com".to_owned());
        stays(|found| found.key = "b3RoZXI=".to_owned());
        // Settings that were stored while the file fixed them have neither
        let without = Found { server: String::new(), key: String::new(), ..found() };
        assert!(came_by_update(&without));
    }

    #[test]
    fn a_file_stays_without_the_line_of_an_update_of_this_folder() {
        stays(|found| found.logs.clear());
        stays(|found| found.logs.truncate(1));
        stays(|found| found.logs = vec![line("2026-12-20 10:11:12.123456 +01:00", r"D:\Apps\NeoDesk Companion")]);
        stays(|found| found.logs = vec![format!("{FOLDER} {LOGGED}{FOLDER}")]);
        let other_case = line("2026-12-20 10:11:12.123456 +01:00", &format!("{}\\", FOLDER.to_uppercase()));
        assert!(came_by_update(&Found { logs: vec![other_case], ..found() }));
    }

    #[test]
    fn a_file_beside_a_person_s_settings_needs_no_line() {
        let others = || Found { others: true, logs: Vec::new(), ..found() };
        assert!(came_by_update(&others()));
        for other in [
            Found { by_setup: false, ..others() },
            Found { key: "b3RoZXI=".to_owned(), ..others() },
            Found { text: format!("{TEXT}token=t\n"), ..others() },
        ] {
            assert!(!came_by_update(&other));
        }
    }

    #[test]
    fn two_settings_files_have_the_same_key_pair() {
        let own = "enc_id = 'x'\nkey_pair = [[1, 2], [3, 4]]\n";
        assert!(same_key_pair(own, "key_pair = [[1,2],[3,4]]\npassword = 'p'\n"));
        for other in ["", "enc_id = 'x'", "key_pair = [[1, 2], [3, 5]]", "key_pair = [[], []]", "key_pair = ["] {
            assert!(!same_key_pair(own, other), "{other}");
        }
        assert!(!same_key_pair("key_pair = [[], []]", "key_pair = [[], []]"));
        // As the app writes it
        let text = toml::to_string(&Config::default()).unwrap();
        assert!(text.contains("key_pair = [[], []]"), "{text}");
    }

    #[test]
    fn a_file_written_at_another_time_than_the_update_stays() {
        for written in ["2026-12-20T09:11:10Z", "2026-12-20T09:11:23Z", "2026-12-20T10:11:13Z", "2026-12-21T09:11:13Z"] {
            stays(|found| found.written = time(written));
        }
        for written in ["2026-12-20T09:11:12.110Z", "2026-12-20T09:11:22Z"] {
            assert!(came_by_update(&Found { written: time(written), ..found() }), "{written}");
        }
    }

    #[test]
    fn the_service_s_log_says_whose_settings_it_took() {
        const OLD: &str = "NeoDesk Support Agent";
        let line = |level: &str, text: &str| {
            format!("[2026-12-20 10:11:12.123456 +01:00] {level} [src\\config\\service_dir.rs:34] {text}\r\n")
        };
        let took = format!("The service took the config of {OLD}");
        assert!(took_config_of(&format!("{}{}", line("DEBUG", "start"), line("INFO", &took)), OLD));
        for other in [
            line("INFO", "The service took the config of NeoDesk Client"),
            line("INFO", &format!("{took} 2")),
            line("DEBUG", &took),
            line("INFO", &format!("said: {took}")),
            took.clone(),
        ] {
            assert!(!took_config_of(&other, OLD), "{other}");
        }
    }

    /// What an administrator says later stays.
    #[test]
    fn settings_like_a_profile_s_are_settled_once() {
        use crate::hbbs_http::sync::{OPTION_SERVER_MANAGED, OPTION_SERVER_MANAGED_OWN};
        const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _service = test_installed(true);
        let set = |name: &str, value: &str| Config::set_option(name.to_owned(), value.to_owned());
        let dir = std::env::temp_dir().join(format!("neodesk-settled-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, value) in [
            ("custom-rendezvous-server", "desk.example.com"),
            ("key", KEY),
            (OPTION, KEY),
            (super::super::OPTION_ORG_MANAGED, "Y"),
            ("approve-mode", "password"),
            ("verification-method", "use-both-passwords"),
            ("2fa", "secret"),
            ("enable-terminal", "N"),
            ("theme", "dark"),
            ("nd-audit-file", "Y"),
            ("allow-auto-update", "N"),
            (OPTION_SERVER_MANAGED, "allow-auto-update"),
            (OPTION_SERVER_MANAGED_OWN, r#"{"allow-auto-update":"Y"}"#),
        ] {
            set(name, value);
        }
        assert!(Config::set_permanent_password("a long password"));
        Config::set_unlock_pin("1234");
        let id = Config::get_id();

        settle_settings_in(&dir.join("kept"), || false);
        assert!(granted() && Config::has_permanent_password() && dir.join("kept").exists());

        let done = dir.join("done");
        settle_settings_in(&done, || true);
        assert!(!granted() && !Config::has_permanent_password() && done.exists());
        assert_eq!(Config::get_unlock_pin(), "");
        let names = ["key", super::super::OPTION_ORG_MANAGED, "approve-mode", "verification-method", "2fa"];
        assert_eq!(names.map(Config::get_option_from_disk), [KEY, "", "", "", ""]);
        let names = ["custom-rendezvous-server", "enable-terminal", "theme", "allow-auto-update", "nd-audit-file"];
        assert_eq!(names.map(Config::get_option_from_disk), ["desk.example.com", "N", "dark", "Y", "Y"]);
        assert_eq!(Config::get_id(), id);

        set(OPTION, KEY);
        assert!(Config::set_permanent_password("another password"));
        settle_settings_in(&done, || true);
        assert!(granted() && Config::has_permanent_password());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Needs administrator rights, which a runner has.
    #[cfg(windows)]
    #[test]
    fn the_settings_of_the_old_folder_are_the_service_s_as_the_app_keeps_it() {
        use crate::headless::windows::{make_private_dir, write_install_file_at};
        const OLD: &str = "NeoDesk Support Agent";
        if !crate::platform::is_elevated(None).unwrap_or(false) {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "a runner is elevated");
            eprintln!("skipped: the folders belong to administrators");
            return;
        }
        let base = std::env::temp_dir().join(format!("nd-settled-{}", uuid::Uuid::new_v4()));
        let (root, old) = (base.join("NeoDesk Companion"), base.join(OLD));
        let log = root.join("log").join("service");
        std::fs::create_dir_all(&base).unwrap();
        for folder in [&root, &root.join("log"), &log] {
            make_private_dir(folder).unwrap();
        }
        const OWN: &str = "key_pair = [[1, 2], [3, 4]]\n";
        let own = root.join("own.toml");
        std::fs::write(&own, OWN).unwrap();
        let file = old.join("config").join(format!("{OLD}.toml"));
        let found = || others_settings_in(&root, OLD, &own);
        let mut all = vec![("no folder and no line", found(), Others::No)];
        let took = format!("[2026-12-20 10:11:12.123456 +01:00] INFO [src\\a.rs:1] The service took the config of {OLD}\n");
        let line = log.join("neodesk_rCURRENT.log");
        std::fs::write(&line, &took).unwrap();
        all.push(("no folder", found(), Others::Logged));
        make_private_dir(&old).unwrap();
        all.push(("an empty folder", found(), Others::Logged));
        make_private_dir(&old.join("config")).unwrap();
        write_install_file_at(&file, OWN).unwrap();
        all.push(("the folder as the app keeps it", found(), Others::No));
        let users = std::process::Command::new("icacls").arg(&old).args(["/grant", "*S-1-5-32-545:(M)"]).status();
        all.push(("with other rights", found(), Others::Same));
        std::fs::remove_file(&line).unwrap();
        all.push(("without the line", found(), Others::Same));
        std::fs::write(&file, "key_pair = [[1, 2], [3, 5]]\n").unwrap();
        all.push(("with another key pair", found(), Others::No));
        std::fs::write(&line, &took).unwrap();
        all.push(("with another key pair and the line", found(), Others::Logged));
        std::fs::remove_dir_all(&base).ok();
        assert!(users.unwrap().success());
        for (what, found, expected) in all {
            assert_eq!(found, expected, "{what}");
        }
    }

    /// The whole way: the server stays, waits, and has for good what an
    /// administrator gives it later.
    #[test]
    fn the_server_of_a_file_from_an_update_waits_for_an_administrator() {
        use crate::hbbs_http::sync::{OPTION_SERVER_MANAGED, OPTION_SERVER_MANAGED_OWN};
        use crate::onboard::unattended;
        use hbb_common::config::HARD_SETTINGS;
        const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        let _policy = companion::tests::POLICY_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _service = test_installed(true);
        let _here = companion::test_installed();
        struct Forget;
        impl Drop for Forget {
            fn drop(&mut self) {
                companion::set_test_install_file(None);
                HARD_SETTINGS.write().unwrap().remove("companion");
            }
        }
        let _forget = Forget;
        let set = |name: &str, value: &str| Config::set_option(name.to_owned(), value.to_owned());
        let text = TEXT.replace("a2V5PQ==", KEY);
        let dir = std::env::temp_dir().join(format!("neodesk-update-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, kept) = (dir.join("neodesk-install.txt"), dir.join(KEPT));
        std::fs::write(&path, &text).unwrap();
        let start = |file: &InstallFile| {
            companion::adopt(file.clone());
            crate::server_rights::settle_before_ipc(crate::POSTFIX_SERVICE);
        };

        // As the service had it with that file
        set("custom-rendezvous-server", "desk.example.com");
        set("key", KEY);
        set(OPTION, OPEN);
        start(&InstallFile::parse(&text));
        assert!(granted() && unattended::vouches_here());
        set("allow-auto-update", "N");
        set(OPTION_SERVER_MANAGED, "allow-auto-update");
        set(OPTION_SERVER_MANAGED_OWN, r#"{"allow-auto-update":"Y"}"#);
        Config::set_options(Config::get_options());

        // The next start
        let file = waiting(&InstallFile::parse(&text));
        companion::adopt(file.clone());
        assert_eq!(Config::get_option("key"), "", "the settings have no value the file fixed");
        // Without its copy the file stays as it is, and the server has no rights either way
        assert!(replace(&text, &file, &dir.join("missing").join(KEPT), |_| unreachable!()).is_err());
        assert!(!granted());
        replace(&text, &file, &kept, |new| Ok(std::fs::write(&path, new)?)).unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), format!("{KEPT_LINE}{text}"));
        let written = InstallFile::parse(&std::fs::read_to_string(&path).unwrap());
        assert!(written.key.is_empty() && written.invited == file.invited, "{written:?}");
        start(&written);
        let stored = ["custom-rendezvous-server", "key", "api-server", OPTION_CONSOLE, OPTION].map(Config::get_option);
        assert_eq!(stored, ["desk.example.com", KEY, "https://desk.example.com", "https://desk.example.com", OPEN]);
        assert_eq!(Config::get_option("allow-auto-update"), "Y");
        assert!(crate::onboard::waits_for_administrator() && !granted());
        assert!(!unattended::vouches_here() && crate::onboard::click_only());
        assert!(crate::telemetry::fleet_refused_in(true), "tasks");
        assert!(companion::takes_link_of("desk.example.com"));

        // An administrator allows it, and no later start takes that back
        let shown = crate::server_rights::Shown::of(&Config::get_options()).unwrap().to_text();
        assert!(crate::server_rights::allow(&shown));
        start(&written);
        assert!(granted() && unattended::vouches_here() && !crate::onboard::waits_for_administrator());
        stays(|found| {
            found.text = written.render();
            found.note = KEY.to_owned();
        });
        stays(|found| found.text = written.render());
        std::fs::remove_dir_all(&dir).ok();
    }
}
