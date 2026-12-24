//! The agent's folder on Windows (docs/wazuh-agent-job.md, "Files in the
//! agent's folder").
//!
//! On Windows the agent's folder (`C:\Program Files (x86)\ossec-agent`)
//! has no account of Wazuh's own that could plant something in it: the
//! client uses it only when nobody but SYSTEM, Administrators and
//! TrustedInstaller can create, delete or replace anything in it or in
//! the folders above it, and none of them is a reparse point. Then no
//! account with fewer rights than the client's can race it, and names in
//! the folder are used as paths. Each file is still opened without
//! following a reparse point, taken only when it is a plain file with one
//! link, and read up to a bound. A write creates a new file next to the
//! old one with its final security descriptor (SYSTEM and Administrators,
//! full control, nothing inherited), checks that the name still holds the
//! file that was read, and moves the new file over it in one step.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::Path,
    time::SystemTime,
};

use super::acl::{self, Entry, Who};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{LocalFree, HANDLE, HLOCAL},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
                GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            EqualSid, GetAce, GetSecurityDescriptorControl, ACE_HEADER, ACL,
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            CreateFileW, FileAttributeTagInfo, FileDispositionInfo, FileRenameInfo,
            GetFileInformationByHandle, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
            MoveFileExW, SetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, CREATE_NEW,
            FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_INFO, FILE_RENAME_INFO,
            GETFINALPATHNAMEBYHANDLE_FLAGS, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE,
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        },
    },
};

/// Why something in the agent's folder is not used. It ends a job with
/// `agent_folder_unsafe`, or `file_changed`.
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

/// Owner Administrators; a protected list of SYSTEM and Administrators
/// with full control and nothing inherited.
const FILE_SDDL: &str = "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// A SID made from its text, freed when dropped.
struct Sid(PSID);

impl Drop for Sid {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0 .0)));
        }
    }
}

fn sid(text: &str) -> io::Result<Sid> {
    let w = wide(OsStr::new(text));
    let mut p = PSID::default();
    unsafe { ConvertStringSidToSidW(PCWSTR(w.as_ptr()), &mut p) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(Sid(p))
}

/// Whom a SID names, by comparing it with the three trusted ones.
fn who(s: PSID) -> io::Result<Who> {
    for (text, who) in [
        (acl::SYSTEM, Who::System),
        (acl::ADMINS, Who::Administrators),
        (acl::TRUSTED_INSTALLER, Who::TrustedInstaller),
    ] {
        let t = sid(text)?;
        if unsafe { EqualSid(s, t.0) }.is_ok() {
            return Ok(who);
        }
    }
    Ok(Who::Other)
}

/// The owner and the list of a security descriptor, freed when dropped.
struct Security {
    sd: PSECURITY_DESCRIPTOR,
    owner: PSID,
    dacl: *mut ACL,
}

impl Drop for Security {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.sd.0)));
        }
    }
}

fn security_of_path(path: &Path) -> io::Result<Security> {
    let w = wide(path.as_os_str());
    let mut s = Security {
        sd: PSECURITY_DESCRIPTOR::default(),
        owner: PSID::default(),
        dacl: std::ptr::null_mut(),
    };
    let rc = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(w.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut s.owner),
            None,
            Some(&mut s.dacl),
            None,
            &mut s.sd,
        )
    };
    if rc.0 != 0 {
        return Err(io::Error::from_raw_os_error(rc.0 as i32));
    }
    Ok(s)
}

fn security_of(file: &File) -> io::Result<Security> {
    let mut s = Security {
        sd: PSECURITY_DESCRIPTOR::default(),
        owner: PSID::default(),
        dacl: std::ptr::null_mut(),
    };
    let rc = unsafe {
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut s.owner),
            None,
            Some(&mut s.dacl),
            None,
            Some(&mut s.sd),
        )
    };
    if rc.0 != 0 {
        return Err(io::Error::from_raw_os_error(rc.0 as i32));
    }
    Ok(s)
}

