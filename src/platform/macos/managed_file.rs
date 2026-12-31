//! The installed Companion's install-time file on a Mac
//! (onboard/install_file.rs): `companion=Y` with the server that manages
//! the computer, its key and its API address. The app and its background
//! service take their settings from the signed-in person. So the file lies
//! where only root writes, and it counts only while that is so. The same goes
//! for the key the service signs with (root_channel.rs) and its wrapped Secure
//! Enclave key (attestation/macos.rs), which nobody else may read either.
//!
//! It is written with an administrator's password, by the background
//! service's install, or by an administrator or a device management system
//! as root. The service runs work as root only for the server named in it.
//!
//! Std only, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/managed_file.rs`.

use std::path::{Path, PathBuf};

const FILE_NAME: &str = "neodesk-install.txt";
const KEY_NAME: &str = "service-key";
const ATTEST_KEY_NAME: &str = "attest-key";
/// The most of the file that is read
const MAX_SIZE: u64 = 16 * 1024;

/// The folder of the app named `app_name`.
pub fn folder(app_name: &str) -> PathBuf {
    Path::new("/Library/Application Support").join(app_name)
}

pub fn path(app_name: &str) -> PathBuf {
    in_folder(&folder(app_name))
}

pub fn in_folder(folder: &Path) -> PathBuf {
    folder.join(FILE_NAME)
}

/// The file with the service's own key.
pub fn key_path(app_name: &str) -> PathBuf {
    folder(app_name).join(KEY_NAME)
}

/// The file with the wrapped Secure Enclave key (attestation/macos.rs).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn attest_key_path(app_name: &str) -> PathBuf {
    folder(app_name).join(ATTEST_KEY_NAME)
}

/// What decides whether only root can change an entry of the file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub uid: u32,
    pub mode: u32,
    pub link: bool,
    /// It has an access control list that allows somebody something, beyond
    /// the mode
    pub allows: bool,
}

/// Whether only root can change `entry`: root's own, no link, writable by
/// no group and nobody else, and with no list that says otherwise.
pub fn only_root_writes(entry: Entry) -> bool {
    entry.uid == 0 && !entry.link && !entry.allows && entry.mode & 0o022 == 0
}

/// Whether the entry at `path` has a list with an entry that allows. The
/// lists macOS itself puts on folders only deny (`group:everyone deny
/// delete`). A list that can't be read counts as one that allows.
#[cfg(target_os = "macos")]
fn has_allowing_list(path: &Path) -> bool {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
        fn acl_get_entry(list: *mut c_void, which: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
        fn acl_free(list: *mut c_void) -> c_int;
    }
    // sys/acl.h
    const ACL_TYPE_EXTENDED: c_int = 0x100;
    const ACL_FIRST_ENTRY: c_int = 0;
    const ACL_NEXT_ENTRY: c_int = -1;
    const ACL_EXTENDED_DENY: c_int = 2;
    const ENOENT: i32 = 2;
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    unsafe {
        let list = acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED);
        if list.is_null() {
            // No list at all
            return std::io::Error::last_os_error().raw_os_error() != Some(ENOENT);
        }
        let (mut allows, mut which) = (false, ACL_FIRST_ENTRY);
        let mut entry = std::ptr::null_mut();
        while !allows && acl_get_entry(list, which, &mut entry) == 0 {
            let mut tag = 0;
            allows = acl_get_tag_type(entry, &mut tag) != 0 || tag != ACL_EXTENDED_DENY;
            which = ACL_NEXT_ENTRY;
        }
        acl_free(list);
        allows
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn has_allowing_list(_: &Path) -> bool {
    false
}

#[cfg(unix)]
fn entry_of(path: &Path) -> std::io::Result<Entry> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)?;
    Ok(Entry { uid: meta.uid(), mode: meta.mode(), link: meta.file_type().is_symlink(), allows: has_allowing_list(path) })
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

/// Whether the file at `path` is root's alone, to read as well.
#[cfg(unix)]
pub fn is_private_to_root(path: &Path) -> bool {
    entry_of(path).map_or(false, |entry| entry.mode & 0o077 == 0)
        && matches!(writable_by_others(path, Path::new("/")), Ok(None))
}

/// `text` as one word for /bin/sh.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// The commands, run as root, that write `text` as the file of `app_name`.
/// The file takes its place whole: the service may read it at any time.
pub fn write_commands(app_name: &str, text: &str) -> String {
    let folder = quoted(&folder(app_name).to_string_lossy());
    let file = quoted(&path(app_name).to_string_lossy());
    let new = quoted(&format!("{}.new", path(app_name).to_string_lossy()));
    format!(
        "if [ -L {folder} ]; then /bin/rm {folder}; fi; \
         /bin/mkdir -p {folder} && {own} {folder} && /bin/chmod -N {folder} && /bin/chmod 0755 {folder} && \
         /bin/rm -f {new} && printf '%s' {text} > {new} && {own} {new} && /bin/chmod 0644 {new} && \
         /bin/mv -f {new} {file};",
        own = "/usr/sbin/chown root:wheel",
        text = quoted(text),
    )
}

/// The command, run as root, that removes the file and the service's key:
/// without the service nothing manages the computer any more, and the person
/// can pick a server.
pub fn remove_command(app_name: &str) -> String {
    let quoted = |path: PathBuf| quoted(&path.to_string_lossy());
    format!("/bin/rm -f {} {};", quoted(path(app_name)), quoted(key_path(app_name)))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_what_root_alone_can_change_counts() {
        let root = Entry { uid: 0, mode: 0o100644, link: false, allows: false };
        assert!(only_root_writes(root));
        for changed in [
            Entry { uid: 501, ..root },
            Entry { mode: 0o100664, ..root },
            Entry { mode: 0o100646, ..root },
            // A sticky folder everyone writes to, as /tmp is
            Entry { mode: 0o41777, ..root },
            Entry { link: true, ..root },
            // The mode says nothing about an access list
            Entry { allows: true, ..root },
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
    fn an_access_list_that_lets_another_write_shows_in_the_group_bits() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nd-managed-acl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(FILE_NAME);
        std::fs::write(&file, "product=headless\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        // 0600 alone: the mode gives write to nobody but the owner
        assert_eq!(entry_of(&file).unwrap().mode & 0o022, 0);
        let set = std::process::Command::new("setfacl")
            .args(["-m", "u:1:w", &file.to_string_lossy()])
            .output();
        match set {
            Ok(out) if out.status.success() => {
                // A named-user entry forces a POSIX mask, which Linux keeps in
                // the group permission bits, so only_root_writes sees the
                // write without reading the list itself (design: 0o022 covers
                // the mask).
                let entry = entry_of(&file).unwrap();
                assert_ne!(entry.mode & 0o022, 0, "the list's write shows in the mode");
                assert!(!only_root_writes(Entry { uid: 0, ..entry }), "a root file with such a list is refused");
            }
            _ => eprintln!("skipped: setfacl is not available on this system"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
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
