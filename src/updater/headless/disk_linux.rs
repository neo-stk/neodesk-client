//! What a Headless update does with files on Linux (disk_windows.rs has the
//! same for Windows).

use super::trial::{Place, Trial};
use hbb_common::{anyhow::Context, bail, log, ResultType};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// The name of the program's file.
pub(crate) const PROGRAM: &str = "neodesk";

/// Which file has a name: another one there has another word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Id(u64, u64);

pub(crate) fn id(path: &Path) -> Option<Id> {
    fs::metadata(path).map(|found| Id(found.dev(), found.ino())).ok()
}

pub(crate) fn same_volume(a: &Path, b: &Path) -> ResultType<bool> {
    Ok(fs::metadata(a)?.dev() == fs::metadata(b)?.dev())
}

/// Whether nothing more fits on the disk.
pub(crate) fn is_full(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(hbb_common::libc::ENOSPC | hbb_common::libc::EDQUOT))
}

/// Gives `file` the name `path`, in one step and on the disk.
pub(crate) fn rename_durable(file: &Path, path: &Path) -> ResultType<()> {
    fs::rename(file, path).with_context(|| format!("can't replace {}", path.display()))?;
    sync_dir(parent(path)?)
}

pub(crate) fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    fs::read(path)
}

pub(crate) fn sync_dir(dir: &Path) -> ResultType<()> {
    fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("can't sync {}", dir.display()))
}

pub(crate) fn parent(path: &Path) -> ResultType<&Path> {
    path.parent()
        .with_context(|| format!("{} has no folder", path.display()))
}

/// The name a file has until it is on the disk. systemd reads no unit whose
/// name starts with a dot.
pub(crate) fn unfinished(path: &Path) -> ResultType<PathBuf> {
    let name = path
        .file_name()
        .with_context(|| format!("{} has no name", path.display()))?;
    Ok(path.with_file_name(format!(".{}.nd-new", name.to_string_lossy())))
}

/// Gives `path` a content that `fill` writes, in one step: a reader and a
/// power loss see the old file or the new one, whole.
fn put(path: &Path, mode: u32, fill: impl FnOnce(&mut fs::File) -> ResultType<()>) -> ResultType<()> {
    let temp = unfinished(path)?;
    remove(&temp)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)
        .with_context(|| format!("can't write {}", temp.display()))?;
    fill(&mut file)?;
    // The mode of open is narrowed by the umask
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp, path).with_context(|| format!("can't write {}", path.display()))?;
    sync_dir(parent(path)?)
}

pub(crate) fn write_durable(path: &Path, content: &[u8], mode: u32) -> ResultType<()> {
    put(path, mode, |file| Ok(file.write_all(content)?))
}

pub(crate) fn copy_durable(from: &Path, to: &Path, mode: u32) -> ResultType<()> {
    let mut source =
        fs::File::open(from).with_context(|| format!("can't read {}", from.display()))?;
    put(to, mode, |file| {
        std::io::copy(&mut source, file)?;
        Ok(())
    })
}

