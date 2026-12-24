//! The installed Companion's install-time file on a Mac
//! (onboard/install_file.rs): `companion=Y` with the server that manages
//! the computer, its key and its API address. The app and its background
//! service run from /Applications, which every administrator's process can
//! write, and take their settings from the signed-in person. So the file
//! lies where only root writes, and it counts only while that is so.
//!
//! It is written with an administrator's password, by the background
//! service's install, or by an administrator or a device management system
//! as root. The service runs work as root only for the server named in it.
//!
//! Std only, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/managed_file.rs`.

use std::path::{Path, PathBuf};

const FILE_NAME: &str = "neodesk-install.txt";
/// The most of the file that is read
const MAX_SIZE: u64 = 16 * 1024;

/// The folder of the app named `app_name`.
pub fn folder(app_name: &str) -> PathBuf {
    Path::new("/Library/Application Support").join(app_name)
}

pub fn path(app_name: &str) -> PathBuf {
    folder(app_name).join(FILE_NAME)
}

/// What decides whether only root can change an entry of the file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub uid: u32,
    pub mode: u32,
    pub link: bool,
}

/// Whether only root can change `entry`: root's own, no link, writable by
/// no group and nobody else.
pub fn only_root_writes(entry: Entry) -> bool {
    entry.uid == 0 && !entry.link && entry.mode & 0o022 == 0
}

#[cfg(unix)]
fn entry_of(path: &Path) -> std::io::Result<Entry> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)?;
    Ok(Entry { uid: meta.uid(), mode: meta.mode(), link: meta.file_type().is_symlink() })
}

/// The first of `path` and the folders above it, up to and with `top`, that
/// someone other than root can change; None when there is none.
#[cfg(unix)]
pub fn writable_by_others(path: &Path, top: &Path) -> std::io::Result<Option<PathBuf>> {
    for part in path.ancestors() {
        if !only_root_writes(entry_of(part)?) {
            return Ok(Some(part.to_owned()));
        }
        if part == top {
            return Ok(None);
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the path is not below its top folder"))
}

/// The file's text. Err says why a file that is there doesn't count.
#[cfg(unix)]
pub fn read(path: &Path) -> Result<Option<String>, String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    if let Err(err) = std::fs::symlink_metadata(path) {
        return match err.kind() {
            std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(err.to_string()),
        };
    }
    match writable_by_others(path, Path::new("/")) {
        Ok(None) => {}
        Ok(Some(part)) => return Err(format!("someone other than root can change {}", part.display())),
        Err(err) => return Err(err.to_string()),
    }
    // Nobody but root can put another file there any more
    let file = std::fs::File::open(path).map_err(|err| err.to_string())?;
    let meta = file.metadata().map_err(|err| err.to_string())?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err("it is no plain file".to_owned());
    }
    let mut text = String::new();
    file.take(MAX_SIZE).read_to_string(&mut text).map_err(|err| err.to_string())?;
    Ok(Some(text))
}

/// `text` as one word for /bin/sh.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The commands, run as root, that write `text` as the file of `app_name`
/// and give root the app's bundle: whoever could change the bundle could
/// change what the service runs as root.
pub fn write_commands(app_name: &str, text: &str) -> String {
    let folder = quoted(&folder(app_name).to_string_lossy());
    let file = quoted(&path(app_name).to_string_lossy());
    let bundle = quoted(&format!("/Applications/{app_name}.app"));
    format!(
        "if [ -L {folder} ]; then /bin/rm {folder}; fi; \
         /bin/mkdir -p {folder} && /usr/sbin/chown root:wheel {folder} && /bin/chmod 0755 {folder} && \
         /bin/rm -f {file} && printf '%s' {text} > {file} && \
         /usr/sbin/chown root:wheel {file} && /bin/chmod 0644 {file}; \
         if [ -d {bundle} ]; then /usr/sbin/chown -hR root:wheel {bundle}; /bin/chmod -R go-w {bundle}; fi;",
        text = quoted(text),
    )
}

/// The command, run as root, that removes the file: without the service
/// nothing manages the computer any more, and the person can pick a server.
pub fn remove_command(app_name: &str) -> String {
    format!("/bin/rm -f {};", quoted(&path(app_name).to_string_lossy()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_what_root_alone_can_change_counts() {
        let root = Entry { uid: 0, mode: 0o100644, link: false };
        assert!(only_root_writes(root));
        for changed in [
            Entry { uid: 501, ..root },
            Entry { mode: 0o100664, ..root },
            Entry { mode: 0o100646, ..root },
            // A sticky folder everyone writes to, as /tmp is
            Entry { mode: 0o41777, ..root },
            Entry { link: true, ..root },
        ] {
            assert!(!only_root_writes(changed), "{changed:?}");
        }
    }

    #[test]
    fn a_file_of_the_persons_or_below_a_folder_of_theirs_is_not_read() {
        let dir = std::env::temp_dir().join(format!("nd-managed-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(FILE_NAME);
        assert_eq!(read(&file), Ok(None), "no file is no error");
        std::fs::write(&file, "companion=Y\nserver=evil.example\n").unwrap();
        assert!(read(&file).unwrap_err().contains("someone other than root"));
        std::fs::remove_dir_all(&dir).unwrap();
        // A file of the system's own passes
        if writable_by_others(Path::new("/etc/hosts"), Path::new("/")).unwrap().is_none() {
            assert!(read(Path::new("/etc/hosts")).unwrap().is_some());
        }
    }

    #[test]
    fn values_stay_inside_their_word_in_the_root_script() {
        let marker = std::env::temp_dir().join(format!("nd-managed-marker-{}", std::process::id()));
        let text = format!("server=x'; touch {}; echo '\nkey=$(id)`id`\n", marker.display());
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf '%s' {}", quoted(&text)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), text);
        assert!(!marker.exists());
        let commands = write_commands("It's Support", "a=b\n");
        assert!(commands.contains(r"'/Library/Application Support/It'\''s Support/neodesk-install.txt'"));
    }
}
