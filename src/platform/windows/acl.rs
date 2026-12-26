// https://learn.microsoft.com/en-us/windows/win32/secgloss/security-glossary

use super::{read_token_user_buffer, wide_string, ResultType};
use hbb_common::{anyhow::anyhow, bail, log};
use std::{
    fs,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSidToSidW, GetNamedSecurityInfoW,
                SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, GRANT_ACCESS,
                SE_FILE_OBJECT, TRUSTEE_IS_GROUP, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
            },
            LookupAccountNameW, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
            PSECURITY_DESCRIPTOR, PSID, SID_NAME_USE, SidTypeUser, TOKEN_QUERY, TOKEN_USER,
        },
        Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W,
                TH32CS_SNAPMODULE,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
};

const FILE_ATTRIBUTE_REPARSE_POINT_U32: u32 = 0x400;

#[inline]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT_U32) != 0
}

/// Adds `access_mask` on the file `path` to what the account or group
/// `sid_ptr` may do with it.
fn grant_on_file(
    path: &Path,
    sid_ptr: *mut std::ffi::c_void,
    access_mask: u32,
    is_group: bool,
) -> ResultType<()> {
    // Merge mode: read existing DACL and append/replace ACE via SetEntriesInAclW.
    // https://learn.microsoft.com/en-us/windows/win32/secauthz/modifying-the-acls-of-an-object-in-c--
    let mut old_dacl: *mut ACL = std::ptr::null_mut();
    let mut security_descriptor = PSECURITY_DESCRIPTOR::default();
    let path_utf16: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let get_named_result = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR::from_raw(path_utf16.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut old_dacl),
            None,
            &mut security_descriptor,
        )
    };
    if get_named_result.0 != 0 {
        bail!(
            "GetNamedSecurityInfoW failed for '{}': win32_error={}",
            path.display(),
            get_named_result.0
        );
    }
    let _sd_guard = LocalAllocGuard(security_descriptor.0);

    let explicit_access = [make_sid_trustee_entry(
        sid_ptr,
        access_mask,
        is_group,
    )];
    let old_acl_option = if old_dacl.is_null() {
        None
    } else {
        Some(old_dacl as *const ACL)
    };
    let mut new_acl: *mut ACL = std::ptr::null_mut();
    let set_entries_result = unsafe {
        SetEntriesInAclW(
            Some(explicit_access.as_slice()),
            old_acl_option,
            &mut new_acl,
        )
    };
    if set_entries_result.0 != 0 {
        bail!(
            "SetEntriesInAclW failed for '{}': win32_error={}",
            path.display(),
            set_entries_result.0
        );
    }
    if new_acl.is_null() {
        bail!(
            "SetEntriesInAclW returned null ACL for '{}'",
            path.display()
        );
    }
    let _acl_guard = LocalAllocGuard(new_acl as *mut std::ffi::c_void);

    let set_named_result = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR::from_raw(path_utf16.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(new_acl),
            None,
        )
    };
    if set_named_result.0 != 0 {
        bail!(
            "SetNamedSecurityInfoW failed for '{}': win32_error={}",
            path.display(),
            set_named_result.0
        );
    }
    Ok(())
}

/// Lets the account `username` read and run `files`, nothing else in their
/// folders and not the folders themselves: opening a file by its path needs
/// no right on the folders above it. For a name Windows doesn't resolve to a
/// user (one only the logon itself understands) every account gets the right on these
/// files instead.
pub fn grant_program_files(files: &[PathBuf], username: &str) -> ResultType<()> {
    let mut account = match account_sid(username) {
        Ok(sid) => Some(sid),
        Err(err) => {
            log::warn!("No account for the capture helper's program files, every account may read them: {err}");
            None
        }
    };
    let everyone = sid_string_to_local_alloc_guard("S-1-1-0")?;
    let (sid, is_group) = match account.as_mut() {
        Some(sid) => (sid.as_mut_ptr() as *mut std::ffi::c_void, false),
        None => (everyone.as_sid_ptr(), true),
    };
    for file in files {
        let metadata = fs::symlink_metadata(file)
            .map_err(|e| anyhow!("Failed to inspect ACL target '{}': {}", file.display(), e))?;
        if is_reparse_point(&metadata) || !metadata.file_type().is_file() {
            bail!("ACL target is not a file: '{}'", file.display());
        }
        grant_on_file(
            file,
            sid,
            FILE_GENERIC_READ.0 | FILE_GENERIC_EXECUTE.0,
            is_group,
        )?;
    }
    Ok(())
}