/// The entries of a list as acl.rs judges them; None for no list.
fn entries(dacl: *mut ACL) -> io::Result<Option<Vec<Entry>>> {
    if dacl.is_null() {
        return Ok(None);
    }
    let count = unsafe { (*dacl).AceCount };
    let mut out = Vec::new();
    for n in 0..count as u32 {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        unsafe { GetAce(dacl, n, &mut ace) }.map_err(|e| io::Error::other(e.to_string()))?;
        let header = unsafe { &*(ace as *const ACE_HEADER) };
        let (kind, flags) = (header.AceType, header.AceFlags);
        // Allowed and denied entries: the header, the mask, then the SID;
        // other kinds are refused by their kind alone
        let (mask, who) = if kind == acl::ACCESS_ALLOWED || kind == acl::ACCESS_DENIED {
            let mask = unsafe { *((ace as *const u8).add(4) as *const u32) };
            let sid = PSID(unsafe { (ace as *mut u8).add(8) } as *mut core::ffi::c_void);
            (mask, who(sid)?)
        } else {
            (0, Who::Other)
        };
        out.push(Entry {
            kind,
            flags,
            mask,
            who,
        });
    }
    Ok(Some(out))
}

/// Whether nobody but SYSTEM, Administrators and TrustedInstaller has any
/// of `rights` on the object (acl.rs); Err with the reason otherwise.
fn only_trusted(s: &Security, rights: u32) -> io::Result<Result<(), &'static str>> {
    let owner = who(s.owner)?;
    let list = entries(s.dacl)?;
    Ok(acl::only_trusted(owner, list.as_deref(), rights))
}

/// Which file or folder an open handle is: its volume and its number there.
pub(in crate::fleet) fn file_id(file: &File) -> io::Result<(u32, u64)> {
    let i = info(file)?;
    Ok((
        i.dwVolumeSerialNumber,
        (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow),
    ))
}

/// Where the file or folder an open handle is lies now, without links on the
/// way.
pub(in crate::fleet) fn final_path(file: &File) -> io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let mut buffer = vec![0u16; 512];
    loop {
        let length = unsafe {
            GetFinalPathNameByHandleW(
                HANDLE(file.as_raw_handle()),
                &mut buffer,
                GETFINALPATHNAMEBYHANDLE_FLAGS(0),
            )
        } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < buffer.len() {
            return Ok(std::ffi::OsString::from_wide(&buffer[..length]).into());
        }
        buffer.resize(length + 1, 0);
    }
}

/// Renames the file of an open handle to the path `to`, over a file that has
/// the name. The handle needs the right to delete.
pub(in crate::fleet) fn rename_held(file: &File, to: &Path) -> io::Result<()> {
    let name: Vec<u16> = to.as_os_str().encode_wide().collect();
    let layout = FILE_RENAME_INFO::default();
    let start = std::ptr::addr_of!(layout.FileName) as usize - std::ptr::addr_of!(layout) as usize;
    // With room for a zero at the end. Of u64, so it is aligned
    let size = (start + (name.len() + 1) * 2).max(std::mem::size_of::<FILE_RENAME_INFO>());
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr() as *mut FILE_RENAME_INFO;
    unsafe {
        (*info).Anonymous.ReplaceIfExists = true;
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (info as *mut u8).add(start) as *mut u16,
            name.len(),
        );
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileRenameInfo,
            info as *const _,
            size as u32,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))
}

/// Deletes the file of an open handle, once every handle of it is closed.
/// The handle needs the right to delete.
pub(in crate::fleet) fn remove_held(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            &info as *const _ as *const _,
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))
}

