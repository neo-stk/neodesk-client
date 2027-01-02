//! The install of the background service takes over the profile of the person
//! who installs it, where root has none yet: the file with the device's key and
//! the permanent password, and the one with the settings. The ID, the key, the
//! server, the open settings and what only narrows access (settings_lock.rs
//! NARROWING) come from everybody. The permanent password, the unlock PIN, the
//! trusted devices and the other locked settings, with the 2FA secret and the
//! Telegram bot, come only from the profile of an administrator. The proxy comes
//! from everybody when the API address in effect is https or there is no server
//! (settings_lock.rs profile_proxy), and else from an administrator. The
//! owner of the files counts, not who approved the install. What the app in the
//! person's session hands over later is under the same rule (ipc.rs, HandOver).
//!
//! The rule applies where a new install was noted: a mark beside root's settings
//! ([`is_new_install`]). The package writes it on Linux ([`NEW_INSTALL_ARG`]),
//! the install script on a Mac where no service of the app was there. An update
//! writes none, and without the mark every profile comes whole.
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
use crate::{
    ipc::{OPTION_LOCKS_LEFT, OPTION_PROXY_NOTE},
    settings_lock::{leave_locked, profile_proxy, ProfileProxy},
};
use hbb_common::{
    anyhow::anyhow,
    bail,
    config::{self, keys},
    libc, toml, ResultType,
};
use std::{
    collections::HashMap,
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
    path::{Path, PathBuf},
};

/// The largest file an install takes over, in bytes.
const MAX_SIZE: u64 = 1024 * 1024;

/// The argument of the command an install runs as root.
#[cfg(target_os = "linux")]
pub const TAKE_ARG: &str = "--take-settings";

/// The argument of the command a package runs as root on a new install, before
/// it starts the service.
#[cfg(target_os = "linux")]
const NEW_INSTALL_ARG: &str = "--new-install";

/// `neodesk --take-settings <folder> <uid>`, run by the install as root: `folder`
/// is the settings folder of the person `uid`. `neodesk --new-install` notes a
/// new install and clears a leftover managed server
/// (onboard::clear_managed_server_for_new_install). None for any other command.
/// Runs before anything reads this process's settings.
#[cfg(target_os = "linux")]
pub fn command() -> Option<ResultType<()>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [take, folder, uid] if take == TAKE_ARG => Some(take_folder(Path::new(folder), uid)),
        [new] if new == NEW_INSTALL_ARG => Some(root_files().and_then(|root| {
            note_new_install(&root[0])?;
            crate::onboard::clear_managed_server_for_new_install();
            Ok(())
        })),
        _ => None,
    }
}

/// The mark that a new install was noted beside root's file with the key.
fn mark_of(key: &Path) -> PathBuf {
    key.with_extension("installed")
}

fn note_new_install(key: &Path) -> ResultType<()> {
    Ok(crate::response::write_private(&mark_of(key), b"")?)
}

/// Whether a new install was noted for this service.
pub fn is_new_install() -> bool {
    mark_of(&config::Config::file()).symlink_metadata().is_ok()
}

/// Notes a new install for the service of a test, or takes the note back.
#[cfg(test)]
pub(crate) fn test_new_install(new: bool) {
    let key = config::Config::file();
    if new {
        note_new_install(&key).unwrap();
    } else {
        let _ = std::fs::remove_file(mark_of(&key));
    }
}

/// The two files the service reads, the one with the key and the one with the
/// settings, in a folder that is there.
#[cfg(target_os = "linux")]
fn root_files() -> ResultType<[PathBuf; 2]> {
    use std::os::unix::fs::DirBuilderExt;
    if !nix::unistd::geteuid().is_root() {
        bail!("only root can run this command");
    }
    // Root's own home, set before anything looks at $HOME (shared with the
    // settings commands in core_main).
    if !crate::platform::use_root_service_config_home() {
        bail!("root has no home folder");
    }
    crate::load_custom_client();
    let root = [config::Config::file(), config::Config2::file()];
    if let Some(folder) = root[0].parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    }
    Ok(root)
}

/// The home, the folder and the two files must all be the person's own.
#[cfg(target_os = "linux")]
fn take_folder(folder: &Path, uid: &OsStr) -> ResultType<()> {
    let Some(uid) = uid.to_str().and_then(|uid| uid.parse().ok()) else {
        bail!("no account is named");
    };
    let root = root_files()?;
    take_of(folder, uid, [&root[0], &root[1]], &is_administrator)
}