/// The SID of the person's account `username` (`name`, `DOMAIN\\name`,
/// `.\\name` or `name@domain`). Windows looks a plain name up among computers,
/// domains and groups too, so an account called like its computer can come
/// back as the computer: anything but a user is an error.
fn account_sid(username: &str) -> ResultType<Vec<u8>> {
    let name = wide_string(username.strip_prefix(".\\").unwrap_or(username));
    let (mut sid_len, mut domain_len, mut kind) = (0, 0, SID_NAME_USE::default());
    unsafe {
        // Fails for want of room and says how much it takes
        let _ = LookupAccountNameW(
            None,
            PCWSTR::from_raw(name.as_ptr()),
            None,
            &mut sid_len,
            None,
            &mut domain_len,
            &mut kind,
        );
        if sid_len == 0 {
            bail!("LookupAccountNameW failed: {}", std::io::Error::last_os_error());
        }
        let mut sid = vec![0u8; sid_len as usize];
        let mut domain = vec![0u16; domain_len.max(1) as usize];
        LookupAccountNameW(
            None,
            PCWSTR::from_raw(name.as_ptr()),
            Some(PSID(sid.as_mut_ptr() as *mut std::ffi::c_void)),
            &mut sid_len,
            Some(PWSTR::from_raw(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
        .map_err(|e| anyhow!("LookupAccountNameW failed: {e}"))?;
        if kind != SidTypeUser {
            bail!("the name is no user's (kind {})", kind.0);
        }
        Ok(sid)
    }
}

/// This program and the libraries it loaded from its own folder: what
/// another account has to read to start the same program.
pub fn own_program_files() -> ResultType<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, std::process::id())
            .map_err(|e| anyhow!("Failed to list this program's libraries: {e}"))?;
        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        // The first one is the program itself
        let mut next = Module32FirstW(snapshot, &mut entry);
        while next.is_ok() {
            let path = &entry.szExePath;
            let len = path.iter().position(|c| *c == 0).unwrap_or(path.len());
            let path = PathBuf::from(std::ffi::OsString::from_wide(&path[..len]));
            let own = match files.first() {
                None => true,
                Some(exe) => match (exe.parent(), path.parent()) {
                    (Some(a), Some(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
                    _ => false,
                },
            };
            if own {
                files.push(path);
            }
            next = Module32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    if files.is_empty() {
        bail!("Failed to list this program's libraries: {}", std::io::Error::last_os_error());
    }
    Ok(files)
}

/// Returns the current process user SID as a standard SID string
/// (for example: `S-1-5-18`).
///
/// Source:
/// - Official SID-to-string API (`ConvertSidToStringSidW`):
///   https://learn.microsoft.com/en-us/windows/win32/api/sddl/nf-sddl-convertsidtostringsidw
pub(crate) fn current_process_user_sid_string() -> ResultType<String> {
    let mut token = HANDLE::default();
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| anyhow!("Failed to open current process token: {}", e))?;
    }
    let result = token_user_sid_string(token, "current process");
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

/// The SID of the account a token is for; `whose` names it in an error.
pub(crate) fn token_user_sid_string(token: HANDLE, whose: &str) -> ResultType<String> {
    let buffer = unsafe { read_token_user_buffer(token, whose)? };
    let token_user: TOKEN_USER =
        unsafe { std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_USER) };
    if token_user.User.Sid.0.is_null() {
        bail!("Token SID is null");
    }
    sid_string(token_user.User.Sid, whose)
}

/// `sid` as a standard SID string; `whose` names it in an error.
pub(crate) fn sid_string(sid: PSID, whose: &str) -> ResultType<String> {
    let mut sid_string_ptr = PWSTR::null();
    unsafe {
        ConvertSidToStringSidW(sid, &mut sid_string_ptr).map_err(|e| {
            anyhow!(
                "ConvertSidToStringSidW failed for the SID of {}: {}",
                whose,
                e
            )
        })?;
    }
    if sid_string_ptr.is_null() {
        bail!("ConvertSidToStringSidW returned null SID string pointer");
    }
    let _sid_string_guard = LocalAllocGuard(sid_string_ptr.0 as *mut std::ffi::c_void);
    unsafe {
        sid_string_ptr
            .to_string()
            .map_err(|e| anyhow!("Failed to decode SID string as UTF-16: {}", e))
    }
}

#[derive(Debug)]
pub(super) struct LocalAllocGuard(*mut std::ffi::c_void);

impl LocalAllocGuard {
    #[inline]
    pub(super) fn as_sid_ptr(&self) -> *mut std::ffi::c_void {
        self.0
    }
}

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if self.0.is_null() {
            return;
        }
        // Buffers returned by ConvertStringSidToSidW / SetEntriesInAclW /
        // ConvertSidToStringSidW are LocalAlloc-owned and must be LocalFree'ed.
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0)));
        }
    }
}

