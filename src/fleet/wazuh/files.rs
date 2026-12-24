//! The agent's folders, reached and used through folder handles
//! (docs/wazuh-agent-job.md, "Files in the agent's folder").
//!
//! `/var/ossec/etc` belongs to Wazuh's own account, which can put
//! anything at any name in it. So nothing found there is trusted: the
//! client walks to `/var/ossec` through handles without following links,
//! checking that root owns each folder and nobody else can write it, takes
//! the handle of `etc` from there, and opens every file relative to that
//! handle. A read takes only a regular file with one link and a bounded
//! amount of it, and never waits on a pipe, and notes which file it read.
//! A write makes a new file exclusively in a staging folder of root's
//! under `/var/ossec`, which Wazuh's account can't enter, sets fixed owner
//! and mode on it there, checks that the name in `etc` still holds the
//! file that was read, and renames the new file into `etc` in one step.
//! Nothing is copied from the file it replaces, and nothing is changed by
//! path.

use std::{
    ffi::CString,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path},
    time::SystemTime,
};

use hbb_common::libc;

/// Why something in the agent's folder is not used. It ends `ensure` with
/// `agent_folder_unsafe`.
#[derive(Debug)]
pub struct Unsafe(pub &'static str);

impl std::fmt::Display for Unsafe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Unsafe {}

fn unsafe_err(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Other, Unsafe(what))
}

/// What made `err` unsafe, if that was it.
pub fn unsafe_reason(err: &io::Error) -> Option<&'static str> {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<Unsafe>())
        .map(|u| u.0)
}

/// Who the folders on the way must belong to. In production the walk
/// starts at `/` and every folder belongs to root; tests start below a
/// temporary folder of their own user.
#[derive(Clone, Debug)]
pub struct Trust {
    pub base: std::path::PathBuf,
    pub owner: u32,
}

impl Trust {
    pub fn system() -> Self {
        Trust {
            base: "/".into(),
            owner: 0,
        }
    }
}

/// The owner, group and mode a written file gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

fn cstr(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| unsafe_err("name"))
}

/// One plain name: no `/`, not `.` or `..`.
fn leaf(name: &str) -> io::Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(unsafe_err("name"));
    }
    cstr(name.as_bytes())
}

fn fstat(fd: RawFd) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

fn kind(st: &libc::stat) -> u32 {
    st.st_mode as u32 & libc::S_IFMT as u32
}

fn open_dir_at(dir: RawFd, name: &CString) -> io::Result<OwnedFd> {
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        // ELOOP: a link; ENOTDIR: something else than a folder
        return Err(match err.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => unsafe_err("folder_link"),
            _ => err,
        });
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A folder on the trusted way: a folder, owned by the trusted owner,
/// writable by nobody else.
fn trusted(st: &libc::stat, owner: u32) -> io::Result<()> {
    if kind(st) != libc::S_IFDIR as u32 {
        return Err(unsafe_err("not_a_folder"));
    }
    if st.st_uid != owner {
        return Err(unsafe_err("folder_owner"));
    }
    if st.st_mode as u32 & 0o022 != 0 {
        return Err(unsafe_err("folder_writable"));
    }
    Ok(())
}

/// Which file a name held: device, inode, size and modification time.
/// A replace goes ahead only while the name still holds the file that
/// was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
    size: i64,
    mtime: (i64, i64),
}

impl FileId {
    fn of(st: &libc::stat) -> FileId {
        FileId {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            size: st.st_size as i64,
            mtime: (st.st_mtime as i64, st.st_mtime_nsec as i64),
        }
    }
}

/// A folder held open.
#[derive(Debug)]
pub struct Dir {
    fd: OwnedFd,
}

/// The name of the staging folder in `/var/ossec`.
pub const STAGING: &str = ".neodesk-staging";

