//! The install of the background service takes over the profile of the person
//! who installs it, where root has none yet: the file with the device's key and
//! the permanent password, and the one with the settings, the unlock PIN and
//! the 2FA secret. The key and the settings come from everybody. The password,
//! the PIN and the 2FA secret come together, and only from the profile of an
//! administrator, whoever approved the install.
//!
//! Nor does a profile say whom an administrator allowed: that is the service's
//! own note (server_rights.rs). The server of a person who is no administrator
//! isn't allowed by the install, nor is one an administrator only joined by an
//! invite.
//!
//! On Linux root reads the person's files itself. On a Mac the install script
//! copies them, with their owner, into root's own folder first.

#[cfg(target_os = "linux")]
use super::linux::is_administrator;
use hbb_common::{bail, config, libc, toml, ResultType};
use std::{
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

/// The argument of the command an install runs as root.
#[cfg(target_os = "linux")]
pub const TAKE_ARG: &str = "--take-settings";

/// `neodesk --take-settings <folder>`, run by the install as root: `folder` is
/// the person's settings folder. None for any other command. It comes before
/// anything that reads this process's settings, as that would make root some.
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
    // The files the service will read. $HOME can still be the person's under
    // sudo, so it is set to root's own first
    let Some(home) = hbb_common::platform::linux::get_home_dir_trusted() else {
        bail!("root has no home folder");
    };
    std::env::set_var("HOME", home);
    std::env::remove_var("XDG_CONFIG_HOME");
    let root = [config::Config::file(), config::Config2::file()];
    let [Some(key), Some(settings)] = [root[0].file_name(), root[1].file_name()] else {
        bail!("root has no settings folder");
    };
    if let Some(folder) = root[0].parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
    }
    take_over(
        [&person.join(key), &person.join(settings)],
        [&root[0], &root[1]],
        &is_administrator,
    )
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
    let taken = take_over([&copies[0], &copies[1]], [key, settings], administrator);
    for copy in copies {
        let _ = std::fs::remove_file(copy);
    }
    taken
}

/// Puts the two files of a profile, the one with the key and the one with the
/// settings, in root's places. A file root has already stays.
fn take_over(from: [&Path; 2], to: [&Path; 2], administrator: &dyn Fn(u32) -> bool) -> ResultType<()> {
    let find = |i: usize| match to[i].symlink_metadata() {
        Ok(_) => Ok(None),
        Err(_) => read(from[i]),
    };
    let (key, settings) = (find(0)?, find(1)?);
    let by_administrator = [&key, &settings].into_iter().flatten().all(|found| administrator(found.owner));
    // Both are read before one is written: a profile comes as a whole
    let key = key.map(|found| key_file(&found.text, by_administrator)).transpose()?;
    let settings = settings.map(|found| settled(&found.text, by_administrator)).transpose()?;
    for (text, to) in [key, settings].into_iter().zip(to) {
        if let Some(text) = text {
            crate::response::write_private(to, text.as_bytes())?;
        }
    }
    Ok(())
}

/// A file of the person, and whose it is.
struct Found {
    text: String,
    owner: u32,
}

