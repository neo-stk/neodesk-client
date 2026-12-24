//! Where a fleet task's file goes (`file_deploy`).
//!
//! The task names a path, and the client writes there with full rights. The
//! folders on the way can belong to somebody with fewer rights, who may put
//! a link in place of one of them. So the client goes down the path folder
//! by folder and holds each one open. It follows a link only when an
//! administrator made it, in a folder where nobody else can make one, as
//! `/etc` on macOS is. The new file is made in the folder that is held, under
//! a name of its own, and renamed there. Whatever changes on the path
//! meanwhile, the file ends up in that folder or nowhere.
//!
//! A client without full rights writes with those of its user, whose links
//! are theirs to make.

use std::{fs::File, io, path::Path};

/// A folder that is held open, and the name the file gets in it.
pub struct Place {
    folder: imp::Folder,
    name: std::ffi::OsString,
    partial: String,
}

impl Place {
    /// Goes to the folder of `path`, and makes the folders that are
    /// missing. `careful`: this client has full rights.
    pub fn open(path: &Path, careful: bool) -> io::Result<Place> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(refused("the path names no file"));
        };
        Ok(Place {
            folder: imp::Folder::open(parent, careful)?,
            name: name.to_owned(),
            partial: format!(".neodesk-{}", uuid::Uuid::new_v4().simple()),
        })
    }

    /// The new file, empty, under its own name.
    pub fn create(&self) -> io::Result<File> {
        self.folder.create(&self.partial)
    }

    /// Puts the new file, closed by now, in place of what has the name.
    pub fn put(self) -> io::Result<()> {
        self.folder.rename(&self.partial, &self.name)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        // Gone already when it was put in place
        self.folder.remove(&self.partial).ok();
    }
}

fn refused(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Other, what.into())
}

/// More links than this on one path lead nowhere.
const MAX_LINKS: usize = 20;

