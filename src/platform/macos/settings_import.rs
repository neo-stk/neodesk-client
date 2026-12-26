//! The install of the background service takes over the settings of the person
//! who installs it, when root has none yet. The install script copies their file
//! next to the place it belongs, with its owner, into root's own folder. This
//! puts it there, without the word that an administrator allowed the server:
//! that is the service's own note (server_rights.rs). The server of a person who
//! is no administrator isn't allowed by the install, nor is one an
//! administrator only joined by an invite.

use hbb_common::{toml, ResultType};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Where the script puts the copy for the settings file `target`.
fn staged(target: &Path) -> PathBuf {
    target.with_extension("import")
}

/// `service --take-settings <file>`, run by the install as root. Nothing to do
/// without a copy: root had settings before.
pub fn take(target: &Path) -> ResultType<()> {
    take_from(&staged(target), target, &is_administrator)
}

fn take_from(copy: &Path, target: &Path, administrator: &dyn Fn(u32) -> bool) -> ResultType<()> {
    let found = match std::fs::symlink_metadata(copy) {
        Ok(found) => found,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let text = found.is_file().then(|| std::fs::read_to_string(copy));
    let _ = std::fs::remove_file(copy);
    let Some(text) = text else {
        hbb_common::bail!("the settings to take over are no file");
    };
    let settings = settled(&text?, administrator(found.uid()))?;
    crate::response::write_private(target, settings.as_bytes())?;
    Ok(())
}

/// The settings in `text` as root takes them over.
fn settled(text: &str, by_administrator: bool) -> ResultType<String> {
    let mut settings: toml::Table = text.parse()?;
    let options = settings.entry("options").or_insert_with(|| toml::Table::new().into());
    if !options.is_table() {
        *options = toml::Table::new().into();
    }
    if let Some(options) = options.as_table_mut() {
        let text = |value: Option<&toml::Value>| value.and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        let noted = text(options.remove(crate::server_rights::OPTION).as_ref());
        let key = text(options.get(hbb_common::config::keys::OPTION_KEY));
        if !crate::server_rights::import_allows(by_administrator, &noted, &key) {
            // An administrator's server counts from the first start on
            options.insert(crate::server_rights::OPTION.to_owned(), crate::server_rights::OPEN.into());
        }
    }
    Ok(toml::to_string(&settings)?)
}

/// Whether the account `uid` is root or in the Mac's group of administrators.
/// An account that can't be read is not.
pub(crate) fn is_administrator(uid: u32) -> bool {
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

    #[test]
    fn the_copys_owner_decides_and_the_copy_goes() {
        let dir = std::env::temp_dir().join(format!("nd-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("NeoDesk2.toml");
        let me = unsafe { hbb_common::libc::getuid() };
        // Root had settings before: there is no copy, and they stay
        std::fs::write(&target, "kept").unwrap();
        take(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
        std::fs::write(staged(&target), "[options]\nkey = \"abc\"\n").unwrap();
        take_from(&staged(&target), &target, &|uid| uid != me).unwrap();
        assert_eq!(allowed(&std::fs::read_to_string(&target).unwrap()).as_deref(), Some("none"));
        assert!(!staged(&target).exists());
        // One that can't be read as settings is not taken, and doesn't stay
        std::fs::write(staged(&target), "[options").unwrap();
        assert!(take_from(&staged(&target), &target, &|_| true).is_err());
        assert!(!staged(&target).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