/// A folder of root's (mode 0700) in `/var/ossec`, made fresh for one
/// job: new files are written and given their rights there, out of reach
/// of Wazuh's account, before they are renamed into `etc`. Removed when
/// dropped.
#[derive(Debug)]
pub struct Staging {
    parent: OwnedFd,
    dir: Dir,
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = empty(&self.dir);
        if let Ok(name) = leaf(STAGING) {
            unsafe { libc::unlinkat(self.parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        }
    }
}

/// A second descriptor of `fd`, close-on-exec like every descriptor of
/// this process: a program another thread starts meanwhile (the message
/// window, as the person) never inherits it. Negative on failure.
fn dup_cloexec(fd: std::os::unix::io::RawFd) -> std::os::unix::io::RawFd {
    unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) }
}

/// Removes every name in `dir` (files and links, not followed).
fn empty(dir: &Dir) -> io::Result<()> {
    let fd = dup_cloexec(dir.fd.as_raw_fd());
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        unsafe { libc::close(fd) };
        return Err(io::Error::last_os_error());
    }
    let mut names = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_owned());
        }
    }
    unsafe { libc::closedir(stream) };
    for name in names {
        if unsafe { libc::unlinkat(dir.fd.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            unsafe { libc::unlinkat(dir.fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        }
    }
    Ok(())
}

impl Dir {
    /// Walks from `trust.base` to `path` (which must lie below it) without
    /// following links, each folder on the way and `path` itself owned by
    /// `trust.owner` and writable by nobody else.
    pub fn open_trusted(path: &Path, trust: &Trust) -> io::Result<Dir> {
        let rest = path
            .strip_prefix(&trust.base)
            .map_err(|_| unsafe_err("outside"))?;
        let base = cstr(trust.base.as_os_str().as_bytes())?;
        let fd = unsafe {
            libc::open(
                base.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
        trusted(&fstat(dir.as_raw_fd())?, trust.owner)?;
        for part in rest.components() {
            let Component::Normal(name) = part else {
                return Err(unsafe_err("name"));
            };
            dir = open_dir_at(dir.as_raw_fd(), &cstr(name.as_bytes())?)?;
            trusted(&fstat(dir.as_raw_fd())?, trust.owner)?;
        }
        Ok(Dir { fd: dir })
    }

    /// Makes the staging folder in this folder (`/var/ossec`, opened by
    /// [`Dir::open_trusted`], so root's and writable by nobody else): what
    /// a crashed run left there is removed first, never used. The new
    /// folder must be `owner`'s with mode 0700.
    pub fn staging(&self, owner: u32) -> io::Result<Staging> {
        let name = leaf(STAGING)?;
        if let Ok(old) = open_dir_at(self.fd.as_raw_fd(), &name) {
            empty(&Dir { fd: old })?;
        }
        let parent = self.fd.as_raw_fd();
        if unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENOENT) => {}
                // Not a folder: a file or link of a crashed run, removed
                Some(libc::ENOTDIR) => {
                    if unsafe { libc::unlinkat(parent, name.as_ptr(), 0) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                _ => return Err(err),
            }
        }
        if unsafe { libc::mkdirat(parent, name.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let dir = Dir {
            fd: open_dir_at(parent, &name)?,
        };
        // The staging folder removes itself through its own handle of
        // this folder
        let held = unsafe { libc::fcntl(parent, libc::F_DUPFD_CLOEXEC, 0) };
        if held < 0 {
            return Err(io::Error::last_os_error());
        }
        let staging = Staging {
            parent: unsafe { OwnedFd::from_raw_fd(held) },
            dir,
        };
        if unsafe { libc::fchmod(staging.dir.fd.as_raw_fd(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let st = fstat(staging.dir.fd.as_raw_fd())?;
        if kind(&st) != libc::S_IFDIR as u32
            || st.st_uid != owner
            || st.st_mode as u32 & 0o7777 != 0o700
        {
            return Err(unsafe_err("staging"));
        }
        Ok(staging)
    }

    /// A folder inside this one, without following a link. Its owner is
    /// not checked: `etc` belongs to Wazuh's account.
    pub fn open_dir(&self, name: &str) -> io::Result<Dir> {
        let fd = open_dir_at(self.fd.as_raw_fd(), &leaf(name)?)?;
        if fstat(fd.as_raw_fd())?.st_mode as u32 & 0o002 != 0 {
            return Err(unsafe_err("folder_writable"));
        }
        Ok(Dir { fd })
    }

    /// Opens a regular file with one link for reading; None when there is
    /// none. Never follows a link and never waits on a pipe.
    fn open_file(&self, name: &str) -> io::Result<Option<(std::fs::File, libc::stat)>> {
        let fd = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                leaf(name)?.as_ptr(),
                libc::O_RDONLY
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC
                    | libc::O_NOCTTY,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err(unsafe_err("link")),
                _ => Err(err),
            };
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let st = fstat(file.as_raw_fd())?;
        if kind(&st) != libc::S_IFREG as u32 {
            return Err(unsafe_err("not_a_file"));
        }
        if st.st_nlink != 1 {
            return Err(unsafe_err("links"));
        }
        Ok(Some((file, st)))
    }

    /// The whole file, at most `max` bytes; a larger one is unsafe.
    pub fn read(&self, name: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
        Ok(self.read_id(name, max)?.map(|(bytes, _)| bytes))
    }

    /// The whole file as [`Dir::read`], and which file it was.
    pub fn read_id(&self, name: &str, max: u64) -> io::Result<Option<(Vec<u8>, FileId)>> {
        let Some((file, st)) = self.open_file(name)? else {
            return Ok(None);
        };
        if st.st_size as u64 > max {
            return Err(unsafe_err("too_large"));
        }
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max {
            bytes.iter_mut().for_each(|b| *b = 0);
            return Err(unsafe_err("too_large"));
        }
        Ok(Some((bytes, FileId::of(&st))))
    }

    /// Which file the name holds now; None when there is none. Anything
    /// but a regular file with one link is unsafe.
    pub fn current(&self, name: &str) -> io::Result<Option<FileId>> {
        let target = leaf(name)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                target.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(libc::ENOENT) {
                Ok(None)
            } else {
                Err(err)
            };
        }
        if kind(&st) != libc::S_IFREG as u32 {
            return Err(unsafe_err("not_a_file"));
        }
        if st.st_nlink != 1 {
            return Err(unsafe_err("links"));
        }
        Ok(Some(FileId::of(&st)))
    }

    /// The first `max` bytes of the file, however large it is.
    pub fn read_prefix(&self, name: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
        let Some((file, _)) = self.open_file(name)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(max).read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    /// When the file was last written; None when there is none.
    pub fn modified(&self, name: &str) -> io::Result<Option<SystemTime>> {
        let Some((file, _)) = self.open_file(name)? else {
            return Ok(None);
        };
        file.metadata()?.modified().map(Some)
    }

    /// Whether the file is there with exactly `bytes`, `owner`'s ids and
    /// mode. Anything unsafe at the name is an error.
    pub fn holds(&self, name: &str, bytes: &[u8], owner: Owner) -> io::Result<bool> {
        let Some((file, st)) = self.open_file(name)? else {
            return Ok(false);
        };
        if st.st_uid != owner.uid
            || st.st_gid != owner.gid
            || st.st_mode as u32 & 0o7777 != owner.mode
            || st.st_size as u64 != bytes.len() as u64
        {
            return Ok(false);
        }
        let mut old = Vec::with_capacity(bytes.len());
        file.take(bytes.len() as u64 + 1).read_to_end(&mut old)?;
        let same = old == bytes;
        old.iter_mut().for_each(|b| *b = 0);
        Ok(same)
    }

    /// Replaces the file `name` with `bytes`: a new file made exclusively
    /// under a random name in `staging`, given `owner`'s ids and mode,
    /// synced, and renamed over the name once the name still holds
    /// `expect` (the file that was read; None: no file). Otherwise nothing
    /// changes and the error is `file_changed`. Gives the new file.
    pub fn replace(
        &self,
        staging: &Staging,
        name: &str,
        bytes: &[u8],
        owner: Owner,
        expect: Option<FileId>,
    ) -> io::Result<FileId> {
        let target = leaf(name)?;
        let tmp = leaf(&format!("{name}.{}", uuid::Uuid::new_v4().simple()))?;
        let stage = staging.dir.fd.as_raw_fd();
        let fd = unsafe {
            libc::openat(
                stage,
                tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let written = (|| -> io::Result<FileId> {
            file.write_all(bytes)?;
            if unsafe { libc::fchown(file.as_raw_fd(), owner.uid, owner.gid) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { libc::fchmod(file.as_raw_fd(), owner.mode as libc::mode_t) } != 0 {
                return Err(io::Error::last_os_error());
            }
            file.sync_all()?;
            let new = FileId::of(&fstat(file.as_raw_fd())?);
            #[cfg(test)]
            tests::before_rename(self, name);
            if self.current(name)? != expect {
                return Err(unsafe_err("file_changed"));
            }
            if unsafe { libc::renameat(stage, tmp.as_ptr(), self.fd.as_raw_fd(), target.as_ptr()) }
                != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(new)
        })();
        if written.is_err() {
            unsafe { libc::unlinkat(stage, tmp.as_ptr(), 0) };
            return written;
        }
        unsafe { libc::fsync(self.fd.as_raw_fd()) };
        written
    }

    /// Removes the file `name` once it still holds `expect`; nothing when
    /// it holds no file and none is expected. Otherwise `file_changed`.
    pub fn remove_expected(&self, name: &str, expect: Option<FileId>) -> io::Result<()> {
        if self.current(name)? != expect {
            return Err(unsafe_err("file_changed"));
        }
        if expect.is_none() {
            return Ok(());
        }
        self.remove(name)
    }

    /// Removes the name from this folder; nothing when it isn't there. A
    /// link is removed, never followed.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        let target = leaf(name)?;
        if unsafe { libc::unlinkat(self.fd.as_raw_fd(), target.as_ptr(), 0) } != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ENOENT) {
                return Err(err);
            }
        }
        Ok(())
    }
}

/// How deep [`Dir::remove_tree`] goes; Wazuh's folders are far less deep.
const MAX_DEPTH: usize = 32;

impl Dir {
    /// Removes the folder `name` in this folder with everything in it.
    /// Nothing is followed: a link (also one at `name` itself) is removed
    /// as a name, a folder is entered through its handle only when it is
    /// one, and never one on another file system (a mount point ends the
    /// removal with `mount`). Nothing when the name isn't there.
    pub fn remove_tree(&self, name: &str) -> io::Result<()> {
        let target = leaf(name)?;
        let child = match open_dir_at(self.fd.as_raw_fd(), &target) {
            Ok(fd) => Dir { fd },
            Err(err) if err.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
            // A link or a file at the name: the name goes
            Err(err) if unsafe_reason(&err) == Some("folder_link") => {
                return unlink(self, &target, 0);
            }
            Err(err) => return Err(err),
        };
        // The folder may be a mount of its own; nothing inside it on
        // another file system is entered
        let dev = fstat(child.fd.as_raw_fd())?.st_dev;
        empty_tree(&child, dev, 0)?;
        unlink(self, &target, libc::AT_REMOVEDIR)
    }
}

fn unlink(dir: &Dir, name: &CString, flags: libc::c_int) -> io::Result<()> {
    if unsafe { libc::unlinkat(dir.fd.as_raw_fd(), name.as_ptr(), flags) } != 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOENT) {
            return Err(err);
        }
    }
    Ok(())
}

/// The names in a folder, without `.` and `..`.
fn names_in(dir: &Dir) -> io::Result<Vec<CString>> {
    let fd = unsafe { libc::fcntl(dir.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        unsafe { libc::close(fd) };
        return Err(io::Error::last_os_error());
    }
    // A duplicated descriptor shares its position: start at the top
    unsafe { libc::rewinddir(stream) };
    let mut names = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_owned());
        }
    }
    unsafe { libc::closedir(stream) };
    Ok(names)
}

/// Removes everything in `dir`, which is on the device `dev`.
fn empty_tree(dir: &Dir, dev: libc::dev_t, depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(unsafe_err("too_deep"));
    }
    if fstat(dir.fd.as_raw_fd())?.st_dev != dev {
        return Err(unsafe_err("mount"));
    }
    for name in names_in(dir)? {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                dir.fd.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                continue;
            }
            return Err(err);
        }
        if kind(&st) == libc::S_IFDIR as u32 {
            // Entered through its handle, so a swap after the look above
            // can't lead anywhere else
            let child = Dir {
                fd: open_dir_at(dir.fd.as_raw_fd(), &name)?,
            };
            empty_tree(&child, dev, depth + 1)?;
            unlink(dir, &name, libc::AT_REMOVEDIR)?;
        } else {
            unlink(dir, &name, 0)?;
        }
    }
    Ok(())
}