#[cfg(unix)]
mod imp {
    use super::*;
    use hbb_common::libc;
    use std::{
        collections::VecDeque,
        ffi::{CString, OsStr, OsString},
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::{OsStrExt, OsStringExt},
        },
        path::Component,
    };

    pub struct Folder(OwnedFd);

    fn cstr(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| refused("a name on the path has a zero byte"))
    }

    fn check(result: libc::c_int) -> io::Result<libc::c_int> {
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(result)
        }
    }

    fn open_root() -> io::Result<OwnedFd> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let fd = check(unsafe { libc::open(b"/\0".as_ptr() as *const _, flags) })?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn open_at(dir: &OwnedFd, name: &CString) -> io::Result<OwnedFd> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = check(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) })?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// What has the name, itself and not what it links to; None for nothing.
    fn look(dir: &OwnedFd, name: &CString) -> io::Result<Option<libc::stat>> {
        let mut found: libc::stat = unsafe { std::mem::zeroed() };
        let done = unsafe {
            libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut found, libc::AT_SYMLINK_NOFOLLOW)
        };
        match check(done) {
            Ok(_) => Ok(Some(found)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn is(found: &libc::stat, kind: libc::mode_t) -> bool {
        found.st_mode & libc::S_IFMT == kind
    }

    /// Whether an administrator alone can put something into the folder.
    fn administrators_only(dir: &OwnedFd) -> io::Result<bool> {
        let mut found: libc::stat = unsafe { std::mem::zeroed() };
        check(unsafe { libc::fstat(dir.as_raw_fd(), &mut found) })?;
        Ok(found.st_uid == administrator() && found.st_mode as u32 & 0o022 == 0)
    }

    /// Root. A test, which runs as somebody else, counts its own user.
    fn administrator() -> u32 {
        #[cfg(test)]
        return unsafe { libc::geteuid() };
        #[cfg(not(test))]
        0
    }

    fn target_of(dir: &OwnedFd, name: &CString) -> io::Result<OsString> {
        let mut buffer = vec![0u8; libc::PATH_MAX as usize];
        let length = unsafe {
            libc::readlinkat(dir.as_raw_fd(), name.as_ptr(), buffer.as_mut_ptr() as *mut _, buffer.len())
        };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        buffer.truncate(length as usize);
        Ok(OsString::from_vec(buffer))
    }

    /// The names of a path, from the front; an absolute one starts anew.
    fn names(path: &Path, ahead: &mut VecDeque<OsString>) -> io::Result<bool> {
        let mut names = Vec::new();
        for part in path.components() {
            match part {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => names.push(name.to_owned()),
                // A link may go up: ".." is a name of each folder
                Component::ParentDir => names.push("..".into()),
                Component::Prefix(_) => return Err(refused("the path is none of this system")),
            }
        }
        for name in names.into_iter().rev() {
            ahead.push_front(name);
        }
        Ok(path.is_absolute())
    }

    impl Folder {
        pub fn open(path: &Path, careful: bool) -> io::Result<Folder> {
            let mut ahead = VecDeque::new();
            if !names(path, &mut ahead)? {
                return Err(refused("the path is not absolute"));
            }
            let mut dir = open_root()?;
            let mut links = 0;
            while let Some(name) = ahead.pop_front() {
                let at = cstr(&name)?;
                match look(&dir, &at)? {
                    None => {
                        // Somebody else can make it in between: then it is
                        // looked at like any other
                        match check(unsafe { libc::mkdirat(dir.as_raw_fd(), at.as_ptr(), 0o755) }) {
                            Ok(_) => {}
                            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                            Err(err) => return Err(err),
                        }
                        dir = open_at(&dir, &at)?;
                    }
                    Some(found) if is(&found, libc::S_IFLNK) => {
                        if careful && !(found.st_uid == administrator() && administrators_only(&dir)?) {
                            return Err(refused(format!(
                                "{} on the way is a link that not only an administrator can make",
                                name.to_string_lossy()
                            )));
                        }
                        links += 1;
                        if links > MAX_LINKS {
                            return Err(refused("the path has too many links"));
                        }
                        if names(Path::new(&target_of(&dir, &at)?), &mut ahead)? {
                            dir = open_root()?;
                        }
                    }
                    Some(_) => dir = open_at(&dir, &at)?,
                }
            }
            Ok(Folder(dir))
        }

        pub fn create(&self, name: &str) -> io::Result<File> {
            let name = cstr(OsStr::new(name))?;
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let fd = check(unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags, 0o666 as libc::c_uint) })?;
            Ok(unsafe { File::from_raw_fd(fd) })
        }

        pub fn rename(&self, from: &str, to: &OsStr) -> io::Result<()> {
            let (from, to) = (cstr(OsStr::new(from))?, cstr(to)?);
            let dir = self.0.as_raw_fd();
            check(unsafe { libc::renameat(dir, from.as_ptr(), dir, to.as_ptr()) }).map(|_| ())
        }

        pub fn remove(&self, name: &str) -> io::Result<()> {
            let name = cstr(OsStr::new(name))?;
            check(unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) }).map(|_| ())
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::fleet::wazuh::win::{file_id, link_of_administrators, only_administrators_fill, reparse_tag};
    use std::{
        ffi::OsStr,
        os::windows::fs::OpenOptionsExt,
        path::{Component, PathBuf},
    };

    const FILE_LIST_DIRECTORY: u32 = 0x1;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const READ_CONTROL: u32 = 0x2_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x20_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x200_0000;
    /// The bit of a reparse point that stands for another name: a symbolic
    /// link or a junction, and not a file of OneDrive.
    const NAME_SURROGATE: u32 = 0x2000_0000;

    /// The folder and those above it, each held open without the right for
    /// others to rename or delete it.
    pub struct Folder {
        path: PathBuf,
        held: Vec<File>,
    }

    fn hold(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL)
            .share_mode(FILE_SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }

    /// An empty folder can become a junction although it is held. So what
    /// was made or opened in it has to lie in the very folder.
    fn lies_in(child: &Path, parent: &File) -> io::Result<()> {
        let real = std::fs::canonicalize(child)?;
        let above = real.parent().ok_or_else(|| refused("the path has no folder"))?;
        if file_id(&hold(above)?)? != file_id(parent)? {
            return Err(refused("a folder on the way changed meanwhile"));
        }
        Ok(())
    }

    impl Folder {
        pub fn open(path: &Path, careful: bool) -> io::Result<Folder> {
            // A share is another computer's: its links are followed there,
            // with the rights this computer has there
            let local = matches!(path.components().next(), Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)));
            if !careful || !local {
                std::fs::create_dir_all(path)?;
                return Ok(Folder { path: path.to_owned(), held: Vec::new() });
            }
            let mut path = path.to_owned();
            for _ in 0..MAX_LINKS {
                match Self::go(&path)? {
                    Ok(folder) => return Ok(folder),
                    Err(other) => path = other,
                }
            }
            Err(refused("the path has too many links"))
        }

        /// Goes down `path`; Err with the path to go instead where a link of
        /// an administrator is on the way.
        fn go(path: &Path) -> io::Result<Result<Folder, PathBuf>> {
            let mut so_far = PathBuf::new();
            let mut held: Vec<File> = Vec::new();
            let mut parts = path.components();
            while let Some(part) = parts.next() {
                so_far.push(part);
                match part {
                    Component::Prefix(_) => continue,
                    Component::RootDir => {
                        held.push(hold(&so_far)?);
                        continue;
                    }
                    Component::Normal(_) => {}
                    _ => return Err(refused("the path goes up")),
                }
                let made = match std::fs::create_dir(&so_far) {
                    Ok(()) => true,
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => false,
                    // No right to make one where there is one already
                    Err(_) if std::fs::symlink_metadata(&so_far).is_ok() => false,
                    Err(err) => return Err(err),
                };
                let folder = hold(&so_far)?;
                let above = held.last().ok_or_else(|| refused("the path is not absolute"))?;
                if reparse_tag(&folder)?.map_or(false, |tag| tag & NAME_SURROGATE != 0) {
                    if !(link_of_administrators(&folder)? && only_administrators_fill(above)?) {
                        return Err(refused(format!(
                            "{} is a link that not only an administrator can make",
                            so_far.display()
                        )));
                    }
                    let real = std::fs::canonicalize(&so_far)?;
                    return Ok(Err(real.join(parts.as_path())));
                }
                if let Err(err) = lies_in(&so_far, above) {
                    if made {
                        std::fs::remove_dir(&so_far).ok();
                    }
                    return Err(err);
                }
                held.push(folder);
            }
            Ok(Ok(Folder { path: so_far, held }))
        }

        pub fn create(&self, name: &str) -> io::Result<File> {
            let path = self.path.join(name);
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(FILE_SHARE_READ_WRITE)
                .open(&path)?;
            if let Some(folder) = self.held.last() {
                if let Err(err) = lies_in(&path, folder) {
                    drop(file);
                    std::fs::remove_file(&path).ok();
                    return Err(err);
                }
            }
            Ok(file)
        }

        pub fn rename(&self, from: &str, to: &OsStr) -> io::Result<()> {
            let (from, to) = (self.path.join(from), self.path.join(to));
            match std::fs::rename(&from, &to) {
                Ok(()) => Ok(()),
                Err(_) if std::fs::symlink_metadata(&to).is_ok() => {
                    // Windows renames over a file only when nothing holds
                    // it open
                    std::fs::remove_file(&to)?;
                    std::fs::rename(&from, &to)
                }
                Err(err) => Err(err),
            }
        }

        pub fn remove(&self, name: &str) -> io::Result<()> {
            std::fs::remove_file(self.path.join(name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write, path::PathBuf};

    struct Tree(PathBuf);

    impl Tree {
        fn new(case: &str) -> Self {
            // Without links of its own: /tmp is one on macOS, and the
            // user's folder can have a short name on Windows
            let base = fs::canonicalize(std::env::temp_dir()).unwrap();
            let root = base.join(format!("nd-place-{case}-{}", std::process::id()));
            fs::remove_dir_all(&root).ok();
            fs::create_dir_all(&root).unwrap();
            Tree(root)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn write(path: &Path, careful: bool, text: &str) -> io::Result<()> {
        let place = Place::open(path, careful)?;
        let mut file = place.create()?;
        file.write_all(text.as_bytes())?;
        drop(file);
        place.put()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn link(to: &Path, at: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, at).unwrap();
        // A junction, which every user of Windows can make
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(at)
            .arg(to)
            .output()
            .unwrap()
            .status
            .success());
    }

    /// A folder where others can put something, as a person's own is for an
    /// administrator. On Windows every folder below the user's is one.
    fn open_to_others(dir: &Path) {
        #[cfg(unix)]
        fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
        #[cfg(windows)]
        let _ = dir;
    }

    #[test]
    fn a_file_goes_into_new_folders_and_over_an_older_one() {
        for careful in [true, false] {
            let tree = Tree::new(if careful { "plain-careful" } else { "plain" });
            let path = tree.0.join("new/folder/app.conf");
            write(&path, careful, "1").unwrap();
            write(&path, careful, "2").unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "2");
            assert_eq!(names(path.parent().unwrap()), ["app.conf"]);
        }
    }

    #[test]
    fn a_link_somebody_else_could_make_leads_nowhere() {
        let tree = Tree::new("link");
        let (home, protected) = (tree.0.join("home"), tree.0.join("protected"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&protected).unwrap();
        fs::write(protected.join("app.conf"), "before").unwrap();
        open_to_others(&home);
        link(&protected, &home.join("share"));
        for path in ["share/app.conf", "share/deeper/app.conf"] {
            let err = write(&home.join(path), true, "task").unwrap_err().to_string();
            assert!(err.contains("link"), "{path}: {err}");
        }
        assert_eq!(fs::read_to_string(protected.join("app.conf")).unwrap(), "before");
        assert_eq!(names(&protected), ["app.conf"]);
        // Without full rights the user's own links are followed as ever
        write(&home.join("share/app.conf"), false, "mine").unwrap();
        assert_eq!(fs::read_to_string(protected.join("app.conf")).unwrap(), "mine");
    }

    /// The folder is exchanged for a link after the client opened it.
    #[test]
    fn a_folder_exchanged_meanwhile_does_not_move_the_file() {
        let tree = Tree::new("race");
        let (share, protected) = (tree.0.join("share"), tree.0.join("protected"));
        fs::create_dir_all(&share).unwrap();
        fs::create_dir_all(&protected).unwrap();
        let place = Place::open(&share.join("app.conf"), true).unwrap();
        let mut file = place.create().unwrap();
        file.write_all(b"task").unwrap();
        let moved = fs::rename(&share, tree.0.join("aside"));
        // Windows doesn't let a folder go that is held
        assert_eq!(moved.is_ok(), cfg!(unix));
        if moved.is_ok() {
            link(&protected, &share);
        }
        drop(file);
        place.put().unwrap();
        assert!(names(&protected).is_empty());
        let there = if cfg!(unix) { tree.0.join("aside") } else { share };
        assert_eq!(names(&there), ["app.conf"]);
    }

    /// A link where the file itself goes is replaced, not followed.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_files_own_name_is_replaced() {
        let tree = Tree::new("leaf");
        fs::write(tree.0.join("other"), "before").unwrap();
        link(&tree.0.join("other"), &tree.0.join("app.conf"));
        write(&tree.0.join("app.conf"), true, "task").unwrap();
        assert_eq!(fs::read_to_string(tree.0.join("other")).unwrap(), "before");
        assert_eq!(fs::read_to_string(tree.0.join("app.conf")).unwrap(), "task");
        assert!(!fs::symlink_metadata(tree.0.join("app.conf")).unwrap().file_type().is_symlink());
    }

    /// As /etc on macOS, or /lib on Linux.
    #[cfg(unix)]
    #[test]
    fn a_link_an_administrator_made_is_followed() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new("system");
        fs::set_permissions(&tree.0, PermissionsExt::from_mode(0o755)).unwrap();
        fs::create_dir_all(tree.0.join("private/etc")).unwrap();
        fs::set_permissions(tree.0.join("private"), PermissionsExt::from_mode(0o755)).unwrap();
        link(Path::new("private/etc"), &tree.0.join("etc"));
        link(&tree.0.join("private/../etc"), &tree.0.join("again"));
        for (path, text) in [("etc/a.conf", "1"), ("again/b.conf", "2")] {
            write(&tree.0.join(path), true, text).unwrap();
        }
        assert_eq!(names(&tree.0.join("private/etc")), ["a.conf", "b.conf"]);
        // A circle ends
        link(&tree.0.join("circle"), &tree.0.join("circle"));
        assert!(write(&tree.0.join("circle/x"), true, "").is_err());
    }

    #[test]
    fn a_download_that_failed_leaves_nothing() {
        let tree = Tree::new("dropped");
        let place = Place::open(&tree.0.join("app.conf"), true).unwrap();
        drop(place.create().unwrap());
        assert_eq!(names(&tree.0).len(), 1);
        drop(place);
        assert!(names(&tree.0).is_empty());
    }
}
