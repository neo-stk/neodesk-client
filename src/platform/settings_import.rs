//! The install of the background service takes over the profile of the person
//! who installs it, where root has none yet: the file with the device's key and
//! the permanent password, and the one with the settings. The ID, the key, the
//! server and the open settings come from everybody. The permanent password, the
//! unlock PIN, the trusted devices, the proxy and the locked settings
//! ([`LOCKED_OPTIONS`], with the 2FA secret and the Telegram bot) come only from
//! the profile of an administrator. The owner of the files counts, not who
//! approved the install. What the app in the person's session hands over later
//! is under the same rule (ipc.rs, HandOver).
//!
//! Whom an administrator allowed is the service's own note (server_rights.rs).
//! It doesn't come from a profile. The server of a person who is no
//! administrator isn't allowed by the install, nor is one an administrator only
//! joined by an invite.
//!
//! On Linux root reads the person's files itself. On a Mac the install script
//! copies them, with their owner, into root's own folder first.

#[cfg(target_os = "linux")]
use super::linux::is_administrator;
use crate::{ipc::OPTION_LOCKS_LEFT, settings_lock::LOCKED_OPTIONS};
#[cfg(target_os = "linux")]
use hbb_common::config;
use hbb_common::{anyhow::anyhow, bail, config::keys, libc, toml, ResultType};
use std::{
    ffi::{CString, OsStr},
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

/// The largest file an install takes over, in bytes.
const MAX_SIZE: u64 = 1024 * 1024;

/// The argument of the command an install runs as root.
#[cfg(target_os = "linux")]
pub const TAKE_ARG: &str = "--take-settings";

/// `neodesk --take-settings <folder>`, run by the install as root: `folder` is
/// the person's settings folder. None for any other command. Runs before
/// anything reads this process's settings.
#[cfg(target_os = "linux")]
pub fn command() -> Option<ResultType<()>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [take, folder] if take == TAKE_ARG => Some(take_folder(Path::new(folder))),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn take_folder(person: &Path) -> ResultType<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !nix::unistd::geteuid().is_root() {
        bail!("only root takes over a person's settings");
    }
    crate::load_custom_client();
    // $HOME is set to root's own: the targets are the files the service reads
    let Some(home) = hbb_common::platform::linux::get_home_dir_trusted() else {
        bail!("root has no home folder");
    };
    std::env::set_var("HOME", home);
    std::env::remove_var("XDG_CONFIG_HOME");
    let root = [config::Config::file(), config::Config2::file()];
    if let Some(folder) = root[0].parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    }
    let names = [root[0].file_name(), root[1].file_name()];
    let [Some(key), Some(settings)] = names else {
        bail!("root has no settings folder");
    };
    let Some((folder, folder_owner)) = persons_folder(person)? else {
        return Ok(());
    };
    take_over(&folder, Some(folder_owner), [key, settings], [&root[0], &root[1]], &is_administrator)
}

/// The person's settings folder, opened, with its owner. None when it isn't the
/// installing person's own: its owner must match the owner of the home it sits
/// under, so a folder in another account's home brings nothing, while a folder
/// someone links inside their own home still counts.
#[cfg(target_os = "linux")]
fn persons_folder(path: &Path) -> ResultType<Option<(Folder, u32)>> {
    let Some(folder) = Folder::open(path)? else {
        return Ok(None);
    };
    let folder_owner = folder.0.metadata()?.uid();
    if home_owner(path) != Some(folder_owner) {
        return Ok(None);
    }
    Ok(Some((folder, folder_owner)))
}

/// The owner of the home the settings folder sits under, its grandparent. None
/// when it can't be read. The home is reached through its own links; only the
/// settings folder itself is opened without following one.
#[cfg(target_os = "linux")]
fn home_owner(folder: &Path) -> Option<u32> {
    let home = folder.parent()?.parent()?;
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(home)
        .ok()?;
    opened.metadata().ok().map(|m| m.uid())
}

