//! NeoDesk Headless on Windows: a token for the shell account without its
//! password (A283 on Windows Server Core).
//!
//! The service runs as SYSTEM and nobody is signed in at a Server Core
//! console, so there is no session token to borrow. An S4U logon
//! ("service for user", what Task Scheduler uses for tasks that run whether
//! the user is signed in or not) gives a token for any local or domain
//! account by name: SYSTEM holds the TCB privilege it needs. Local accounts
//! go through MSV1_0, domain accounts through Kerberos (which needs the
//! domain controller). The logon is of the network type, which every
//! account of the Users group may have; the token has no network
//! credentials, so the shell reaches other computers as the computer, not
//! as the account.
//!
//! The functions are declared here rather than taken from the `windows`
//! crate: the LSA structures are small and this keeps their layout in view.

use std::{ffi::c_void, ptr};

use hbb_common::log;

type Handle = isize;
type NtStatus = i32;

#[repr(C)]
struct LsaString {
    length: u16,
    maximum_length: u16,
    buffer: *const u8,
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Luid {
    low_part: u32,
    high_part: i32,
}

#[repr(C)]
struct TokenSource {
    source_name: [u8; 8],
    source_identifier: Luid,
}

#[repr(C)]
#[derive(Default)]
struct QuotaLimits {
    paged_pool_limit: usize,
    non_paged_pool_limit: usize,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    pagefile_limit: usize,
    time_limit: i64,
}

/// MSV1_0_S4U_LOGON and KERB_S4U_LOGON have the same layout: the message
/// type, flags, the account and its domain (or realm).
#[repr(C)]
struct S4uLogon {
    message_type: u32,
    flags: u32,
    user: UnicodeString,
    domain: UnicodeString,
}

/// MsV1_0S4ULogon and KerbS4ULogon are both 12
const S4U_LOGON: u32 = 12;
/// SECURITY_LOGON_TYPE Network
const LOGON_NETWORK: u32 = 3;

#[link(name = "secur32")]
extern "system" {
    fn LsaRegisterLogonProcess(name: *const LsaString, handle: *mut Handle, mode: *mut u32) -> NtStatus;
    fn LsaLookupAuthenticationPackage(handle: Handle, name: *const LsaString, package: *mut u32) -> NtStatus;
    #[allow(clippy::too_many_arguments)]
    fn LsaLogonUser(
        handle: Handle,
        origin: *const LsaString,
        logon_type: u32,
        package: u32,
        auth: *const c_void,
        auth_len: u32,
        local_groups: *const c_void,
        source: *const TokenSource,
        profile: *mut *mut c_void,
        profile_len: *mut u32,
        logon_id: *mut Luid,
        token: *mut Handle,
        quotas: *mut QuotaLimits,
        sub_status: *mut NtStatus,
    ) -> NtStatus;
    fn LsaFreeReturnBuffer(buffer: *mut c_void) -> NtStatus;
    fn LsaDeregisterLogonProcess(handle: Handle) -> NtStatus;
}

#[link(name = "advapi32")]
extern "system" {
    fn LsaNtStatusToWinError(status: NtStatus) -> u32;
    fn AllocateLocallyUniqueId(luid: *mut Luid) -> i32;
    fn GetTokenInformation(token: Handle, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
    fn DuplicateTokenEx(
        token: Handle,
        access: u32,
        attributes: *const c_void,
        level: u32,
        kind: u32,
        new_token: *mut Handle,
    ) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn LookupAccountSidW(
        system: *const u16,
        sid: *const c_void,
        name: *mut u16,
        name_len: *mut u32,
        domain: *mut u16,
        domain_len: *mut u32,
        sid_use: *mut u32,
    ) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CloseHandle(handle: Handle) -> i32;
    fn CreateDirectoryW(path: *const u16, attributes: *const SecurityAttributes) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

/// TOKEN_INFORMATION_CLASS TokenUser
const TOKEN_USER_CLASS: u32 = 1;
/// MAXIMUM_ALLOWED
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
/// SECURITY_IMPERSONATION_LEVEL SecurityImpersonation
const SECURITY_IMPERSONATION: u32 = 2;
/// TOKEN_TYPE TokenPrimary
const TOKEN_PRIMARY: u32 = 1;

/// The account of a token as `DOMAIN\name`.
pub fn token_user_name(token: Handle) -> Result<String, String> {
    let mut len = 0u32;
    unsafe { GetTokenInformation(token, TOKEN_USER_CLASS, ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(format!("no token user: {}", std::io::Error::last_os_error()));
    }
    let mut info = vec![0u8; len as usize];
    if unsafe { GetTokenInformation(token, TOKEN_USER_CLASS, info.as_mut_ptr() as *mut c_void, len, &mut len) } == 0 {
        return Err(format!("no token user: {}", std::io::Error::last_os_error()));
    }
    // TOKEN_USER starts with SID_AND_ATTRIBUTES, whose first field is the SID pointer
    let sid = unsafe { ptr::read_unaligned(info.as_ptr() as *const *const c_void) };
    let (mut name, mut domain) = (vec![0u16; 256], vec![0u16; 256]);
    let (mut name_len, mut domain_len, mut sid_use) = (256u32, 256u32, 0u32);
    let ok = unsafe {
        LookupAccountSidW(
            ptr::null(),
            sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut sid_use,
        )
    };
    if ok == 0 {
        return Err(format!("no account for the token: {}", std::io::Error::last_os_error()));
    }
    Ok(format!(
        "{}\\{}",
        String::from_utf16_lossy(&domain[..domain_len as usize]),
        String::from_utf16_lossy(&name[..name_len as usize])
    ))
}

/// Which authentication package an account logs on through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Account {
    /// A local account: MSV1_0 with the computer's name as its domain
    Local { name: String, computer: String },
    /// A domain account: Kerberos with the name (or UPN) and the realm
    Domain { name: String, realm: String },
}

/// The account a shell user names, on the computer `computer`: `name` and
/// `.\name` are local, `COMPUTER\name` is local too, `DOMAIN\name` and
/// `name@domain` are domain accounts.
pub fn account_of(user: &str, computer: &str) -> Account {
    let user = user.trim();
    if let Some((domain, name)) = user.split_once('\\') {
        if domain.is_empty() || domain == "." || domain.eq_ignore_ascii_case(computer) {
            return Account::Local { name: name.to_owned(), computer: computer.to_owned() };
        }
        return Account::Domain { name: name.to_owned(), realm: domain.to_owned() };
    }
    if user.contains('@') {
        return Account::Domain { name: user.to_owned(), realm: String::new() };
    }
    Account::Local { name: user.to_owned(), computer: computer.to_owned() }
}

/// The S4U logon structure with its two strings behind it in one buffer,
/// as LsaLogonUser wants it (the strings' pointers point into the buffer).
pub(crate) fn s4u_buffer(user: &str, domain: &str) -> Vec<u8> {
    let user: Vec<u16> = user.encode_utf16().collect();
    let domain: Vec<u16> = domain.encode_utf16().collect();
    let head = std::mem::size_of::<S4uLogon>();
    let mut buf = vec![0u8; head + (user.len() + domain.len()) * 2];
    let base = buf.as_mut_ptr();
    unsafe {
        let user_at = base.add(head) as *mut u16;
        ptr::copy_nonoverlapping(user.as_ptr(), user_at, user.len());
        let domain_at = user_at.add(user.len());
        ptr::copy_nonoverlapping(domain.as_ptr(), domain_at, domain.len());
        let logon = S4uLogon {
            message_type: S4U_LOGON,
            flags: 0,
            user: UnicodeString {
                length: (user.len() * 2) as u16,
                maximum_length: (user.len() * 2) as u16,
                buffer: user_at,
            },
            domain: UnicodeString {
                length: (domain.len() * 2) as u16,
                maximum_length: (domain.len() * 2) as u16,
                buffer: if domain.is_empty() { ptr::null_mut() } else { domain_at },
            },
        };
        ptr::write_unaligned(base as *mut S4uLogon, logon);
    }
    buf
}

fn lsa_string(s: &'static [u8]) -> LsaString {
    LsaString { length: s.len() as u16, maximum_length: s.len() as u16, buffer: s.as_ptr() }
}

fn nt_error(what: &str, status: NtStatus) -> String {
    let code = unsafe { LsaNtStatusToWinError(status) };
    format!("{what}: {}", std::io::Error::from_raw_os_error(code as i32))
}

/// This computer's name, as local accounts name their domain.
pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

/// A token of `user`, logged on by S4U. The caller closes it. Needs the
/// TCB privilege (SYSTEM); without it LSA refuses the logon process.
pub fn s4u_token(user: &str) -> Result<Handle, String> {
    let (package, name, domain): (&'static [u8], String, String) = match account_of(user, &computer_name()) {
        Account::Local { name, computer } => (b"MICROSOFT_AUTHENTICATION_PACKAGE_V1_0", name, computer),
        Account::Domain { name, realm } => (b"Kerberos", name, realm),
    };
    let logon_name = lsa_string(b"NeoDesk");
    let mut lsa: Handle = 0;
    let mut mode = 0u32;
    let status = unsafe { LsaRegisterLogonProcess(&logon_name, &mut lsa, &mut mode) };
    if status != 0 {
        return Err(nt_error("LSA did not take the logon (the service must run as SYSTEM)", status));
    }
    struct Lsa(Handle);
    impl Drop for Lsa {
        fn drop(&mut self) {
            unsafe { LsaDeregisterLogonProcess(self.0) };
        }
    }
    let lsa = Lsa(lsa);
    let package_name = lsa_string(package);
    let mut package_id = 0u32;
    let status = unsafe { LsaLookupAuthenticationPackage(lsa.0, &package_name, &mut package_id) };
    if status != 0 {
        return Err(nt_error("no authentication package", status));
    }
    let buffer = s4u_buffer(&name, &domain);
    let mut source = TokenSource { source_name: *b"NeoDesk\0", source_identifier: Luid::default() };
    unsafe { AllocateLocallyUniqueId(&mut source.source_identifier) };
    let origin = lsa_string(b"NeoDesk Headless");
    let mut profile: *mut c_void = ptr::null_mut();
    let mut profile_len = 0u32;
    let mut logon_id = Luid::default();
    let mut token: Handle = 0;
    let mut quotas = QuotaLimits::default();
    let mut sub_status: NtStatus = 0;
    let status = unsafe {
        LsaLogonUser(
            lsa.0,
            &origin,
            LOGON_NETWORK,
            package_id,
            buffer.as_ptr() as *const c_void,
            buffer.len() as u32,
            ptr::null(),
            &source,
            &mut profile,
            &mut profile_len,
            &mut logon_id,
            &mut token,
            &mut quotas,
            &mut sub_status,
        )
    };
    if !profile.is_null() {
        unsafe { LsaFreeReturnBuffer(profile) };
    }
    if status != 0 {
        let why = if sub_status != 0 { sub_status } else { status };
        return Err(nt_error(&format!("the account {user} did not log on"), why));
    }
    Ok(token)
}

#[repr(C)]
struct ProfileInfoW {
    size: u32,
    flags: u32,
    user_name: *mut u16,
    profile_path: *mut u16,
    default_path: *mut u16,
    server_name: *mut u16,
    policy_path: *mut u16,
    profile: Handle,
}

/// PI_NOUI: no message box when the profile can't load
const PI_NOUI: u32 = 1;

#[link(name = "userenv")]
extern "system" {
    fn LoadUserProfileW(token: Handle, info: *mut ProfileInfoW) -> i32;
}

/// Loads (and the first time creates) the account's profile, so the shell
/// has its home folder, HKCU and environment. A profile that doesn't load
/// is logged; the shell still starts.
fn load_profile(token: Handle, user: &str) {
    let name = match account_of(user, &computer_name()) {
        Account::Local { name, .. } | Account::Domain { name, .. } => name,
    };
    let mut wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info = ProfileInfoW {
        size: std::mem::size_of::<ProfileInfoW>() as u32,
        flags: PI_NOUI,
        user_name: wide.as_mut_ptr(),
        profile_path: ptr::null_mut(),
        default_path: ptr::null_mut(),
        server_name: ptr::null_mut(),
        policy_path: ptr::null_mut(),
        profile: 0,
    };
    if unsafe { LoadUserProfileW(token, &mut info) } == 0 {
        log::warn!(
            "NeoDesk Headless: the profile of {user} did not load: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// Whether the shell user is this computer's SYSTEM account, which the
/// service runs as: `root` (the Linux word the console may send), `SYSTEM`,
/// `LocalSystem` or `NT AUTHORITY\SYSTEM`.
pub fn is_system_name(user: &str) -> bool {
    let u = user.trim().to_ascii_lowercase();
    matches!(u.as_str(), "root" | "system" | "localsystem" | "nt authority\\system")
}

/// The token a terminal of `user` runs with: None for SYSTEM (the
/// service's own), else the account's S4U token as a primary token with
/// its profile loaded. The caller closes it.
pub fn terminal_token(user: &str) -> Result<Option<Handle>, String> {
    if is_system_name(user) {
        return Ok(None);
    }
    let token = s4u_token(user)?;
    let primary = primary_token(token);
    unsafe { CloseHandle(token) };
    let primary = primary?;
    load_profile(primary, user);
    Ok(Some(primary))
}

/// A primary token of `token`, which a network logon hands out as an
/// impersonation token: CreateProcessAsUser takes primary tokens only.
fn primary_token(token: Handle) -> Result<Handle, String> {
    let mut primary: Handle = 0;
    let ok = unsafe {
        DuplicateTokenEx(token, MAXIMUM_ALLOWED, ptr::null(), SECURITY_IMPERSONATION, TOKEN_PRIMARY, &mut primary)
    };
    if ok == 0 {
        return Err(format!("no primary token: {}", std::io::Error::last_os_error()));
    }
    Ok(primary)
}

/// The install-time file `neodesk --enroll` writes on Windows: under
/// %ProgramData%, readable by Administrators and SYSTEM only.
pub fn install_file_path() -> std::path::PathBuf {
    let base = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
    std::path::Path::new(&base).join(crate::get_app_name()).join("neodesk-install.txt")
}

/// Makes `dir` a folder that belongs to Administrators, which they and SYSTEM
/// alone can open, as the service makes its own (hbb_common
/// config/service_dir.rs). One that others can change is moved aside first.
fn own_folder(dir: &std::path::Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(dir).is_ok() {
        let Err(err) = crate::platform::windows::admins_alone(dir) else {
            return Ok(());
        };
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let aside = dir.with_file_name(format!("{name}.untrusted-{}", hbb_common::get_time()));
        log::warn!("{} moves to {}: {err}", dir.display(), aside.display());
        std::fs::rename(dir, &aside)?;
    }
    make_private_dir(dir)
}

/// A new folder with these rights from its first moment, whatever the folder
/// above passes on. Fails when there is one.
pub(crate) fn make_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let sddl: Vec<u16> = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0".encode_utf16().collect();
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor = ptr::null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, ptr::null_mut()) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let attributes = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor,
            inherit_handle: 0,
        };
        let made = match CreateDirectoryW(path.as_ptr(), &attributes) {
            0 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        };
        LocalFree(descriptor);
        made
    }
}

/// Like [`make_private_dir`], but Users may also read: the Data protection kept
/// copy's own folder, so the person's own app window that calls out can read
/// the rules, while only the system and administrators change them (#1464). The
/// SDDL adds Users (BU) read-and-execute (inheritable) to SYSTEM and
/// Administrators full; it is set from the first moment, as for make_private_dir.
pub(crate) fn make_readable_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let sddl: Vec<u16> = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)\0"
        .encode_utf16()
        .collect();
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor = ptr::null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let attributes = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor,
            inherit_handle: 0,
        };
        let made = match CreateDirectoryW(path.as_ptr(), &attributes) {
            0 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        };
        LocalFree(descriptor);
        made
    }
}