#[inline]
pub(super) fn sid_string_to_local_alloc_guard(sid: &str) -> ResultType<LocalAllocGuard> {
    let sid_utf16 = wide_string(sid);
    let mut sid_ptr = PSID::default();
    unsafe {
        ConvertStringSidToSidW(PCWSTR::from_raw(sid_utf16.as_ptr()), &mut sid_ptr)
            .map_err(|e| anyhow!("ConvertStringSidToSidW failed for '{}': {}", sid, e))?;
    }
    if sid_ptr.0.is_null() {
        bail!("ConvertStringSidToSidW returned null SID for '{}'", sid);
    }
    Ok(LocalAllocGuard(sid_ptr.0))
}

#[inline]
fn make_sid_trustee_entry(
    sid_ptr: *mut std::ffi::c_void,
    access_permissions: u32,
    is_group: bool,
) -> EXPLICIT_ACCESS_W {
    // `is_group` is explicitly provided by the caller from the concrete SID semantic
    // (e.g. Administrators/Authenticated Users => group, LocalSystem/current user => user).
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: access_permissions,
        // Adds to what the account has: it can be the file's own owner
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: Default::default(),
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: if is_group {
                TRUSTEE_IS_GROUP
            } else {
                TRUSTEE_IS_USER
            },
            // SAFETY: With TrusteeForm=TRUSTEE_IS_SID, ptstrName is interpreted as PSID.
            ptstrName: PWSTR::from_raw(sid_ptr as *mut u16),
        },
    }
}