/// The kind of reparse point a handle is, opened without following it; None
/// for a plain file or folder.
pub(in crate::fleet) fn reparse_tag(file: &File) -> io::Result<Option<u32>> {
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileAttributeTagInfo,
            &mut tag as *mut _ as *mut _,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;
    Ok((tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(tag.ReparseTag))
}

/// Whether a link, opened without following it, belongs to administrators
/// and nobody else can change it.
pub(in crate::fleet) fn link_of_administrators(link: &File) -> io::Result<bool> {
    Ok(only_trusted(&security_of(link)?, acl::CHANGES_FOLDER)?.is_ok())
}

/// Whether nobody but administrators can put something into the folder.
pub(in crate::fleet) fn only_administrators_fill(folder: &File) -> io::Result<bool> {
    Ok(only_trusted(&security_of(folder)?, acl::FILLS_FOLDER)?.is_ok())
}

/// SE_DACL_PROTECTED: the list inherits nothing from the folder.
const SE_DACL_PROTECTED: u16 = 0x1000;

/// Whether a file's security descriptor is as NeoDesk writes it
/// (acl::private_file).
fn private_file(s: &Security) -> io::Result<Result<(), &'static str>> {
    let mut control = 0u16;
    let mut revision = 0u32;
    unsafe { GetSecurityDescriptorControl(s.sd, &mut control, &mut revision) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    let owner = who(s.owner)?;
    let list = entries(s.dacl)?;
    Ok(acl::private_file(
        owner,
        control & SE_DACL_PROTECTED != 0,
        list.as_deref(),
    ))
}

/// Checks the agent's folder and every folder above it: real folders (no
/// reparse point), owned by SYSTEM, Administrators or TrustedInstaller,
/// none of which anybody else may rename, replace or re-permit, and the
/// agent's folder and its parent such that nobody else may put anything
/// into them.
pub fn check_folder(dir: &Path) -> io::Result<()> {
    for (n, p) in dir.ancestors().enumerate() {
        if p.as_os_str().is_empty() {
            continue;
        }
        let meta = std::fs::symlink_metadata(p)?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(unsafe_err("folder_link"));
        }
        if !meta.is_dir() {
            return Err(unsafe_err("not_a_folder"));
        }
        let rights = if n <= 1 {
            acl::FILLS_FOLDER
        } else {
            acl::CHANGES_FOLDER
        };
        match only_trusted(&security_of_path(p)?, rights)? {
            Ok(()) => {}
            Err("owner") => return Err(unsafe_err("folder_owner")),
            Err("writable") => {
                return Err(unsafe_err(if n == 0 {
                    "folder_writable"
                } else {
                    "parent_writable"
                }))
            }
            Err(other) => return Err(unsafe_err(other)),
        }
    }
    Ok(())
}

/// Which file a name held: volume, file index, size and last write. A
/// replace goes ahead only while the name still holds the file that was
/// read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    volume: u32,
    index: u64,
    size: u64,
    written: u64,
}

fn info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut i) }
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(i)
}

impl FileId {
    fn of(i: &BY_HANDLE_FILE_INFORMATION) -> FileId {
        FileId {
            volume: i.dwVolumeSerialNumber,
            index: (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow),
            size: (u64::from(i.nFileSizeHigh) << 32) | u64::from(i.nFileSizeLow),
            written: (u64::from(i.ftLastWriteTime.dwHighDateTime) << 32)
                | u64::from(i.ftLastWriteTime.dwLowDateTime),
        }
    }
}

/// Opens a plain file with one link for reading, without following a
/// reparse point; None when there is none.
fn open(dir: &Path, name: &str) -> io::Result<Option<(File, BY_HANDLE_FILE_INFORMATION)>> {
    if name.is_empty() || name.contains(['/', '\\', ':']) || name == "." || name == ".." {
        return Err(unsafe_err("name"));
    }
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir.join(name))
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let i = info(&file)?;
    if i.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(unsafe_err("link"));
    }
    if i.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return Err(unsafe_err("not_a_file"));
    }
    if i.nNumberOfLinks != 1 {
        return Err(unsafe_err("links"));
    }
    Ok(Some((file, i)))
}

/// The whole file, at most `max` bytes; a larger one is unsafe. With
/// which file it was.
pub fn read_id(dir: &Path, name: &str, max: u64) -> io::Result<Option<(Vec<u8>, FileId)>> {
    let Some((file, i)) = open(dir, name)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        bytes.iter_mut().for_each(|b| *b = 0);
        return Err(unsafe_err("too_large"));
    }
    Ok(Some((bytes, FileId::of(&i))))
}

