//! What a Headless update does with files on Windows (disk_linux.rs has the
//! same for Linux).
//!
//! A virus scanner may hold a file that was just written for some seconds,
//! so what fails for that reason is tried again for a while.

use super::trial::{Place, Trial};
use crate::{
    onboard::install_file::Ace,
    platform::windows::{admins_alone, owner_and_dacl},
};
use hbb_common::{anyhow::Context, bail, log, ResultType};
use std::{
    fs,
    io::{self, ErrorKind, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{
            ERROR_ACCESS_DENIED, ERROR_DIR_NOT_EMPTY, ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL,
            ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, ERROR_USER_MAPPED_FILE, GENERIC_WRITE,
            HANDLE,
        },
        Security::{
            GetFileSecurityW, GetSecurityDescriptorControl, SetFileSecurityW,
            SetSecurityDescriptorControl, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            SECURITY_DESCRIPTOR_CONTROL, SE_DACL_AUTO_INHERITED, SE_DACL_AUTO_INHERIT_REQ,
        },
        Storage::FileSystem::{
            GetFileInformationByHandle, MoveFileExW, BY_HANDLE_FILE_INFORMATION,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, MOVEFILE_REPLACE_EXISTING,
            MOVEFILE_WRITE_THROUGH,
        },
    },
};

/// The name of the program's file.
pub(crate) const PROGRAM: &str = "neodesk.exe";
/// How long a file that somebody holds is waited for.
const HELD: Duration = Duration::from_secs(10);
/// Before it is tried again.
const AGAIN: Duration = Duration::from_millis(250);

const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Whether somebody has the file open, or runs it.
pub(crate) fn is_held(err: &io::Error) -> bool {
    let held = [
        ERROR_ACCESS_DENIED,
        ERROR_SHARING_VIOLATION,
        ERROR_LOCK_VIOLATION,
        ERROR_USER_MAPPED_FILE,
        ERROR_DIR_NOT_EMPTY,
    ];
    err.raw_os_error().map_or(false, |code| held.iter().any(|held| held.0 as i32 == code))
}

/// Does `what`, again for `limit` while the file is held.
fn unheld<T>(limit: Duration, mut what: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let since = Instant::now();
    loop {
        match what() {
            Err(err) if is_held(&err) && since.elapsed() < limit => std::thread::sleep(AGAIN),
            done => return done,
        }
    }
}

/// Which file has a name. An install by hand writes into the file that is
/// there, so what it says about its content counts as well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Id {
    volume: u32,
    index: u64,
    size: u64,
    written: u64,
}

pub(crate) fn id(path: &Path) -> Option<Id> {
    // Asks for no right on the content, so a program that runs says it too
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)
        .ok()?;
    let mut found = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut found) }.ok()?;
    let whole = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    Some(Id {
        volume: found.dwVolumeSerialNumber,
        index: whole(found.nFileIndexHigh, found.nFileIndexLow),
        size: whole(found.nFileSizeHigh, found.nFileSizeLow),
        written: whole(found.ftLastWriteTime.dwHighDateTime, found.ftLastWriteTime.dwLowDateTime),
    })
}

pub(crate) fn same_volume(a: &Path, b: &Path) -> ResultType<bool> {
    let volume = |path: &Path| {
        id(path).map(|id| id.volume).with_context(|| format!("can't look at {}", path.display()))
    };
    Ok(volume(a)? == volume(b)?)
}

/// Whether nothing more fits on the disk.
pub(crate) fn is_full(err: &io::Error) -> bool {
    let full = [ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL];
    err.raw_os_error().map_or(false, |code| full.iter().any(|full| full.0 as i32 == code))
}

/// Gives `file` the name `path`, in one step. Returns once it is on the disk.
/// Fails at once when somebody runs the program at `path`.
pub(crate) fn rename_now(file: &Path, path: &Path) -> io::Result<()> {
    let (from, to) = (wide(file), wide(path));
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    // Windows' own number in an HRESULT, for what somebody holds
    .map_err(|err| io::Error::from_raw_os_error(err.code().0 & 0xffff))?;
    if let Some(dir) = path.parent() {
        let _ = sync_dir(dir);
    }
    Ok(())
}

pub(crate) fn read(path: &Path) -> io::Result<Vec<u8>> {
    unheld(HELD, || fs::read(path))
}