/// Owns the folder of the readable kept copy: kept as-is when the system and
/// administrators alone can change it (admins_alone), else moved aside and made
/// anew with Users read ([`make_readable_private_dir`]). Mirrors [`own_folder`].
fn own_readable_folder(dir: &std::path::Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(dir).is_ok() {
        let Err(err) = crate::platform::windows::admins_alone(dir) else {
            return Ok(());
        };
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let aside = dir.with_file_name(format!("{name}.untrusted-{}", hbb_common::get_time()));
        log::warn!("{} moves to {}: {err}", dir.display(), aside.display());
        std::fs::rename(dir, &aside)?;
    }
    make_readable_private_dir(dir)
}

/// Like [`write_private_file`], but Users may read the file and its folder: the
/// Data protection kept copy, which the person's own app window reads while only
/// the system and administrators change it (#1464). The install-time file and
/// the event queue stay admins-and-SYSTEM only via [`write_private_file`].
pub(crate) fn write_readable_private_file(
    path: &std::path::Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        // Own the parent (%ProgramData%\<app>) admins-only first, so the folder
        // above the kept copy exists even when nothing installed it yet (a
        // Desktop or Companion without --enroll) and a normal user can't
        // pre-create it to own it and rename the Users-readable folder out from
        // under it ("no copy yet" would then leave their own calls ungated).
        // Then make the kept copy's own folder Users-readable (#1464).
        if let Some(parent) = dir.parent() {
            own_folder(parent)?;
        }
        own_readable_folder(dir)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("neodesk");
    let next = path.with_file_name(format!("{name}.new"));
    match std::fs::remove_file(&next) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    std::fs::write(&next, bytes)?;
    // SYSTEM and Administrators full, Users read-and-execute only (no write).
    let rights: [&[&str]; 2] = [
        &[
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-32-544:F",
            "*S-1-5-18:F",
            "*S-1-5-32-545:(RX)",
        ],
        &["/setowner", "*S-1-5-32-544"],
    ];
    for args in rights {
        let status = std::process::Command::new("icacls")
            .arg(&next)
            .args(args)
            .stdout(std::process::Stdio::null())
            .status()?;
        if !status.success() {
            let _ = std::fs::remove_file(&next);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "icacls did not restrict the file",
            ));
        }
    }
    std::fs::rename(&next, path)
}