/// The settings folder of the person whose home is `home`, for [`TAKE_ARG`].
#[cfg(target_os = "linux")]
pub fn folder_in(home: &Path) -> std::path::PathBuf {
    let own = config::Config::file();
    let name = own.parent().and_then(Path::file_name).unwrap_or_default();
    home.join(".config").join(name)
}

/// Where the script of a Mac puts the copy for root's file `target`.
#[cfg(any(target_os = "macos", test))]
fn staged(target: &Path) -> std::path::PathBuf {
    target.with_extension("import")
}

/// `service --take-settings <file with the key> <file with the settings>`, run
/// by the install as root on a Mac. There is no copy of a file root had before.
#[cfg(target_os = "macos")]
pub fn take(key: &Path, settings: &Path) -> ResultType<()> {
    take_staged(key, settings, &is_administrator)
}

#[cfg(any(target_os = "macos", test))]
fn take_staged(key: &Path, settings: &Path, administrator: &dyn Fn(u32) -> bool) -> ResultType<()> {
    let copies = [staged(key), staged(settings)];
    let taken = take_copies(&copies, [key, settings], administrator);
    for copy in copies {
        let _ = std::fs::remove_file(copy);
    }
    taken
}

/// Takes over the two copies of a Mac. The owner of the folder they are in isn't
/// looked at.
#[cfg(any(target_os = "macos", test))]
fn take_copies(
    copies: &[std::path::PathBuf; 2],
    to: [&Path; 2],
    administrator: &dyn Fn(u32) -> bool,
) -> ResultType<()> {
    let (Some(folder), [Some(key), Some(settings)]) =
        (copies[0].parent(), [copies[0].file_name(), copies[1].file_name()])
    else {
        bail!("the copies are in no folder");
    };
    match Folder::open(folder)? {
        Some(folder) => take_over(&folder, None, [key, settings], to, administrator),
        None => Ok(()),
    }
}

/// Puts the two files of a profile, the one with the key and the one with the
/// settings, in root's places. A file root has already stays. The profile is an
/// administrator's when one account owns both files, and the folder where
/// `folder_owner` is given, and that account is an administrator.
fn take_over(
    folder: &Folder,
    folder_owner: Option<u32>,
    names: [&OsStr; 2],
    to: [&Path; 2],
    administrator: &dyn Fn(u32) -> bool,
) -> ResultType<()> {
    let find = |i: usize| match to[i].symlink_metadata() {
        Ok(_) => Ok(None),
        Err(_) => folder.read(names[i]),
    };
    let (key, settings) = (find(0)?, find(1)?);
    let mut owners: Vec<u32> = [&key, &settings].into_iter().flatten().map(|found| found.owner).collect();
    owners.extend(folder_owner);
    owners.dedup();
    let by_administrator = matches!(owners[..], [owner] if administrator(owner));
    // Both are read before one is written
    let key = key.map(|found| key_file(&found.text, by_administrator)).transpose()?;
    let password_left = key.as_ref().is_some_and(|(_, left)| *left);
    let settings = settings.map(|found| settled(&found.text, by_administrator, password_left)).transpose()?;
    for (text, to) in [key.map(|(text, _)| text), settings].into_iter().zip(to) {
        if let Some(text) = text {
            crate::response::write_private(to, text.as_bytes())?;
        }
    }
    Ok(())
}

/// An open folder with the files of a person.
struct Folder(File);

/// A file of the person, and whose it is.
struct Found {
    text: String,
    owner: u32,
}

impl Folder {
    /// The folder at `path`, None without one. A link at `path` is refused.
    fn open(path: &Path) -> ResultType<Option<Self>> {
        // Without a slash at the end
        let path: std::path::PathBuf = path.components().collect();
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(path);
        Ok(found(opened)?.map(Self))
    }