/// Takes over the profile in `folder`, `<home>/.config/<app>`, of the person
/// `uid`.
#[cfg(any(target_os = "linux", test))]
fn take_of(folder: &Path, uid: u32, root: [&Path; 2], administrator: &dyn Fn(u32) -> bool) -> ResultType<()> {
    let names = [root[0].file_name(), root[1].file_name()];
    let [Some(key), Some(settings)] = names else {
        bail!("root has no settings folder");
    };
    let Some(folder) = persons_folder(folder, uid)? else {
        return Ok(());
    };
    take_over(&folder, Some(uid), [key, settings], root, administrator)
}

/// The settings folder of the person `uid`, opened, None without one. It and the
/// home it sits under must both be theirs, else it is refused. A folder someone
/// links inside their own home still counts.
#[cfg(any(target_os = "linux", test))]
fn persons_folder(path: &Path, uid: u32) -> ResultType<Option<Folder>> {
    let Some(folder) = Folder::open(path)? else {
        return Ok(None);
    };
    is_of(uid, home_owner(path))?;
    is_of(uid, Some(folder.0.metadata()?.uid()))?;
    Ok(Some(folder))
}

fn is_of(uid: u32, owner: Option<u32>) -> ResultType<()> {
    if owner != Some(uid) {
        bail!("the settings to take over are another account's");
    }
    Ok(())
}

/// The owner of the home the settings folder sits under, its grandparent. None
/// when it can't be read. The home is reached through its own links; only the
/// settings folder itself is opened without following one.
#[cfg(any(target_os = "linux", test))]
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
pub fn folder_in(home: &Path) -> PathBuf {
    let own = config::Config::file();
    let name = own.parent().and_then(Path::file_name).unwrap_or_default();
    home.join(".config").join(name)
}

/// Where the script of a Mac puts the copy for root's file `target`.
#[cfg(any(target_os = "macos", test))]
fn staged(target: &Path) -> PathBuf {
    target.with_extension("import")
}