/// The first `max` bytes of the file, however large it is.
pub fn read_prefix(dir: &Path, name: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
    let Some((file, _)) = open(dir, name)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// When the file was last written; None when there is none.
pub fn modified(dir: &Path, name: &str) -> io::Result<Option<SystemTime>> {
    let Some((file, _)) = open(dir, name)? else {
        return Ok(None);
    };
    file.metadata()?.modified().map(Some)
}

/// Which file the name holds now; None when there is none.
pub fn current(dir: &Path, name: &str) -> io::Result<Option<FileId>> {
    Ok(open(dir, name)?.map(|(_, i)| FileId::of(&i)))
}

/// Whether the file is there with exactly `bytes`, its list protected
/// (nothing inherited) and nobody but SYSTEM, Administrators and
/// TrustedInstaller with any right on it: as NeoDesk writes it.
pub fn holds(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<bool> {
    let Some((file, i)) = open(dir, name)? else {
        return Ok(false);
    };
    let size = (u64::from(i.nFileSizeHigh) << 32) | u64::from(i.nFileSizeLow);
    if size != bytes.len() as u64 || private_file(&security_of(&file)?)?.is_err() {
        return Ok(false);
    }
    let mut old = Vec::with_capacity(bytes.len());
    (&file).take(bytes.len() as u64 + 1).read_to_end(&mut old)?;
    let same = old == bytes;
    old.iter_mut().for_each(|b| *b = 0);
    Ok(same)
}

/// A new file at `path` with the fixed security descriptor from its
/// creation on: nothing inherited, nobody else can open it.
fn create_private(path: &Path) -> io::Result<File> {
    let sddl = wide(OsStr::new(FILE_SDDL));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let w = wide(path.as_os_str());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_GENERIC_WRITE,
            FILE_SHARE_MODE(0),
            Some(&sa),
            CREATE_NEW,
            FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_NORMAL.0 | FILE_FLAG_OPEN_REPARSE_POINT),
            None,
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    let handle = handle.map_err(|e| io::Error::from_raw_os_error((e.code().0 & 0xffff) as i32))?;
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// Replaces the file `name` with `bytes`: a new file with the fixed
/// security descriptor made next to it under a random name, synced, and
/// moved over the name once the name still holds `expect` (the file that
/// was read; None: no file). Otherwise nothing changes and the error is
/// `file_changed`. Gives the new file.
pub fn replace(dir: &Path, name: &str, bytes: &[u8], expect: Option<FileId>) -> io::Result<FileId> {
    if name.is_empty() || name.contains(['/', '\\', ':']) {
        return Err(unsafe_err("name"));
    }
    let tmp = dir.join(format!(".{name}.neodesk-{}", uuid::Uuid::new_v4().simple()));
    let written = (|| -> io::Result<FileId> {
        let mut file = create_private(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        let new = FileId::of(&info(&file)?);
        drop(file);
        if current(dir, name)? != expect {
            return Err(unsafe_err("file_changed"));
        }
        let (from, to) = (wide(tmp.as_os_str()), wide(dir.join(name).as_os_str()));
        unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(|e| io::Error::other(e.to_string()))?;
        // The move keeps the file, so its identity but the last write
        Ok(new)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    let new = written?;
    Ok(current(dir, name)?.unwrap_or(new))
}

/// Removes the file `name` once it still holds `expect`; nothing when it
/// holds no file and none is expected. Otherwise `file_changed`.
pub fn remove_expected(dir: &Path, name: &str, expect: Option<FileId>) -> io::Result<()> {
    if current(dir, name)? != expect {
        return Err(unsafe_err("file_changed"));
    }
    if expect.is_none() {
        return Ok(());
    }
    std::fs::remove_file(dir.join(name))
}

/// The product codes of the installed Wazuh agent: the names of the
/// uninstall entries called "Wazuh Agent", in both registry views, when
/// they are product codes.
pub fn product_codes() -> Vec<String> {
    use winreg::{
        enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY},
        RegKey,
    };
    let mut out = Vec::new();
    for view in [KEY_WOW64_32KEY, KEY_WOW64_64KEY] {
        let Ok(uninstall) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
            KEY_READ | view,
        ) else {
            continue;
        };
        for name in uninstall.enum_keys().flatten() {
            let Ok(entry) = uninstall.open_subkey_with_flags(&name, KEY_READ | view) else {
                continue;
            };
            let display: String = entry.get_value("DisplayName").unwrap_or_default();
            if display == "Wazuh Agent"
                && super::text::is_product_code(&name)
                && !out.contains(&name)
            {
                out.push(name);
            }
        }
    }
    out
}

/// Removes the agent's folder with everything in it, once it passed
/// [`check_folder`]. Reparse points inside are removed, not followed.
pub fn remove_folder(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    check_folder(dir)?;
    std::fs::remove_dir_all(dir)
}