/// Writes the install-time file and takes its inherited rights away:
/// Administrators (S-1-5-32-544) and SYSTEM (S-1-5-18) only, and it belongs
/// to Administrators: an owner may always change the rights, and Windows
/// makes some administrators' accounts the owner of what they create. Next to
/// it first, then in its place, so it never keeps another account's file.
pub fn write_install_file(text: &str) -> std::io::Result<()> {
    write_install_file_at(&install_file_path(), text)
}

pub(crate) fn write_install_file_at(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    write_private_file(path, text.as_bytes())
}

/// Writes `bytes` to `path` so that Administrators (S-1-5-32-544) and SYSTEM
/// (S-1-5-18) alone can change it, and it belongs to Administrators: its folder
/// is made theirs first ([`own_folder`]), then the file is written next to it,
/// its inherited rights are taken away and set explicitly, and it is renamed
/// into place, so it never keeps another account's file. Used for the
/// install-time file and the Data protection kept copy (#1464).
pub(crate) fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        own_folder(dir)?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("neodesk");
    let next = path.with_file_name(format!("{name}.new"));
    match std::fs::remove_file(&next) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    std::fs::write(&next, bytes)?;
    let rights: [&[&str]; 2] = [
        &["/inheritance:r", "/grant:r", "*S-1-5-32-544:F", "*S-1-5-18:F"],
        &["/setowner", "*S-1-5-32-544"],
    ];
    for args in rights {
        let status = std::process::Command::new("icacls")
            .arg(&next)
            .args(args)
            .stdout(std::process::Stdio::null())
            .status()?;
        if !status.success() {
            let _ = std::fs::remove_file(&next);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "icacls did not restrict the file",
            ));
        }
    }
    std::fs::rename(&next, path)
}