/// The rename is on the disk already (MOVEFILE_WRITE_THROUGH). This also
/// writes what NTFS still has of the folder.
pub(crate) fn sync_dir(dir: &Path) -> ResultType<()> {
    let synced = fs::OpenOptions::new()
        .access_mode(GENERIC_WRITE.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(dir)
        .and_then(|dir| dir.sync_all());
    if let Err(err) = synced {
        log::debug!("{} isn't written out: {err}", dir.display());
    }
    Ok(())
}

pub(crate) fn parent(path: &Path) -> ResultType<&Path> {
    path.parent()
        .with_context(|| format!("{} has no folder", path.display()))
}

/// The name a file has until it is on the disk.
pub(crate) fn unfinished(path: &Path) -> ResultType<PathBuf> {
    let name = path
        .file_name()
        .with_context(|| format!("{} has no name", path.display()))?;
    Ok(path.with_file_name(format!(".{}.nd-new", name.to_string_lossy())))
}

/// Gives `path` a content that `fill` writes, in one step: a reader and a
/// power loss see the old file or the new one, whole.
fn put(path: &Path, fill: impl FnOnce(&mut fs::File) -> ResultType<()>) -> ResultType<()> {
    let temp = unfinished(path)?;
    remove(&temp)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .with_context(|| format!("can't write {}", temp.display()))?;
    fill(&mut file)?;
    file.sync_all()?;
    drop(file);
    unheld(HELD, || rename_now(&temp, path))
        .with_context(|| format!("can't write {}", path.display()))
}

/// `_mode` is Linux's: here a file has the rights of its folder.
pub(crate) fn write_durable(path: &Path, content: &[u8], _mode: u32) -> ResultType<()> {
    put(path, |file| Ok(file.write_all(content)?))
}

pub(crate) fn copy_durable(from: &Path, to: &Path, _mode: u32) -> ResultType<()> {
    let mut source = unheld(HELD, || fs::File::open(from))
        .with_context(|| format!("can't read {}", from.display()))?;
    put(to, |file| {
        io::copy(&mut source, file)?;
        Ok(())
    })
}

/// Removes a file or a folder. Nothing there is fine.
pub(crate) fn remove(path: &Path) -> ResultType<()> {
    let removed = unheld(HELD, || match fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) => Err(err),
    });
    match removed {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("can't remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Waits until nobody holds `file` any more, for [`HELD`] at the most: a
/// scanner looks at a program that is new. Afterwards the swap takes a moment.
pub(crate) fn wait_until_free(file: &Path) {
    let free = unheld(HELD, || fs::OpenOptions::new().read(true).write(true).share_mode(0).open(file));
    if let Err(err) = free {
        log::warn!("{} is still held: {err}", file.display());
    }
}

/// A folder that only SYSTEM and Administrators can open, whatever its parent
/// passes on. One that is a link, or somebody else's, is not taken over.
pub(crate) fn private_dir(path: &Path) -> ResultType<()> {
    match crate::headless::windows::make_private_dir(path) {
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
        made => made.with_context(|| format!("can't make {}", path.display()))?,
    }
    check_private(path)
}

/// Whether a folder is as [`private_dir`] makes it; the error says why not.
pub(crate) fn check_private(path: &Path) -> ResultType<()> {
    let found = fs::symlink_metadata(path)?;
    if !found.is_dir() || found.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        bail!("{} is not a folder", path.display());
    }
    let (owner, dacl) = owner_and_dacl(path)?;
    if !is_private(owner.as_deref(), dacl.as_deref()) {
        bail!(
            "{} is open to others than SYSTEM and Administrators, its owner is {}",
            path.display(),
            owner.as_deref().unwrap_or("unknown")
        );
    }
    Ok(())
}

/// Whether SYSTEM or Administrators own it and nobody else has a right to it,
/// not even to read. No access list lets everyone in.
fn is_private(owner: Option<&str>, dacl: Option<&[Ace]>) -> bool {
    let ours = |sid: &str| sid == SYSTEM || sid == ADMINISTRATORS;
    owner.map_or(false, ours)
        && dacl.map_or(false, |dacl| dacl.iter().all(|ace| !ace.allow || ours(&ace.sid)))
}

/// Whether the program the updater service runs can only come from SYSTEM or
/// an administrator: the file and every folder down to it.
pub(crate) fn check_updater(place: &Place) -> ResultType<()> {
    let program = place.old_bin();
    admins_alone(parent(&place.bin)?)?;
    for dir in [place.data.as_path(), &place.stage(), parent(&program)?] {
        check_private(dir)?;
    }
    admins_alone(&program)
}

/// Gives a file that is about to become `BIN` the rights `BIN` has: a rename
/// leaves a file the ones of the folder it was made in, here the updater's,
/// where the accounts whose shells the program starts may not read it.
/// Without a `BIN` it gets what its folder passes on.
pub(crate) fn keep_rights(place: &Place, file: &Path) -> ResultType<()> {
    if place.bin.exists() {
        return copy_rights(&place.bin, file);
    }
    let sample = unfinished(&place.bin)?;
    remove(&sample)?;
    fs::File::create(&sample)?;
    let copied = copy_rights(&sample, file);
    remove(&sample)?;
    copied
}

/// The access list as it is, with the word for each entry whether it came
/// from the folder. SetNamedSecurityInfo would take those from the folder
/// `to` is in.
fn copy_rights(from: &Path, to: &Path) -> ResultType<()> {
    let failed = |what: &str, path: &Path| {
        let err = io::Error::last_os_error();
        hbb_common::anyhow::anyhow!("can't {what} the rights of {}: {err}", path.display())
    };
    let (source, target) = (wide(from), wide(to));
    let mut size = 0;
    unsafe {
        // Fails for want of room and says how much it takes
        let _ = GetFileSecurityW(PCWSTR(source.as_ptr()), DACL_SECURITY_INFORMATION.0, None, 0, &mut size);
        if size == 0 {
            return Err(failed("read", from));
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let rights = PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast());
        if !GetFileSecurityW(PCWSTR(source.as_ptr()), DACL_SECURITY_INFORMATION.0, Some(rights), size, &mut size).as_bool() {
            return Err(failed("read", from));
        }
        let (mut control, mut revision) = (0u16, 0u32);
        GetSecurityDescriptorControl(rights, &mut control, &mut revision)?;
        if control & SE_DACL_AUTO_INHERITED.0 != 0 {
            // Without the request Windows drops the word on the list itself
            let both = SECURITY_DESCRIPTOR_CONTROL(SE_DACL_AUTO_INHERITED.0 | SE_DACL_AUTO_INHERIT_REQ.0);
            SetSecurityDescriptorControl(rights, both, both)?;
        }
        if !SetFileSecurityW(PCWSTR(target.as_ptr()), DACL_SECURITY_INFORMATION, rights).as_bool() {
            return Err(failed("set", to));
        }
    }
    Ok(())
}

/// Linux has something left to do once everything has its name.
pub(crate) fn settle_rights(_place: &Place, _trial: &Trial) {}

/// An exclusive lock that ends with the process at the latest.
pub(crate) struct Lock(#[allow(dead_code)] fs::File);

/// Only Linux has package pre-install scripts that race with the swap.
pub(crate) struct InstallLock;

pub(crate) fn install_lock(_place: &Place) -> ResultType<InstallLock> {
    Ok(InstallLock)
}

/// None while somebody else has it.
pub(crate) fn lock(place: &Place) -> ResultType<Option<Lock>> {
    private_dir(&place.data)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(place.lock_file())?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock(file))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn ace(sid: &str) -> Ace {
        Ace { sid: sid.to_owned(), mask: 0x0012_0089, allow: true, inherit_only: false }
    }

    #[test]
    fn a_folder_somebody_else_may_even_read_is_not_private() {
        let ours = [ace(SYSTEM), ace(ADMINISTRATORS)];
        let users = [ace(SYSTEM), ace(ADMINISTRATORS), ace("S-1-5-32-545")];
        assert!(is_private(Some(SYSTEM), Some(&ours)));
        assert!(is_private(Some(ADMINISTRATORS), Some(&ours)));
        assert!(!is_private(Some(ADMINISTRATORS), Some(&users)));
        // The owner may always change the list
        assert!(!is_private(Some("S-1-5-21-1-2-3-1001"), Some(&ours)));
        assert!(!is_private(None, Some(&ours)));
        assert!(!is_private(Some(SYSTEM), None));
    }

    fn sddl(path: &Path) -> String {
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &format!("(Get-Acl -LiteralPath '{}').Sddl", path.display())])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        text[text.find("D:").unwrap_or_else(|| panic!("{text}"))..].to_owned()
    }

    /// The updater's folder is closed, and the program that comes out of it
    /// has the rights of the one it replaces.
    #[test]
    fn the_new_program_has_the_rights_of_the_old_one() {
        if !crate::platform::is_elevated(None).unwrap_or(false) {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "a runner is elevated");
            eprintln!("skipped: the folder belongs to administrators");
            return;
        }
        let root = std::env::temp_dir().join(format!("nd-rights-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        // As Program Files passes it on
        let users = Command::new("icacls")
            .arg(&root)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)RX"])
            .status()
            .unwrap();
        assert!(users.success());
        let place = Place { bin: root.join(PROGRAM), units: PathBuf::new(), data: root.join("update") };
        fs::write(&place.bin, "old").unwrap();
        let before = sddl(&place.bin);
        assert!(before.contains("ID;") && before.contains(";BU)"), "{before}");
        private_dir(&place.data).unwrap();
        let new = place.data.join("new.exe");
        write_durable(&new, b"new", 0).unwrap();
        assert!(!sddl(&new).contains(";BU)"), "{}", sddl(&new));
        keep_rights(&place, &new).unwrap();
        rename_now(&new, &place.bin).unwrap();
        assert_eq!(sddl(&place.bin), before);
        // A scanner took the program away
        write_durable(&new, b"again", 0).unwrap();
        fs::remove_file(&place.bin).unwrap();
        keep_rights(&place, &new).unwrap();
        rename_now(&new, &place.bin).unwrap();
        assert_eq!(sddl(&place.bin), before);
        // Somebody opened the folder
        let opened = Command::new("icacls")
            .arg(&place.data)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)RX"])
            .status()
            .unwrap();
        assert!(opened.success());
        assert!(private_dir(&place.data).is_err());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_somebody_holds_is_waited_for() {
        let path = std::env::temp_dir().join(format!("nd-held-{}", uuid::Uuid::new_v4()));
        fs::write(&path, "x").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let err = fs::remove_file(&path).unwrap_err();
        assert!(is_held(&err), "{err}");
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            drop(held);
        });
        remove(&path).unwrap();
        ends.join().unwrap();
        assert!(!path.exists());
    }
}
