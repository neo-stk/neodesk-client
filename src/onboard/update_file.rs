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
    config::{keys, Config},
    log, ResultType,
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
        && found.logs.iter().flat_map(|log| log.lines()).any(|line| {
            added_at(line, &found.folder).is_some_and(|at| in_that_run(found.written, at))
        })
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
    let (time, rest) = line.strip_prefix('[')?.split_once("] ")?;
    let (_, message) = rest.strip_prefix("INFO [")?.split_once("] ")?;
    let normal = |path: &str| path.trim().trim_end_matches('\\').to_lowercase();
    if normal(message.strip_prefix(LOGGED)?) != normal(folder) {
        return None;
    }
    let time = DateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S%.f %:z").ok()?;
    Some(time.with_timezone(&Utc))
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
    let note = Config::get_option_from_disk(crate::server_rights::OPTION);
    // Nearly every computer is done here, without a look at the logs
    if note != crate::server_rights::OPEN || !is_plain(text) {
        return None;
    }
    let path = install_file_path()?;
    Some(Found {
        // An install whose kind isn't known got no file from an update
        by_setup: crate::common::is_generic_support_client()
            && !crate::common::has_embedded_support_config()
            && crate::platform::windows::is_msi_installed().is_ok_and(|msi| !msi),
        note,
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
    fn a_file_written_at_another_time_than_the_update_stays() {
        for written in ["2026-12-20T09:11:10Z", "2026-12-20T09:11:23Z", "2026-12-20T10:11:13Z", "2026-12-21T09:11:13Z"] {
            stays(|found| found.written = time(written));
        }
        for written in ["2026-12-20T09:11:12.110Z", "2026-12-20T09:11:22Z"] {
            assert!(came_by_update(&Found { written: time(written), ..found() }), "{written}");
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