/// The id of the group `wazuh`; None when there is none.
pub fn wazuh_gid() -> Option<u32> {
    let name = CString::new("wazuh").ok()?;
    let group = unsafe { libc::getgrnam(name.as_ptr()) };
    if group.is_null() {
        None
    } else {
        Some(unsafe { (*group).gr_gid })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    struct Tree {
        root: PathBuf,
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn me() -> (u32, u32) {
        unsafe { (libc::geteuid(), libc::getegid()) }
    }

    /// The staging folder's second descriptor is close-on-exec, so a
    /// program started meanwhile never inherits it (#977).
    #[test]
    fn the_second_folder_descriptor_is_never_inherited() {
        let dir = std::fs::File::open(std::env::temp_dir()).unwrap();
        let fd = dup_cloexec(dir.as_raw_fd());
        assert!(fd >= 0);
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        unsafe { libc::close(fd) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "flags {flags}");
    }

    /// root/var/ossec/etc, all ours and 0750 but etc 0770
    fn tree() -> (Tree, Trust) {
        let root = std::env::temp_dir().join(format!(
            "neodesk-wazuh-files-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("var/ossec/etc")).unwrap();
        for (dir, mode) in [
            ("", 0o755),
            ("var", 0o755),
            ("var/ossec", 0o750),
            ("var/ossec/etc", 0o770),
        ] {
            std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }
        let trust = Trust {
            base: root.clone(),
            owner: me().0,
        };
        (Tree { root }, trust)
    }

    fn etc(t: &Tree, trust: &Trust) -> io::Result<Dir> {
        Dir::open_trusted(&t.root.join("var/ossec"), trust)?.open_dir("etc")
    }

    fn staging(t: &Tree, trust: &Trust) -> Staging {
        Dir::open_trusted(&t.root.join("var/ossec"), trust)
            .unwrap()
            .staging(trust.owner)
            .unwrap()
    }

    thread_local! {
        static HOOK: std::cell::RefCell<Option<Box<dyn Fn(&Dir, &str)>>> =
            std::cell::RefCell::new(None);
    }

    /// Runs the test's hook between the new file's rights and the rename.
    pub(super) fn before_rename(dir: &Dir, name: &str) {
        HOOK.with(|h| {
            if let Some(f) = h.borrow().as_ref() {
                f(dir, name)
            }
        });
    }

    fn names(path: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(path)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        v.sort();
        v
    }

    fn owner(mode: u32) -> Owner {
        let (uid, gid) = me();
        Owner { uid, gid, mode }
    }

    fn reason(r: io::Result<impl std::fmt::Debug>) -> &'static str {
        match r {
            Err(err) => unsafe_reason(&err).unwrap_or("not unsafe"),
            Ok(v) => panic!("taken: {v:?}"),
        }
    }

    #[test]
    fn a_plain_file_is_read_and_replaced_with_the_fixed_mode() {
        let (t, trust) = tree();
        let etc_path = t.root.join("var/ossec/etc");
        std::fs::write(etc_path.join("ossec.conf"), b"<ossec_config/>\n").unwrap();
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        assert_eq!(
            dir.read("ossec.conf", 100).unwrap().as_deref(),
            Some(&b"<ossec_config/>\n"[..])
        );
        assert_eq!(dir.read("missing", 100).unwrap(), None);
        dir.replace(
            &st,
            "ossec.conf",
            b"new",
            owner(0o660),
            dir.current("ossec.conf").ok().flatten(),
        )
        .unwrap();
        let meta = std::fs::metadata(etc_path.join("ossec.conf")).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o660);
        assert_eq!(std::fs::read(etc_path.join("ossec.conf")).unwrap(), b"new");
        assert!(dir.holds("ossec.conf", b"new", owner(0o660)).unwrap());
        assert!(!dir.holds("ossec.conf", b"new", owner(0o640)).unwrap());
        assert!(!dir.holds("ossec.conf", b"old", owner(0o660)).unwrap());
        let left: Vec<_> = std::fs::read_dir(&etc_path)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("neodesk-"))
            .collect();
        assert!(left.is_empty(), "temporary files left: {left:?}");
    }

    #[test]
    fn a_link_at_any_name_is_refused() {
        let (t, trust) = tree();
        let etc_path = t.root.join("var/ossec/etc");
        let outside = t.root.join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, etc_path.join("client.keys")).unwrap();
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        assert_eq!(reason(dir.read("client.keys", 100)), "link");
        assert_eq!(reason(dir.read_prefix("client.keys", 100)), "link");
        assert_eq!(reason(dir.holds("client.keys", b"x", owner(0o640))), "link");
        assert_eq!(
            reason(dir.replace(
                &st,
                "client.keys",
                b"x",
                owner(0o640),
                dir.current("client.keys").ok().flatten()
            )),
            "not_a_file"
        );
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        // A link in place of etc, of ossec and of var
        for (at, name) in [("var/ossec", "etc"), ("var", "ossec"), ("", "var")] {
            let (t, trust) = tree();
            let real = t.root.join(at).join(name);
            let moved = t.root.join(format!("moved-{name}"));
            std::fs::rename(&real, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &real).unwrap();
            assert_eq!(reason(etc(&t, &trust)), "folder_link", "{at}/{name}");
        }
    }

    #[test]
    fn a_fifo_is_refused_without_waiting() {
        let (t, trust) = tree();
        let fifo = cstr(
            t.root
                .join("var/ossec/etc/client.keys")
                .as_os_str()
                .as_bytes(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        let started = std::time::Instant::now();
        assert_eq!(reason(dir.read_prefix("client.keys", 100)), "not_a_file");
        assert_eq!(reason(dir.read("client.keys", 100)), "not_a_file");
        assert_eq!(
            reason(dir.replace(
                &st,
                "client.keys",
                b"x",
                owner(0o640),
                dir.current("client.keys").ok().flatten()
            )),
            "not_a_file"
        );
        // A read that waits for a writer would never end. The write above goes
        // to the disk, which can take seconds on a busy computer
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
    }

    #[test]
    fn a_huge_file_is_not_read_whole() {
        let (t, trust) = tree();
        let path = t.root.join("var/ossec/etc/ossec.conf");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(64 * 1024 * 1024).unwrap();
        let dir = etc(&t, &trust).unwrap();
        assert_eq!(reason(dir.read("ossec.conf", 1024 * 1024)), "too_large");
        assert_eq!(
            dir.read_prefix("ossec.conf", 4096).unwrap().unwrap().len(),
            4096
        );
    }

    #[test]
    fn a_file_with_two_links_is_refused() {
        let (t, trust) = tree();
        let etc_path = t.root.join("var/ossec/etc");
        std::fs::write(t.root.join("elsewhere"), b"keep").unwrap();
        std::fs::hard_link(t.root.join("elsewhere"), etc_path.join("client.keys")).unwrap();
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        assert_eq!(reason(dir.read_prefix("client.keys", 100)), "links");
        assert_eq!(
            reason(dir.replace(
                &st,
                "client.keys",
                b"x",
                owner(0o640),
                dir.current("client.keys").ok().flatten()
            )),
            "links"
        );
        assert_eq!(std::fs::read(t.root.join("elsewhere")).unwrap(), b"keep");
    }

    #[test]
    fn a_planted_file_with_wide_rights_gives_none_of_them() {
        let (t, trust) = tree();
        let keys = t.root.join("var/ossec/etc/client.keys");
        std::fs::write(&keys, b"planted").unwrap();
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o666)).unwrap();
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        // The same bytes with other rights are not "unchanged"
        assert!(!dir.holds("client.keys", b"planted", owner(0o640)).unwrap());
        dir.replace(
            &st,
            "client.keys",
            b"planted",
            owner(0o640),
            dir.current("client.keys").ok().flatten(),
        )
        .unwrap();
        assert_eq!(std::fs::metadata(&keys).unwrap().mode() & 0o7777, 0o640);
    }

    #[test]
    fn a_folder_swapped_while_held_gets_nothing() {
        let (t, trust) = tree();
        let etc_path = t.root.join("var/ossec/etc");
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        std::fs::rename(&etc_path, t.root.join("var/ossec/etc-held")).unwrap();
        std::fs::create_dir(&etc_path).unwrap();
        dir.replace(
            &st,
            "client.keys",
            b"line",
            owner(0o640),
            dir.current("client.keys").ok().flatten(),
        )
        .unwrap();
        assert!(
            !etc_path.join("client.keys").exists(),
            "written into the new folder"
        );
        assert_eq!(
            std::fs::read(t.root.join("var/ossec/etc-held/client.keys")).unwrap(),
            b"line"
        );
    }

    #[test]
    fn the_way_down_must_be_the_owners_alone() {
        let (t, trust) = tree();
        std::fs::set_permissions(
            t.root.join("var/ossec"),
            std::fs::Permissions::from_mode(0o770),
        )
        .unwrap();
        assert_eq!(reason(etc(&t, &trust)), "folder_writable");
        let (t, trust) = tree();
        std::fs::set_permissions(t.root.join("var"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        assert_eq!(reason(etc(&t, &trust)), "folder_writable");
        let (t, trust) = tree();
        std::fs::set_permissions(
            t.root.join("var/ossec/etc"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert_eq!(reason(etc(&t, &trust)), "folder_writable");
        let (t, mut trust) = tree();
        trust.owner += 1;
        assert_eq!(reason(etc(&t, &trust)), "folder_owner");
        assert_eq!(
            reason(Dir::open_trusted(Path::new("/elsewhere"), &trust)),
            "outside"
        );
    }

    #[test]
    fn the_staged_file_is_out_of_reach_of_etc_until_it_is_in_place() {
        let (t, trust) = tree();
        let etc_path = t.root.join("var/ossec/etc");
        let stage_path = t.root.join("var/ossec").join(STAGING);
        std::fs::write(etc_path.join("client.keys"), b"old").unwrap();
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        let seen = std::rc::Rc::new(std::cell::RefCell::new(None));
        let seen_in = seen.clone();
        let etc_in = etc_path.clone();
        let stage_in = stage_path.clone();
        HOOK.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |_, _| {
                // What Wazuh's account sees in etc right before the rename,
                // and what it would have to reach to swap the new file
                let mode = std::fs::metadata(&stage_in).unwrap().mode() & 0o7777;
                *seen_in.borrow_mut() = Some((names(&etc_in), mode, names(&stage_in).len()));
            }))
        });
        let expect = dir.current("client.keys").unwrap();
        dir.replace(&st, "client.keys", b"new", owner(0o640), expect)
            .unwrap();
        HOOK.with(|h| *h.borrow_mut() = None);
        let (in_etc, mode, staged) = seen.borrow_mut().take().unwrap();
        assert_eq!(in_etc, ["client.keys"], "a staged name showed in etc");
        assert_eq!((mode, staged), (0o700, 1));
        assert_eq!(std::fs::read(etc_path.join("client.keys")).unwrap(), b"new");
        drop(st);
        assert!(!stage_path.exists(), "the staging folder stays");
    }

    #[test]
    fn a_leftover_staging_folder_is_removed_not_used() {
        let (t, trust) = tree();
        let stage_path = t.root.join("var/ossec").join(STAGING);
        std::fs::create_dir(&stage_path).unwrap();
        std::fs::write(stage_path.join("client.keys.planted"), b"planted").unwrap();
        std::os::unix::fs::symlink("/etc", stage_path.join("link")).unwrap();
        std::fs::set_permissions(&stage_path, std::fs::Permissions::from_mode(0o777)).unwrap();
        let st = staging(&t, &trust);
        assert!(names(&stage_path).is_empty());
        assert_eq!(
            std::fs::metadata(&stage_path).unwrap().mode() & 0o7777,
            0o700
        );
        drop(st);
        // A file or a link in its place goes too
        std::os::unix::fs::symlink(t.root.join("var"), &stage_path).unwrap();
        let st = staging(&t, &trust);
        assert!(std::fs::symlink_metadata(&stage_path).unwrap().is_dir());
        drop(st);
        assert!(t.root.join("var/ossec").exists());
    }

    #[test]
    fn a_folder_is_removed_whole_without_following_a_link() {
        let (t, trust) = tree();
        let ossec = t.root.join("var/ossec");
        // What a package leaves: files, folders, and links planted by
        // Wazuh's account that point out of the folder
        let outside = t.root.join("outside");
        std::fs::create_dir_all(outside.join("deep")).unwrap();
        std::fs::write(outside.join("deep/keep"), b"keep").unwrap();
        std::fs::create_dir_all(ossec.join("etc/shared/a/b")).unwrap();
        std::fs::write(ossec.join("etc/client.keys"), b"line").unwrap();
        std::fs::write(ossec.join("etc/shared/a/b/f"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, ossec.join("etc/out-dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("deep/keep"), ossec.join("etc/shared/out-file"))
            .unwrap();
        let fifo = cstr(ossec.join("etc/fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let var = Dir::open_trusted(&t.root.join("var"), &trust).unwrap();
        var.remove_tree("ossec").unwrap();
        assert!(
            std::fs::symlink_metadata(&ossec).is_err(),
            "the folder stays"
        );
        assert_eq!(std::fs::read(outside.join("deep/keep")).unwrap(), b"keep");
        // Again: nothing there is no error
        var.remove_tree("ossec").unwrap();
        // A link in place of the folder itself goes as a link
        std::os::unix::fs::symlink(&outside, &ossec).unwrap();
        var.remove_tree("ossec").unwrap();
        assert!(std::fs::symlink_metadata(&ossec).is_err());
        assert_eq!(std::fs::read(outside.join("deep/keep")).unwrap(), b"keep");
        assert_eq!(reason(var.remove_tree("../outside")), "name");
        assert!(outside.exists());
    }

    #[test]
    fn a_folder_too_deep_is_not_removed_blindly() {
        let (t, trust) = tree();
        let mut deep = t.root.join("var/ossec");
        for _ in 0..(MAX_DEPTH + 2) {
            deep = deep.join("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        let var = Dir::open_trusted(&t.root.join("var"), &trust).unwrap();
        assert_eq!(reason(var.remove_tree("ossec")), "too_deep");
    }

    #[test]
    fn a_file_changed_between_read_and_write_is_left_as_it_is() {
        let (t, trust) = tree();
        let conf = t.root.join("var/ossec/etc/ossec.conf");
        std::fs::write(&conf, b"read").unwrap();
        let dir = etc(&t, &trust).unwrap();
        let st = staging(&t, &trust);
        let (_, read) = dir.read_id("ossec.conf", 100).unwrap().unwrap();
        // Someone writes the file after it was read: other size
        std::fs::write(&conf, b"edited later").unwrap();
        assert_eq!(
            reason(dir.replace(&st, "ossec.conf", b"new", owner(0o660), Some(read))),
            "file_changed"
        );
        assert_eq!(std::fs::read(&conf).unwrap(), b"edited later");
        // or swaps in another file of the same size
        let (_, read) = dir.read_id("ossec.conf", 100).unwrap().unwrap();
        std::fs::write(t.root.join("var/ossec/etc/other"), b"edited LATER").unwrap();
        std::fs::rename(t.root.join("var/ossec/etc/other"), &conf).unwrap();
        assert_eq!(
            reason(dir.replace(&st, "ossec.conf", b"new", owner(0o660), Some(read))),
            "file_changed"
        );
        // A file that appeared where there was none
        assert_eq!(
            reason(
                dir.replace(&st, "client.keys", b"new", owner(0o640), None)
                    .and(dir.replace(&st, "client.keys", b"newer", owner(0o640), None))
            ),
            "file_changed"
        );
        assert_eq!(
            reason(dir.remove_expected("ossec.conf", Some(read))),
            "file_changed"
        );
        assert_eq!(std::fs::read(&conf).unwrap(), b"edited LATER");
        let stage_path = t.root.join("var/ossec").join(STAGING);
        assert!(names(&stage_path).is_empty(), "a staged file stays");
    }
}