    /// The file `name` in this folder, None without one. The owner is that of
    /// the open file. A link, a file that isn't a regular one and one larger
    /// than [`MAX_SIZE`] are refused.
    fn read(&self, name: &OsStr) -> ResultType<Option<Found>> {
        let name = CString::new(name.as_bytes())?;
        // O_NONBLOCK: opening a pipe returns at once
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let fd = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags) };
        let opened = if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        };
        let Some(file) = found(opened)? else {
            return Ok(None);
        };
        let about = file.metadata()?;
        if !about.is_file() {
            bail!("the settings to take over are no file");
        }
        let mut text = Vec::new();
        file.take(MAX_SIZE + 1).read_to_end(&mut text)?;
        if text.len() as u64 > MAX_SIZE {
            bail!("the settings to take over are larger than 1 MB");
        }
        let text = String::from_utf8(text).map_err(|_| not_settings())?;
        Ok(Some(Found { text, owner: about.uid() }))
    }
}

/// None for what isn't there.
fn found(opened: std::io::Result<File>) -> ResultType<Option<File>> {
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// The error for a file that can't be read as settings. It has none of the text.
fn not_settings() -> hbb_common::anyhow::Error {
    anyhow!("the settings to take over are not valid TOML")
}

fn table(text: &str) -> ResultType<toml::Table> {
    text.parse().map_err(|_| not_settings())
}

/// Whether a setting has a value.
fn is_set(value: Option<&toml::Value>) -> bool {
    value.is_some_and(|value| value.as_str() != Some(""))
}

/// The file with the key as root takes it over, and whether a password stayed
/// behind.
fn key_file(text: &str, by_administrator: bool) -> ResultType<(String, bool)> {
    let mut file = table(text)?;
    let mut left = false;
    if !by_administrator {
        left = is_set(file.remove("password").as_ref());
        file.remove("salt");
    }
    Ok((toml::to_string(&file)?, left))
}

/// The file with the settings as root takes it over. When locked settings stay
/// behind, or the password did (`left`), it has the note for the home page.
fn settled(text: &str, by_administrator: bool, mut left: bool) -> ResultType<String> {
    let mut settings = table(text)?;
    if !by_administrator {
        left |= is_set(settings.remove("unlock_pin").as_ref());
        left |= settings.remove("socks").is_some_and(|socks| is_set(socks.get("proxy")));
        settings.remove("trusted_devices");
    }
    let options = settings.entry("options").or_insert_with(|| toml::Table::new().into());
    if !options.is_table() {
        *options = toml::Table::new().into();
    }
    if let Some(options) = options.as_table_mut() {
        if !by_administrator {
            let two_factor = is_set(options.get(keys::OPTION_2FA));
            options.retain(|name, value| {
                let locked = LOCKED_OPTIONS.contains(&name);
                left |= locked && is_set(Some(value));
                !locked && name != OPTION_LOCKS_LEFT
            });
            if left {
                options.insert(OPTION_LOCKS_LEFT.to_owned(), crate::ipc::locks_left(two_factor).into());
            }
        }
        let text = |value: Option<&toml::Value>| value.and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        let noted = text(options.remove(crate::server_rights::OPTION).as_ref());
        let key = text(options.get(keys::OPTION_KEY));
        if !crate::server_rights::import_allows(by_administrator, &noted, &key) {
            // An administrator's server counts from the first start on
            options.insert(crate::server_rights::OPTION.to_owned(), crate::server_rights::OPEN.into());
        }
    }
    Ok(toml::to_string(&settings)?)
}

/// Whether the account `uid` is root or in the Mac's group of administrators.
/// An account that can't be read is not.
#[cfg(target_os = "macos")]
pub(crate) fn is_administrator(uid: u32) -> bool {
    use std::process::{Command, Stdio};
    if uid == 0 {
        return true;
    }
    let run = |tool: &str, args: &[&str]| Command::new(tool).args(args).stdin(Stdio::null()).output().ok();
    let Some(name) = run("/usr/bin/id", &["-un", &uid.to_string()]).filter(|out| out.status.success()) else {
        return false;
    };
    let name = String::from_utf8_lossy(&name.stdout).trim().to_owned();
    !name.is_empty()
        && run("/usr/sbin/dseditgroup", &["-o", "checkmember", "-m", &name, "admin"])
            .map_or(false, |out| out.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn allowed(text: &str) -> Option<String> {
        let settings: toml::Table = text.parse().unwrap();
        Some(settings["options"].get(crate::server_rights::OPTION)?.as_str()?.to_owned())
    }

    /// However the person writes it, their file doesn't say whom an
    /// administrator allowed.
    #[test]
    fn a_persons_settings_bring_no_allowed_server() {
        for text in [
            "rendezvous_server = \"desk.example\"\n\n[options]\nkey = \"abc\"\nnd-allowed-server = \"abc\"\n",
            "[ options ]\nkey = \"abc\"\n\"nd-allowed-server\" = \"abc\"\n",
            "[options] # mine\n'nd-allowed-server' = 'abc'\nkey = \"abc\"\n",
            "options = { key = \"abc\", nd-allowed-server = \"abc\" }\n",
            "options.nd-allowed-server = \"abc\"\noptions.key = \"abc\"\n",
        ] {
            let taken = settled(text, false, false).unwrap();
            assert_eq!(allowed(&taken).as_deref(), Some("none"), "{text}");
            assert!(taken.contains("key = \"abc\""), "{taken}");
            // The service looks at an administrator's server itself
            assert_eq!(allowed(&settled(text, true, false).unwrap()), None, "{text}");
        }
        let joined = "[options]\nkey = \"abc\"\nnd-allowed-server = \"none\"\n";
        assert_eq!(allowed(&settled(joined, true, false).unwrap()).as_deref(), Some("none"));
        for text in ["", "options = 5\n"] {
            assert_eq!(allowed(&settled(text, false, false).unwrap()).as_deref(), Some("none"), "{text}");
        }
        // The error has nothing of the text
        let err = settled("[options]\nkey = \"hidden", false, false).unwrap_err();
        assert!(!format!("{err:?}").contains("hidden"), "{err:?}");
    }

    /// A profile with everything in it, and root's places for it.
    struct Profile {
        dir: PathBuf,
    }

    const KEY_FILE: &str = "enc_id = \"id\"\npassword = \"p\"\nsalt = \"s\"\nkey_pair = [[1], [2]]\n";
    const SETTINGS: &str = "unlock_pin = \"1\"\ntrusted_devices = \"d\"\n\n[socks]\nproxy = \"proxy.example:1080\"\n\n[options]\ncustom-rendezvous-server = \"desk.example\"\nkey = \"abc\"\ntheme = \"dark\"\n2fa = \"t\"\nbot = \"b\"\napprove-mode = \"password\"\nnd-allowed-server = \"abc\"\n";

    impl Profile {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nd-import-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let profile = Self { dir };
            std::fs::create_dir_all(profile.of_person("")).unwrap();
            std::fs::write(profile.of_person("NeoDesk.toml"), KEY_FILE).unwrap();
            std::fs::write(profile.of_person("NeoDesk2.toml"), SETTINGS).unwrap();
            profile
        }

        fn of_person(&self, name: &str) -> PathBuf {
            self.dir.join("person").join(name)
        }

        fn of_root(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        fn take(&self, administrator: bool) -> ResultType<()> {
            let me = unsafe { libc::getuid() };
            self.take_from(me, &|uid| uid == me && administrator)
        }

        fn take_from(&self, folder_owner: u32, administrator: &dyn Fn(u32) -> bool) -> ResultType<()> {
            take_over(
                &Folder::open(&self.of_person(""))?.unwrap(),
                Some(folder_owner),
                ["NeoDesk.toml".as_ref(), "NeoDesk2.toml".as_ref()],
                [&self.of_root("NeoDesk.toml"), &self.of_root("NeoDesk2.toml")],
                administrator,
            )
        }

        fn table(&self, name: &str) -> toml::Table {
            std::fs::read_to_string(self.of_root(name)).unwrap().parse().unwrap()
        }

        /// Whether root has nothing of it.
        fn is_left(&self) -> bool {
            !self.of_root("NeoDesk.toml").exists() && !self.of_root("NeoDesk2.toml").exists()
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The ID, the key, the server and the open settings come from everybody,
    /// the password and what else is locked from an administrator.
    #[test]
    fn a_persons_profile_brings_nothing_locked() {
        let profile = Profile::new("person");
        profile.take(false).unwrap();
        let (key, settings) = (profile.table("NeoDesk.toml"), profile.table("NeoDesk2.toml"));
        assert_eq!(key.keys().collect::<Vec<_>>(), ["enc_id", "key_pair"]);
        assert_eq!(settings.keys().collect::<Vec<_>>(), ["options"]);
        let options = settings["options"].as_table().unwrap();
        let open = ["custom-rendezvous-server", "key", crate::server_rights::OPTION, OPTION_LOCKS_LEFT, "theme"];
        assert_eq!(options.keys().collect::<Vec<_>>(), open);
        assert_eq!(options[crate::server_rights::OPTION].as_str(), Some("none"));
        assert_eq!(options[OPTION_LOCKS_LEFT].as_str(), Some("2fa"));
    }

    #[test]
    fn an_administrators_profile_comes_whole() {
        let profile = Profile::new("admin");
        profile.take(true).unwrap();
        assert_eq!(profile.table("NeoDesk.toml"), KEY_FILE.parse::<toml::Table>().unwrap());
        // The note about the server is the service's own
        let settings = SETTINGS.replace("nd-allowed-server = \"abc\"\n", "");
        assert_eq!(profile.table("NeoDesk2.toml"), settings.parse::<toml::Table>().unwrap());
    }

    /// The home page hears of it only when something stayed behind.
    #[test]
    fn the_note_says_what_stayed_behind() {
        let note = |text: &str, password: bool| {
            let settings: toml::Table = settled(text, false, password).unwrap().parse().unwrap();
            settings["options"].get(OPTION_LOCKS_LEFT).and_then(|note| note.as_str()).map(str::to_owned)
        };
        let open = "unlock_pin = \"\"\n\n[options]\ntheme = \"dark\"\napprove-mode = \"\"\nnd-locks-left = \"Y\"\n";
        assert_eq!(note(open, false), None);
        assert_eq!(note(open, true).as_deref(), Some("Y"));
        for locked in ["unlock_pin = \"1\"", "socks = { proxy = \"p\" }", "options.bot = \"b\"", "options.whitelist = \"w\""] {
            assert_eq!(note(locked, false).as_deref(), Some("Y"), "{locked}");
        }
        assert_eq!(note("options.2fa = \"t\"", false).as_deref(), Some("2fa"));
    }

    /// One administrator owns the folder and both files, or nothing locked
    /// comes.
    #[test]
    fn the_folder_and_the_files_have_one_owner() {
        let profile = Profile::new("owner");
        let me = unsafe { libc::getuid() };
        profile.take_from(me + 1, &|_| true).unwrap();
        assert!(!profile.table("NeoDesk.toml").contains_key("password"));
        assert!(!profile.table("NeoDesk2.toml").contains_key("unlock_pin"));
    }

    /// The install looks where the app keeps its settings.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_folder_of_a_person_is_the_one_the_app_uses() {
        let own = config::Config::file();
        assert_eq!(Some(folder_in(&config::Config::get_home()).as_path()), own.parent());
    }

    #[test]
    fn what_root_has_stays_and_a_link_is_not_followed() {
        let profile = Profile::new("stays");
        std::fs::write(profile.of_root("NeoDesk2.toml"), "kept").unwrap();
        profile.take(true).unwrap();
        assert_eq!(std::fs::read_to_string(profile.of_root("NeoDesk2.toml")).unwrap(), "kept");
        assert!(profile.of_root("NeoDesk.toml").exists());

        // Neither in place of a file nor of the folder, and no half of a profile
        for linked in ["NeoDesk.toml", ""] {
            let profile = Profile::new("link");
            let linked: PathBuf = profile.of_person(linked).components().collect();
            let elsewhere = profile.dir.join("elsewhere");
            std::fs::rename(&linked, &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
            assert!(profile.take(true).is_err(), "{linked:?}");
            assert!(profile.is_left());
        }
    }

    /// A settings folder reached through a link inside the person's own home is
    /// the person's: the home and the folder belong to one account.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_inside_ones_own_home_is_the_persons_folder() {
        let base = std::env::temp_dir().join(format!("nd-home-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("dotfiles").join("config");
        std::fs::create_dir_all(real.join("NeoDesk")).unwrap();
        std::os::unix::fs::symlink(&real, base.join(".config")).unwrap();
        let folder = base.join(".config").join("NeoDesk");
        assert!(persons_folder(&folder).unwrap().is_some());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A settings folder reached through a link into another account's home
    /// brings nothing, whoever that account is.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_into_another_account_is_not_the_persons_folder() {
        if !crate::platform::is_elevated(None).unwrap_or(false) {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "a runner is elevated");
            eprintln!("skipped: needs root to make another account's folder");
            return;
        }
        let base = std::env::temp_dir().join(format!("nd-home-other-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let other = base.join("elsewhere").join("config");
        std::fs::create_dir_all(other.join("NeoDesk")).unwrap();
        std::os::unix::fs::symlink(&other, base.join(".config")).unwrap();
        let status = std::process::Command::new("chown")
            .args(["-R", "65534", other.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(status.success());
        let folder = base.join(".config").join("NeoDesk");
        assert!(persons_folder(&folder).unwrap().is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_file_larger_than_1_mb_is_refused() {
        let profile = Profile::new("large");
        let text = format!("{SETTINGS}#{}", " ".repeat(MAX_SIZE as usize - SETTINGS.len() - 1));
        std::fs::write(profile.of_person("NeoDesk2.toml"), format!("{text} ")).unwrap();
        assert!(profile.take(true).is_err() && profile.is_left());
        std::fs::write(profile.of_person("NeoDesk2.toml"), text).unwrap();
        profile.take(true).unwrap();
    }

    #[test]
    fn the_copies_of_a_mac_are_read_and_go() {
        let profile = Profile::new("staged");
        let targets = [profile.of_root("NeoDesk.toml"), profile.of_root("NeoDesk2.toml")];
        let stage = || {
            std::fs::copy(profile.of_person("NeoDesk.toml"), staged(&targets[0])).unwrap();
            std::fs::copy(profile.of_person("NeoDesk2.toml"), staged(&targets[1])).unwrap();
        };
        let gone = || !staged(&targets[0]).exists() && !staged(&targets[1]).exists();
        // Settings that can't be read are not taken, and the copies don't stay
        stage();
        std::fs::write(staged(&targets[1]), "[options").unwrap();
        assert!(take_staged(&targets[0], &targets[1], &|_| true).is_err());
        assert!(gone() && !targets[0].exists());
        stage();
        take_staged(&targets[0], &targets[1], &|_| false).unwrap();
        assert!(gone() && !profile.table("NeoDesk.toml").contains_key("password"));
        // Root has its own by now: there are no copies
        take_staged(&targets[0], &targets[1], &|_| true).unwrap();
        assert!(!profile.table("NeoDesk.toml").contains_key("password"));
    }
}