/// The owner (a SID string) and the access list of the file or folder at
/// `path`, for the install-time file's check (onboard/install_file.rs).
/// No access list is `None`: everyone has every right.
pub(crate) fn owner_and_dacl(
    path: &Path,
) -> ResultType<(
    Option<String>,
    Option<Vec<crate::onboard::install_file::Ace>>,
)> {
    use windows::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACE_HEADER,
        ACL_SIZE_INFORMATION, INHERIT_ONLY_ACE, OWNER_SECURITY_INFORMATION,
    };
    let mut owner = PSID::default();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let path_utf16: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR::from_raw(path_utf16.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            &mut sd,
        )
    };
    if result.0 != 0 {
        bail!(
            "GetNamedSecurityInfoW failed for '{}': win32_error={}",
            path.display(),
            result.0
        );
    }
    let _sd_guard = LocalAllocGuard(sd.0);
    let sid_string = |sid: PSID| -> Option<String> {
        if sid.0.is_null() {
            return None;
        }
        let mut text = PWSTR::null();
        unsafe { ConvertSidToStringSidW(sid, &mut text) }.ok()?;
        if text.is_null() {
            return None;
        }
        let _guard = LocalAllocGuard(text.0 as *mut std::ffi::c_void);
        unsafe { text.to_string() }.ok()
    };
    let owner = sid_string(owner);
    if dacl.is_null() {
        return Ok((owner, None));
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    unsafe {
        GetAclInformation(
            dacl,
            &mut info as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .map_err(|e| anyhow!("GetAclInformation failed for '{}': {}", path.display(), e))?;
    let mut aces = Vec::new();
    for index in 0..info.AceCount {
        let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        if unsafe { GetAce(dacl, index, &mut ace_ptr) }.is_err() || ace_ptr.is_null() {
            bail!("GetAce failed for '{}'", path.display());
        }
        let header = unsafe { &*(ace_ptr as *const ACE_HEADER) };
        // Denied (1), denied object (6), denied callback (10) and denied
        // callback object (12) only take rights away. The other kinds are
        // read as an allow entry with the ACCESS_ALLOWED_ACE layout; an
        // object entry whose SID can't be read that way counts as someone
        // else's, which refuses the file.
        let allow = !matches!(header.AceType, 1 | 6 | 10 | 12);
        let entry = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
        let simple = matches!(header.AceType, 0 | 1 | 9 | 10);
        let sid = if simple {
            sid_string(PSID(
                (&entry.SidStart as *const u32) as *mut std::ffi::c_void,
            ))
            .unwrap_or_default()
        } else {
            String::new()
        };
        aces.push(crate::onboard::install_file::Ace {
            sid,
            mask: entry.Mask,
            allow,
            inherit_only: header.AceFlags as u32 & INHERIT_ONLY_ACE.0 as u32 != 0,
        });
    }
    Ok((owner, Some(aces)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::windows::{io::AsRawHandle, process::CommandExt},
        process::Command,
    };
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

    const USER: &str = "neodesk-acl-test";
    /// At most 14 characters: net asks a question about a longer one.
    const PASSWORD: &str = "Acl7!test-Qx92";

    /// `net user <args>`, without a window; what it said when it failed.
    fn net_user(args: &[&str]) -> Result<(), String> {
        let out = Command::new("net")
            .arg("user")
            .args(args)
            .creation_flags(0x0800_0000)
            .output()
            .map_err(|err| err.to_string())?;
        if out.status.success() {
            return Ok(());
        }
        Err(String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned())
    }

    /// Runs `program args` as the test account; its exit status, or why it
    /// didn't start.
    fn run_as_test_account(program: &Path, args: &str) -> ResultType<u32> {
        let process = super::super::create_process_with_logon(
            USER,
            PASSWORD,
            &program.to_string_lossy(),
            args,
        )?;
        let handle = HANDLE(process.as_raw_handle());
        let mut code = 0;
        unsafe {
            WaitForSingleObject(handle, 30_000);
            GetExitCodeProcess(handle, &mut code)?;
        }
        Ok(code)
    }

    /// neodeskapp/neodesk#1146: the account of the Logon start runs the
    /// program it was granted and still reads nothing else in its folder.
    #[test]
    fn the_logon_account_runs_the_program_and_reads_nothing_else() {
        let _ = net_user(&[USER, "/delete"]);
        if let Err(said) = net_user(&[USER, PASSWORD, "/add"]) {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "a runner can add an account: {said}");
            eprintln!("skipped: adding a test account needs an administrator");
            return;
        }
        // Below this account's own temporary folder, which no other
        // standard account can read
        let dir = std::env::temp_dir().join(format!("nd-acl-{}", hbb_common::rand::random::<u32>()));
        fs::create_dir(&dir).unwrap();
        let program = dir.join("program.exe");
        let neighbour = dir.join("private.txt");
        let root = std::env::var("SystemRoot").unwrap();
        fs::copy(Path::new(&root).join("System32").join("cmd.exe"), &program).unwrap();
        fs::write(&neighbour, "private").unwrap();
        let before = run_as_test_account(&program, "/d /c exit 7");
        let granted = grant_program_files(&[program.clone()], USER);
        let after = run_as_test_account(&program, "/d /c exit 7");
        let read = run_as_test_account(&program, &format!("/d /c type \"{}\"", neighbour.display()));
        let listed = run_as_test_account(&program, &format!("/d /c dir \"{}\"", dir.display()));
        // An account called like the computer: Windows finds the computer
        let computer = std::env::var("COMPUTERNAME").unwrap();
        let named_like_it = dir.join("computer.exe");
        fs::copy(&program, &named_like_it).unwrap();
        let computers_sid = account_sid(&computer);
        let to_computer = grant_program_files(&[named_like_it.clone()], &computer);
        let still_runs = run_as_test_account(&named_like_it, "/d /c exit 7");
        let users_sid = account_sid(USER);
        let _ = net_user(&[USER, "/delete"]);
        let _ = fs::remove_dir_all(&dir);
        granted.unwrap();
        assert!(users_sid.is_ok(), "{users_sid:?}");
        assert!(computers_sid.is_err(), "the computer's own ID was taken for a user's");
        to_computer.unwrap();
        assert_eq!(still_runs.unwrap(), 7, "without a user's ID the helper still starts");
        assert!(before.is_err(), "the account ran the program before the grant: {before:?}");
        assert_eq!(after.unwrap(), 7, "the account runs the program after the grant");
        assert_ne!(read.unwrap(), 0, "the account read another file of the folder");
        assert_ne!(listed.unwrap(), 0, "the account listed the folder");
    }

    #[test]
    fn the_programs_files_are_its_own_and_the_ones_it_loaded_next_to_it() {
        let files = own_program_files().unwrap();
        let exe = std::env::current_exe().unwrap();
        assert_eq!(files[0].file_name(), exe.file_name());
        for file in &files {
            assert_eq!(file.parent(), files[0].parent(), "{}", file.display());
        }
    }
}