/// Removes a file, a link or a folder. Nothing there is fine.
pub(crate) fn remove(path: &Path) -> ResultType<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) => Err(err),
    };
    match removed {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).with_context(|| format!("can't remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// A folder this account alone can use. One that is a link, or somebody
/// else's, is not taken over.
pub(crate) fn private_dir(path: &Path) -> ResultType<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(err) if err.kind() != ErrorKind::AlreadyExists => return Err(err.into()),
        _ => {}
    }
    let found = fs::symlink_metadata(path)?;
    let me = unsafe { hbb_common::libc::geteuid() };
    if !found.is_dir() || found.uid() != me {
        bail!("{} is not a folder of this account", path.display());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub(crate) fn second_name(of: &Path, name: &Path) -> ResultType<()> {
    // What is left of the copy
    remove(&unfinished(name)?)?;
    remove(name)?;
    fs::hard_link(of, name).with_context(|| format!("can't write {}", name.display()))
}

/// Whether the kernel has SELinux on, enforcing or not.
fn selinux() -> bool {
    Path::new("/sys/fs/selinux/enforce").exists()
}

fn label(program: &str, args: &[&std::ffi::OsStr]) {
    match std::process::Command::new(program).args(args).output() {
        Ok(done) if done.status.success() => {}
        Ok(done) => log::warn!("{program}: {}", String::from_utf8_lossy(&done.stderr).trim()),
        Err(err) => log::warn!("{program}: {err}"),
    }
}

/// Gives a file that is about to become `BIN` the SELinux label `BIN` has,
/// before the rename: a power loss right after it leaves no program systemd
/// may not start.
pub(crate) fn keep_rights(place: &Place, file: &Path) -> ResultType<()> {
    if selinux() {
        let mut reference = std::ffi::OsString::from("--reference=");
        reference.push(&place.bin);
        label("chcon", &[&reference, file.as_os_str()]);
    }
    Ok(())
}

/// The labels of the policy, once everything has its name.
pub(crate) fn settle_rights(place: &Place, trial: &Trial) {
    if selinux() {
        label("restorecon", &["-F".as_ref(), place.bin.as_os_str()]);
        for unit in &trial.units {
            label("restorecon", &["-F".as_ref(), place.units.join(unit).as_os_str()]);
        }
    }
}

/// An exclusive lock that ends with the process at the latest.
pub(crate) struct Lock(#[allow(dead_code)] fs::File);

/// None while somebody else has it.
pub(crate) fn lock(place: &Place) -> ResultType<Option<Lock>> {
    use std::os::fd::AsRawFd;
    private_dir(&place.data)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(hbb_common::libc::O_NOFOLLOW)
        .open(place.lock_file())?;
    let flags = hbb_common::libc::LOCK_EX | hbb_common::libc::LOCK_NB;
    if unsafe { hbb_common::libc::flock(file.as_raw_fd(), flags) } == 0 {
        return Ok(Some(Lock(file)));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == ErrorKind::WouldBlock {
        return Ok(None);
    }
    Err(err.into())
}

/// The package pre-install scripts take this same short lock before
/// claiming the installation. The trial lock can be held for hours.
pub(crate) fn install_lock(place: &Place) -> ResultType<Lock> {
    use std::os::fd::AsRawFd;
    private_dir(&place.data)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(hbb_common::libc::O_NOFOLLOW)
        .open(place.takeover_lock_file())?;
    if unsafe { hbb_common::libc::flock(file.as_raw_fd(), hbb_common::libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(Lock(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn install_lock_serializes_in_private_dir_and_refuses_symlinks() {
        let root = std::env::temp_dir().join(format!("nd-takeover-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let place = Place {
            bin: root.join(PROGRAM),
            units: root.join("units"),
            data: root.join("update"),
        };
        let guard = install_lock(&place).unwrap();
        assert_eq!(fs::metadata(&place.data).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(place.takeover_lock_file()).unwrap().mode() & 0o777,
            0o600
        );
        // A second opener cannot take an exclusive flock while guard is held.
        let other = fs::File::open(place.takeover_lock_file()).unwrap();
        let flags = hbb_common::libc::LOCK_EX | hbb_common::libc::LOCK_NB;
        assert_ne!(unsafe { hbb_common::libc::flock(other.as_raw_fd(), flags) }, 0);
        drop(guard);
        // A process that another test starts has a copy of the lock until its exec
        let free = (0..500).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            unsafe { hbb_common::libc::flock(other.as_raw_fd(), flags) == 0 }
        });
        assert!(free, "the lock outlives its guard");
        drop(other);
        // Symlink at takeover.lock is refused via O_NOFOLLOW.
        let decoy = root.join("decoy");
        fs::write(&decoy, "").unwrap();
        fs::remove_file(place.takeover_lock_file()).unwrap();
        std::os::unix::fs::symlink(&decoy, place.takeover_lock_file()).unwrap();
        assert!(install_lock(&place).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