/// Restarts the NeoDesk service (its name is the app's name) and waits
/// for it to stop first, as `sc stop` returns before it has.
pub fn restart_service() -> bool {
    let name = crate::get_app_name();
    let _ = std::process::Command::new("sc.exe")
        .args(["stop", &name])
        .stdout(std::process::Stdio::null())
        .status();
    for _ in 0..40 {
        let out = std::process::Command::new("sc.exe").args(["query", &name]).output();
        if out.map_or(true, |o| String::from_utf8_lossy(&o.stdout).contains("STOPPED")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    std::process::Command::new("sc.exe")
        .args(["start", &name])
        .stdout(std::process::Stdio::null())
        .status()
        .map_or(false, |s| s.success())
}

/// The account that runs the elevated command, as the default shell user:
/// `USERNAME`, with `USERDOMAIN` in front when that is a domain; never
/// SYSTEM or a computer account.
pub fn invoking_user() -> Option<String> {
    let user = std::env::var("USERNAME").ok()?.trim().to_owned();
    if user.is_empty() || is_system_name(&user) || user.ends_with('$') {
        return None;
    }
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    if domain.is_empty() || domain.eq_ignore_ascii_case(&computer_name()) {
        Some(user)
    } else {
        Some(format!("{domain}\\{user}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_names_are_the_services_own_account() {
        for n in ["root", "SYSTEM", "LocalSystem", "NT AUTHORITY\\SYSTEM", " system "] {
            assert!(is_system_name(n), "{n}");
        }
        for n in ["ops", "systemd", "CORP\\system-admin"] {
            assert!(!is_system_name(n), "{n}");
        }
    }

    /// The install-time file counts only where administrators alone can
    /// change it. `--enroll` starts a folder of its own where others can.
    #[test]
    fn the_install_file_is_the_administrators_alone() {
        if !crate::platform::is_elevated(None).unwrap_or(false) {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "a runner is elevated");
            eprintln!("skipped: the folder belongs to administrators");
            return;
        }
        use crate::platform::windows::{admins_alone, admins_file_text};
        let refused = |path: &std::path::Path| admins_alone(path).err().map(|err| err.to_string());
        let root = std::env::temp_dir().join(format!("nd-headless-{}", hbb_common::rand::random::<u32>()));
        let dir = root.join("NeoDesk Headless");
        let file = dir.join("neodesk-install.txt");
        std::fs::create_dir_all(&dir).unwrap();
        let open = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)M"])
            .status()
            .unwrap();
        assert!(open.success());
        std::fs::write(&file, "server=other.example").unwrap();
        let planted = admins_file_text(&file);
        let written = write_install_file_at(&file, "server=desk.example.com");
        let why = (refused(&dir), refused(&file));
        let own = admins_file_text(&file);
        let again = write_install_file_at(&file, "server=new.example.com");
        let second = admins_file_text(&file);
        let folders = std::fs::read_dir(&root).unwrap().count();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(planted, None);
        written.unwrap();
        assert_eq!(why, (None, None));
        assert_eq!(own.as_deref(), Some("server=desk.example.com"));
        again.unwrap();
        assert_eq!(second.as_deref(), Some("server=new.example.com"));
        assert_eq!(folders, 2, "the open folder moved aside, the own one stayed");
    }

    /// #1464: an installed app's SYSTEM host process keeps the Data protection
    /// copy where only administrators and the system can change it, and reads it
    /// back only while that holds — a copy a person could change is refused.
    #[test]
    fn the_kept_copy_is_the_administrators_alone() {
        if !crate::platform::is_elevated(None).unwrap_or(false) {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "a runner is elevated");
            eprintln!("skipped: the folder belongs to administrators");
            return;
        }
        use crate::platform::windows::read_managed;
        let root = std::env::temp_dir().join(format!("nd-dlp-{}", hbb_common::rand::random::<u32>()));
        let dir = root.join("NeoDesk");
        let file = dir.join("neodesk-dataprotection.json");
        std::fs::create_dir_all(&dir).unwrap();
        // A copy planted in a folder a standard user can change is refused, so
        // it is never read as "no rules".
        let open = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", "*S-1-5-32-545:(OI)(CI)M"])
            .status()
            .unwrap();
        assert!(open.success());
        std::fs::write(&file, "[]").unwrap();
        let planted = read_managed(&file);
        // The service writes it: now only administrators and the system can
        // change it, and read_managed returns it.
        let written = write_private_file(&file, b"[{\"policy_type\":\"file_transfer\"}]");
        let own = read_managed(&file);
        let folders = std::fs::read_dir(&root).unwrap().count();
        let _ = std::fs::remove_dir_all(&root);
        assert!(planted.is_err(), "a copy a person can change is refused: {planted:?}");
        written.unwrap();
        assert_eq!(own.unwrap().as_deref(), Some("[{\"policy_type\":\"file_transfer\"}]"));
        assert_eq!(folders, 2, "the open folder moved aside, the own one stayed");
    }

    #[test]
    fn account_names_pick_the_package() {
        let local = |n: &str| Account::Local { name: n.into(), computer: "SRV01".into() };
        assert_eq!(account_of("ops", "SRV01"), local("ops"));
        assert_eq!(account_of(".\\ops", "SRV01"), local("ops"));
        assert_eq!(account_of("srv01\\ops", "SRV01"), local("ops"));
        assert_eq!(
            account_of("CORP\\ops", "SRV01"),
            Account::Domain { name: "ops".into(), realm: "CORP".into() }
        );
        assert_eq!(
            account_of("ops@corp.example", "SRV01"),
            Account::Domain { name: "ops@corp.example".into(), realm: "".into() }
        );
    }

    #[test]
    fn the_s4u_buffer_points_into_itself() {
        let buf = s4u_buffer("ops", "SRV01");
        let head = std::mem::size_of::<S4uLogon>();
        assert_eq!(buf.len(), head + (3 + 5) * 2);
        let logon = unsafe { ptr::read_unaligned(buf.as_ptr() as *const S4uLogon) };
        assert_eq!(logon.message_type, 12);
        assert_eq!(logon.user.length, 6);
        assert_eq!(logon.domain.length, 10);
        assert_eq!(logon.user.buffer as usize, buf.as_ptr() as usize + head);
        assert_eq!(logon.domain.buffer as usize, buf.as_ptr() as usize + head + 6);
        let user = unsafe { std::slice::from_raw_parts(logon.user.buffer, 3) };
        assert_eq!(String::from_utf16(user).unwrap(), "ops");
    }

    /// Run as SYSTEM (the Windows CI runs the tests so through a
    /// scheduled task): an S4U token for a local account names that
    /// account. Elsewhere it says so and passes.
    #[test]
    fn an_s4u_token_is_the_accounts() {
        let Ok(user) = std::env::var("NEODESK_TEST_S4U_USER") else {
            eprintln!("skipped: set NEODESK_TEST_S4U_USER and run as SYSTEM");
            return;
        };
        let token = s4u_token(&user).expect("S4U logon");
        let name = token_user_name(token).expect("token user");
        unsafe { CloseHandle(token) };
        assert!(name.eq_ignore_ascii_case(&user) || name.to_lowercase().ends_with(&format!("\\{}", user.to_lowercase())), "{name}");
    }
}