/// `service --take-settings <file with the key> <file with the settings>
/// [--new-install]`, run by the install as root on a Mac. There is no copy of a
/// file root had before.
#[cfg(target_os = "macos")]
pub fn take(key: &Path, settings: &Path, new_install: bool) -> ResultType<()> {
    // The settings a build of the app fixes
    crate::common::load_signed_client_config();
    if new_install {
        note_new_install(key)?;
    }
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
    copies: &[PathBuf; 2],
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
/// settings, in root's places. A file root has already stays. A file that isn't
/// the person `uid`'s is refused, where one is given. The profile is an
/// administrator's when one account owns both files and is an administrator.
fn take_over(
    folder: &Folder,
    uid: Option<u32>,
    names: [&OsStr; 2],
    to: [&Path; 2],
    administrator: &dyn Fn(u32) -> bool,
) -> ResultType<()> {
    // Root's files are looked for and written in one step
    let _turn = config::SettingsTurn::take(to[0]);
    let new = to[0].symlink_metadata().is_err();
    let find = |i: usize| match to[i].symlink_metadata() {
        Ok(_) => Ok(None),
        Err(_) => folder.read(names[i]),
    };
    let (key, settings) = (find(0)?, find(1)?);
    let mut owners: Vec<u32> = [&key, &settings].into_iter().flatten().map(|found| found.owner).collect();
    if let Some(uid) = uid {
        owners.iter().try_for_each(|owner| is_of(uid, Some(*owner)))?;
    }
    owners.dedup();
    let by_administrator = matches!(owners[..], [owner] if administrator(owner));
    let whole = by_administrator || mark_of(to[0]).symlink_metadata().is_err();
    // Both are read before one is written
    let key = key.map(|found| key_file(&found.text, whole)).transpose()?;
    let password_left = key.as_ref().is_some_and(|(_, left)| *left);
    let settings = settings.map(|found| settled(&found.text, by_administrator, whole, password_left)).transpose()?;
    let proxy_stays = settings.as_ref().is_some_and(|(_, stays)| *stays);
    let settings = settings.map(|(text, _)| if new { marked_new(&text) } else { Ok(text) }).transpose()?;
    for (text, to) in [key.map(|(text, _)| text), settings].into_iter().zip(to) {
        if let Some(text) = text {
            crate::response::write_private(to, text.as_bytes())?;
        }
    }
    if proxy_stays {
        say_proxy_stays();
    }
    Ok(())
}

/// `settings` with the mark that their service has never started.
fn marked_new(settings: &str) -> ResultType<String> {
    use crate::server_rights::{NEW_SERVICE, NEW_WITH_PROFILE};
    let mut settings = table(settings)?;
    if let Some(options) = settings.get_mut("options").and_then(|options| options.as_table_mut()) {
        options.insert(NEW_SERVICE.to_owned(), NEW_WITH_PROFILE.into());
    }
    Ok(toml::to_string(&settings)?)
}

/// Says in this process's output that the proxy of the person stays behind.
pub(crate) fn say_proxy_stays() {
    use std::io::Write;
    writeln!(std::io::stdout(), "{}", crate::lang::translate(PROXY_STAYS.to_owned())).ok();
}

const PROXY_STAYS: &str = "nd-install-proxy-stays";

/// What the app says where it asks for the password to install its service, as
/// the person signed in: that their proxy stays behind. None for an
/// administrator, for a profile without a proxy or with one that comes over, and
/// for one whose key a service has taken already.
pub fn before_install() -> Option<String> {
    before_install_for(unsafe { libc::getuid() })
}

fn before_install_for(uid: u32) -> Option<String> {
    let has_key = config::Config::secrets_in_files().is_some_and(|secrets| secrets.key_pair.is_some());
    let settings = config::load_path::<config::Config2>(config::Config2::file());
    let stays = has_key && profile_proxy(&crate::ipc::proxy_in(&settings), &settings.options) == ProfileProxy::Stays;
    (stays && !is_administrator(uid)).then(|| crate::lang::translate(PROXY_STAYS.to_owned()))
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
        let path: PathBuf = path.components().collect();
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
fn key_file(text: &str, whole: bool) -> ResultType<(String, bool)> {
    let mut file = table(text)?;
    let mut left = false;
    if !whole {
        left = is_set(file.remove("password").as_ref());
        file.remove("salt");
    }
    Ok((toml::to_string(&file)?, left))
}

/// The file with the settings as root takes it over. When locked settings stay
/// behind, or the password did (`left`), it has the note for the home page.
/// Whether the proxy stays behind.
fn settled(text: &str, by_administrator: bool, whole: bool, mut left: bool) -> ResultType<(String, bool)> {
    let mut settings = table(text)?;
    let mut socks = None;
    let mut proxy = ProfileProxy::Unset;
    if !whole {
        left |= is_set(settings.remove("unlock_pin").as_ref());
        socks = settings.remove("socks");
        settings.remove("trusted_devices");
    }
    let options = settings.entry("options").or_insert_with(|| toml::Table::new().into());
    if !options.is_table() {
        *options = toml::Table::new().into();
    }
    if let Some(options) = options.as_table_mut() {
        if !whole {
            let two_factor = is_set(options.get(keys::OPTION_2FA));
            let mut taken: HashMap<String, String> = options
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().map_or_else(|| value.to_string(), str::to_owned)))
                .collect();
            left |= leave_locked(&mut taken, &HashMap::new());
            options.retain(|name, _| taken.contains_key(name));
            options.remove(OPTION_LOCKS_LEFT);
            options.remove(OPTION_PROXY_NOTE);
            let address = socks.as_ref().and_then(|socks| socks.get("proxy")?.as_str()).unwrap_or_default();
            proxy = profile_proxy(address, &taken);
            left |= proxy == ProfileProxy::Stays;
            if let Some(note) = crate::ipc::proxy_note(&proxy) {
                options.insert(OPTION_PROXY_NOTE.to_owned(), note.into());
            }
            if left {
                options.insert(OPTION_LOCKS_LEFT.to_owned(), crate::ipc::locks_left(two_factor).into());
            }
        }
        let text = |value: Option<&toml::Value>| value.and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        for name in [crate::server_rights::SET_KEY, crate::server_rights::SET_BY, crate::server_rights::NEW_SERVICE] {
            options.remove(name);
        }
        let noted = text(options.remove(crate::server_rights::OPTION).as_ref());
        let key = text(options.get(keys::OPTION_KEY));
        if !crate::server_rights::import_allows(by_administrator, &noted, &key) {
            // An administrator's server counts from the first start on
            options.insert(crate::server_rights::OPTION.to_owned(), crate::server_rights::OPEN.into());
        }
    }
    if let (ProfileProxy::Comes(_), Some(socks)) = (&proxy, socks) {
        settings.insert("socks".to_owned(), socks);
    }
    Ok((toml::to_string(&settings)?, proxy == ProfileProxy::Stays))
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
    use PathBuf;

    fn allowed(text: &str) -> Option<String> {
        let settings: toml::Table = text.parse().unwrap();
        Some(settings["options"].get(crate::server_rights::OPTION)?.as_str()?.to_owned())
    }

    /// Nor does any profile say that somebody sets a server now.
    #[test]
    fn what_sets_a_server_never_comes_with_settings() {
        let text = "[options]\nkey = \"abc\"\nnd-set-server-key = \"abc\"\nnd-set-server-by = \"{}\"\n";
        for whole in [false, true] {
            let (taken, _) = settled(text, whole, whole, false).unwrap();
            assert!(taken.contains("key = \"abc\"") && !taken.contains("nd-set-server"), "{taken}");
        }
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
            let taken = settled(text, false, false, false).unwrap().0;
            assert_eq!(allowed(&taken).as_deref(), Some("none"), "{text}");
            assert!(taken.contains("key = \"abc\""), "{taken}");
            // Nor does one that comes whole
            assert_eq!(allowed(&settled(text, false, true, false).unwrap().0).as_deref(), Some("none"), "{text}");
            // The service looks at an administrator's server itself
            assert_eq!(allowed(&settled(text, true, true, false).unwrap().0), None, "{text}");
        }
        let joined = "[options]\nkey = \"abc\"\nnd-allowed-server = \"none\"\n";
        assert_eq!(allowed(&settled(joined, true, true, false).unwrap().0).as_deref(), Some("none"));
        for text in ["", "options = 5\n"] {
            assert_eq!(allowed(&settled(text, false, false, false).unwrap().0).as_deref(), Some("none"), "{text}");
        }
        // The error has nothing of the text
        let err = settled("[options]\nkey = \"hidden", false, false, false).unwrap_err();
        assert!(!format!("{err:?}").contains("hidden"), "{err:?}");
    }

    /// A profile with everything in it, and root's places for it.
    struct Profile {
        dir: PathBuf,
    }

    const KEY_FILE: &str = "enc_id = \"id\"\npassword = \"p\"\nsalt = \"s\"\nkey_pair = [[1], [2]]\n";
    const SETTINGS: &str = "unlock_pin = \"1\"\ntrusted_devices = \"d\"\n\n[socks]\nproxy = \"proxy.example:1080\"\n\n[options]\ncustom-rendezvous-server = \"desk.example\"\nkey = \"abc\"\ntheme = \"dark\"\n2fa = \"t\"\nbot = \"b\"\napprove-mode = \"password\"\nenable-terminal = \"N\"\nwhitelist = \"10.0.0.1\"\nnd-allowed-server = \"abc\"\n";

    impl Profile {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nd-import-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let profile = Self { dir };
            std::fs::create_dir_all(profile.of_person("")).unwrap();
            note_new_install(&profile.of_root("NeoDesk.toml")).unwrap();
            std::fs::write(profile.of_person("NeoDesk.toml"), KEY_FILE).unwrap();
            std::fs::write(profile.of_person("NeoDesk2.toml"), SETTINGS).unwrap();
            profile
        }

        fn of_person(&self, name: &str) -> PathBuf {
            self.dir.join("person/.config/neodesk").join(name)
        }

        fn of_root(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        fn take(&self, administrator: bool) -> ResultType<()> {
            let me = unsafe { libc::getuid() };
            self.take_of(me, &|uid| uid == me && administrator)
        }

        fn take_of(&self, uid: u32, administrator: &dyn Fn(u32) -> bool) -> ResultType<()> {
            let root = [self.of_root("NeoDesk.toml"), self.of_root("NeoDesk2.toml")];
            take_of(&self.of_person(""), uid, [&root[0], &root[1]], administrator)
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

    /// The ID, the key, the server, the open settings and what only narrows come
    /// from everybody, the password and what else is locked from an
    /// administrator.
    #[test]
    fn a_persons_profile_brings_nothing_else_that_is_locked() {
        let profile = Profile::new("person");
        profile.take(false).unwrap();
        let (key, settings) = (profile.table("NeoDesk.toml"), profile.table("NeoDesk2.toml"));
        assert_eq!(key.keys().collect::<Vec<_>>(), ["enc_id", "key_pair"]);
        assert_eq!(settings.keys().collect::<Vec<_>>(), ["options"]);
        let options = settings["options"].as_table().unwrap();
        let open = [
            "custom-rendezvous-server",
            "enable-terminal",
            "key",
            crate::server_rights::OPTION,
            OPTION_PROXY_NOTE,
            OPTION_LOCKS_LEFT,
            crate::server_rights::NEW_SERVICE,
            "theme",
            "whitelist",
        ];
        assert_eq!(options.keys().collect::<Vec<_>>(), open);
        assert_eq!((options["enable-terminal"].as_str(), options["whitelist"].as_str()), (Some("N"), Some("10.0.0.1")));
        assert_eq!(options[crate::server_rights::OPTION].as_str(), Some("none"));
        assert_eq!(options[OPTION_LOCKS_LEFT].as_str(), Some("2fa"));
        assert_eq!(options[OPTION_PROXY_NOTE].as_str(), Some("left"));
    }

    /// The whole proxy comes with an https API address, and the note has its host
    /// and port. With http it comes with a whole profile only.
    #[test]
    fn the_proxy_of_a_person_comes_with_an_https_api() {
        const SOCKS: &str = "proxy = \"anna:hidden@192.0.2.7:1080\"\nusername = \"anna\"\npassword = \"hidden\"\n";
        for (options, administrator, update, comes) in [
            ("api-server = \"https://desk.example\"\ncustom-rendezvous-server = \"desk.example\"\n", false, false, true),
            ("api-server = \"http://desk.example\"\n", false, false, false),
            ("custom-rendezvous-server = \"desk.example\"\n", false, false, false),
            ("theme = \"dark\"\n", false, false, true),
            ("api-server = \"http://desk.example\"\n", true, false, true),
            ("api-server = \"http://desk.example\"\n", false, true, true),
        ] {
            let profile = Profile::new("proxy");
            if update {
                std::fs::remove_file(mark_of(&profile.of_root("NeoDesk.toml"))).unwrap();
            }
            let text = format!("[socks]\n{SOCKS}\n[options]\nallow-insecure-tls-fallback = \"Y\"\nnd-install-proxy = \"x\"\n{options}");
            std::fs::write(profile.of_person("NeoDesk2.toml"), text).unwrap();
            profile.take(administrator).unwrap();
            let settings = profile.table("NeoDesk2.toml");
            let case = format!("{options}, administrator {administrator}, update {update}");
            assert_eq!(settings.get("socks").and_then(|socks| socks.as_table()), comes.then(|| SOCKS.parse().unwrap()).as_ref(), "{case}");
            let whole = administrator || update;
            let note = if whole { "x" } else if comes { "192.0.2.7:1080" } else { "left" };
            assert_eq!(settings["options"][OPTION_PROXY_NOTE].as_str(), Some(note), "{case}");
            assert_eq!(settings["options"].get("allow-insecure-tls-fallback").is_some(), whole, "{case}");
        }
    }

    /// Before the install a person hears that their proxy stays behind, once it
    /// does and while no service has their key.
    #[test]
    fn a_person_hears_before_the_install_that_the_proxy_stays() {
        use crate::ipc::device_key_tests::{lock, write_key_pair_to_file, ConfigFilesGuard};
        const PERSON: u32 = 65534;
        let _lock = lock();
        let _files = ConfigFilesGuard::new();
        let (public, secret) = hbb_common::sodiumoxide::crypto::sign::gen_keypair();
        let key = (secret.0.to_vec(), public.0.to_vec());
        let (none, http) = ((Vec::new(), Vec::new()), "http://desk.example");
        for (uid, has_key, proxy, api, says) in [
            (PERSON, true, "192.0.2.7:1080", http, true),
            (PERSON, true, "192.0.2.7:1080", "https://desk.example", false),
            (PERSON, true, "", http, false),
            (PERSON, false, "192.0.2.7:1080", http, false),
            (0, true, "192.0.2.7:1080", http, false),
        ] {
            write_key_pair_to_file(if has_key { &key } else { &none });
            let settings: config::Config2 =
                toml::from_str(&format!("socks = {{ proxy = \"{proxy}\" }}\noptions = {{ api-server = \"{api}\" }}")).unwrap();
            config::store_path(config::Config2::file(), settings).unwrap();
            let said = before_install_for(uid);
            assert_eq!(said.is_some(), says, "{uid}, key {has_key}, {proxy:?}, {api}");
            assert!(said.map_or(true, |said| !said.is_empty() && !said.contains("nd-") && !said.contains("192.0.2.7")));
        }
    }

    #[test]
    fn an_administrators_profile_comes_whole() {
        let profile = Profile::new("admin");
        profile.take(true).unwrap();
        assert_eq!(profile.table("NeoDesk.toml"), KEY_FILE.parse::<toml::Table>().unwrap());
        // The note about the server is the service's own
        let settings = SETTINGS.replace("nd-allowed-server = \"abc\"\n", "nd-new-service = \"profile\"\n");
        assert_eq!(profile.table("NeoDesk2.toml"), settings.parse::<toml::Table>().unwrap());
    }

    /// Without the note of a new install everything comes, whoever's it is. The
    /// server isn't allowed by that.
    #[test]
    fn a_persons_profile_comes_whole_on_an_update() {
        let profile = Profile::new("update");
        std::fs::remove_file(mark_of(&profile.of_root("NeoDesk.toml"))).unwrap();
        profile.take(false).unwrap();
        assert_eq!(profile.table("NeoDesk.toml"), KEY_FILE.parse::<toml::Table>().unwrap());
        let settings = SETTINGS
            .replace("nd-allowed-server = \"abc\"", "nd-allowed-server = \"none\"\nnd-new-service = \"profile\"");
        assert_eq!(profile.table("NeoDesk2.toml"), settings.parse::<toml::Table>().unwrap());
    }

    /// The home page hears of it only when something stayed behind.
    #[test]
    fn the_note_says_what_stayed_behind() {
        let note = |text: &str, password: bool| {
            let settings: toml::Table = settled(text, false, false, password).unwrap().0.parse().unwrap();
            settings["options"].get(OPTION_LOCKS_LEFT).and_then(|note| note.as_str()).map(str::to_owned)
        };
        let open = "unlock_pin = \"\"\n\n[options]\ntheme = \"dark\"\nenable-terminal = \"N\"\nwhitelist = \"192.0.2.7\"\napprove-mode = \"\"\nnd-locks-left = \"Y\"\n";
        assert_eq!(note(open, false), None);
        assert_eq!(note(open, true).as_deref(), Some("Y"));
        for locked in ["unlock_pin = \"1\"", "socks = { proxy = \"p\" }\noptions.key = \"k\"\noptions.api-server = \"http://a\"", "options.bot = \"b\"", "options.enable-terminal = \"Y\"", "options.whitelist = \"w\""] {
            assert_eq!(note(locked, false).as_deref(), Some("Y"), "{locked}");
        }
        assert_eq!(note("options.2fa = \"t\"", false).as_deref(), Some("2fa"));
    }

    /// The folder and the files are the named account's, or nothing comes.
    #[test]
    fn the_settings_of_another_account_are_refused() {
        let profile = Profile::new("owner");
        let me = unsafe { libc::getuid() };
        assert!(profile.take_of(me + 1, &|_| true).is_err() && profile.is_left());
        // One of the files alone
        let folder = Folder::open(&profile.of_person("")).unwrap().unwrap();
        let root = [profile.of_root("NeoDesk.toml"), profile.of_root("NeoDesk2.toml")];
        let names = [root[0].file_name().unwrap(), root[1].file_name().unwrap()];
        assert!(take_over(&folder, Some(me + 1), names, [&root[0], &root[1]], &|_| true).is_err());
        assert!(profile.is_left());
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
        assert!(persons_folder(&folder, unsafe { libc::getuid() }).unwrap().is_some());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A settings folder reached through a link into another account's home
    /// brings nothing, whoever that account is.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_into_another_account_is_not_the_persons_folder() {
        if !nix::unistd::geteuid().is_root() {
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
        for uid in [0, 65534] {
            assert!(persons_folder(&folder, uid).is_err(), "{uid}");
        }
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
        note_new_install(&targets[0]).unwrap();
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