/// The file at `path`, None without one. The owner is that of the open file,
/// so another file put at `path` meanwhile changes nothing, and a link there
/// isn't followed.
fn read(path: &Path) -> ResultType<Option<Found>> {
    let opened = std::fs::OpenOptions::new()
        .read(true)
        // A pipe there doesn't hold up the install
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let found = file.metadata()?;
    if !found.is_file() {
        bail!("the settings to take over are no file");
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(Some(Found { text, owner: found.uid() }))
}

/// The file with the key as root takes it over.
fn key_file(text: &str, by_administrator: bool) -> ResultType<String> {
    let mut file: toml::Table = text.parse()?;
    if !by_administrator {
        file.remove("password");
        file.remove("salt");
    }
    Ok(toml::to_string(&file)?)
}

/// The file with the settings as root takes it over.
fn settled(text: &str, by_administrator: bool) -> ResultType<String> {
    let mut settings: toml::Table = text.parse()?;
    let options = settings.entry("options").or_insert_with(|| toml::Table::new().into());
    if !options.is_table() {
        *options = toml::Table::new().into();
    }
    if let Some(options) = options.as_table_mut() {
        if !by_administrator {
            for name in config::SECRET_OPTIONS {
                options.remove(*name);
            }
        }
        let text = |value: Option<&toml::Value>| value.and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        let noted = text(options.remove(crate::server_rights::OPTION).as_ref());
        let key = text(options.get(hbb_common::config::keys::OPTION_KEY));
        if !crate::server_rights::import_allows(by_administrator, &noted, &key) {
            // An administrator's server counts from the first start on
            options.insert(crate::server_rights::OPTION.to_owned(), crate::server_rights::OPEN.into());
        }
    }
    if !by_administrator {
        settings.remove("unlock_pin");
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
            let taken = settled(text, false).unwrap();
            assert_eq!(allowed(&taken).as_deref(), Some("none"), "{text}");
            assert!(taken.contains("key = \"abc\""), "{taken}");
            // The service looks at an administrator's server itself
            assert_eq!(allowed(&settled(text, true).unwrap()), None, "{text}");
        }
        let joined = "[options]\nkey = \"abc\"\nnd-allowed-server = \"none\"\n";
        assert_eq!(allowed(&settled(joined, true).unwrap()).as_deref(), Some("none"));
        for text in ["", "options = 5\n"] {
            assert_eq!(allowed(&settled(text, false).unwrap()).as_deref(), Some("none"), "{text}");
        }
        assert!(settled("[options\nkey = ", false).is_err());
    }

    /// A profile with everything in it, and root's places for it.
    struct Profile {
        dir: std::path::PathBuf,
    }

    impl Profile {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nd-import-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let profile = Self { dir };
            std::fs::write(profile.of_person("NeoDesk.toml"), "enc_id = \"id\"\npassword = \"p\"\nsalt = \"s\"\nkey_pair = [[1], [2]]\n").unwrap();
            std::fs::write(
                profile.of_person("NeoDesk2.toml"),
                "unlock_pin = \"1\"\n\n[options]\nkey = \"abc\"\n2fa = \"t\"\nnd-allowed-server = \"abc\"\n",
            )
            .unwrap();
            profile
        }

        fn of_person(&self, name: &str) -> std::path::PathBuf {
            self.dir.join(format!("person-{name}"))
        }

        fn of_root(&self, name: &str) -> std::path::PathBuf {
            self.dir.join(name)
        }

        fn take(&self, administrator: bool) -> ResultType<()> {
            let me = unsafe { libc::getuid() };
            take_over(
                [&self.of_person("NeoDesk.toml"), &self.of_person("NeoDesk2.toml")],
                [&self.of_root("NeoDesk.toml"), &self.of_root("NeoDesk2.toml")],
                &|uid| uid == me && administrator,
            )
        }

        fn table(&self, name: &str) -> toml::Table {
            std::fs::read_to_string(self.of_root(name)).unwrap().parse().unwrap()
        }
    }

    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_password_the_pin_and_the_2fa_secret_come_together_from_an_administrator() {
        for administrator in [true, false] {
            let profile = Profile::new(if administrator { "admin" } else { "person" });
            profile.take(administrator).unwrap();
            let (key, settings) = (profile.table("NeoDesk.toml"), profile.table("NeoDesk2.toml"));
            assert!(key.contains_key("key_pair") && key.contains_key("enc_id"));
            assert_eq!(settings["options"]["key"].as_str(), Some("abc"));
            assert_eq!(key.contains_key("password"), administrator);
            assert_eq!(key.contains_key("salt"), administrator);
            assert_eq!(settings.contains_key("unlock_pin"), administrator);
            assert_eq!(settings["options"].get("2fa").is_some(), administrator);
            let allowed = settings["options"].get(crate::server_rights::OPTION).and_then(|v| v.as_str());
            assert_eq!(allowed, if administrator { None } else { Some("none") });
        }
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

        let profile = Profile::new("link");
        let elsewhere = profile.dir.join("elsewhere");
        std::fs::rename(profile.of_person("NeoDesk.toml"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, profile.of_person("NeoDesk.toml")).unwrap();
        assert!(profile.take(true).is_err());
        // Nor does half of a profile come
        assert!(!profile.of_root("NeoDesk.toml").exists() && !profile.of_root("NeoDesk2.toml").exists());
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
