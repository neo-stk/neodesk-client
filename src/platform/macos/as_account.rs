//! `service --as-account <account> <note> shell|files <connection>`: root's
//! step in front of a session while nobody is signed in (signed_out.rs). It
//! looks the account up, puts itself into an audit session of its own and
//! notes that (session_mark.rs), gives root's rights up, and becomes the
//! account's login shell or the file helper. Whatever doesn't work ends it:
//! nothing goes on with root's rights.

use super::session_mark::{self, Noted, Programs, Running};
use crate::signed_out::{anybody_has_a_session, may_run_as, own_word, Account, SESSION_OPEN};
use hbb_common::{anyhow::anyhow, bail, libc, ResultType};
use std::{
    ffi::{CString, OsStr},
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

pub const ARG: &str = "--as-account";

/// The system's account under this name.
pub fn find(name: &str) -> Option<Account> {
    let c_name = CString::new(name).ok()?;
    let mut text = vec![0 as libc::c_char; 16 * 1024];
    let mut found = std::ptr::null_mut();
    let path = |text: *const libc::c_char| {
        // SAFETY: getpwnam_r filled the entry with texts inside `text`
        PathBuf::from(OsStr::from_bytes(unsafe { std::ffi::CStr::from_ptr(text) }.to_bytes()))
    };
    // SAFETY: the entry points into `text`, which outlives the copies made here
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        libc::getpwnam_r(c_name.as_ptr(), &mut entry, text.as_mut_ptr(), text.len(), &mut found);
        if found.is_null() {
            return None;
        }
        // The name as the system has it: it finds "OPS" as "ops"
        let name = std::ffi::CStr::from_ptr(entry.pw_name).to_str().ok()?.to_owned();
        Some(Account {
            uid: entry.pw_uid,
            gid: entry.pw_gid,
            home: path(entry.pw_dir),
            shell: path(entry.pw_shell),
            disabled: is_disabled(&name),
            name,
        })
    }
}

pub fn uid_of(name: &str) -> Option<u32> {
    find(name).map(|account| account.uid)
}

/// Whether an administrator disabled the account. One that can't be asked
/// about counts as disabled.
fn is_disabled(name: &str) -> bool {
    let read = Command::new("/usr/bin/dscl").args(["/Search", "-read", &format!("/Users/{name}"), "AuthenticationAuthority"]).output();
    match read {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).contains(";DisabledUser;"),
        _ => true,
    }
}

// bsm/audit.h
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AuMask {
    success: u32,
    failure: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AuTidAddr {
    port: i32,
    kind: u32,
    addr: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AuditInfoAddr {
    auid: u32,
    mask: AuMask,
    termid: AuTidAddr,
    asid: i32,
    flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AuditPinfoAddr {
    pid: i32,
    auid: u32,
    mask: AuMask,
    termid: AuTidAddr,
    asid: i32,
    flags: u64,
}

const AU_IPV4: u32 = 4;
const AU_ASSIGN_ASID: i32 = -1;
const A_GETPINFO_ADDR: i32 = 28;

extern "C" {
    fn getaudit_addr(info: *mut AuditInfoAddr, length: i32) -> i32;
    fn setaudit_addr(info: *const AuditInfoAddr, length: i32) -> i32;
    fn auditon(cmd: i32, data: *mut libc::c_void, length: u32) -> i32;
    fn proc_listallpids(buffer: *mut libc::c_void, size: i32) -> i32;
}

fn last_error(what: &str) -> hbb_common::anyhow::Error {
    anyhow!("{what}: {}", std::io::Error::last_os_error())
}

fn own_session() -> ResultType<i32> {
    let mut info = AuditInfoAddr::default();
    if unsafe { getaudit_addr(&mut info, std::mem::size_of::<AuditInfoAddr>() as i32) } != 0 {
        return Err(last_error("the audit session can't be read"));
    }
    Ok(info.asid)
}

/// Puts this process into an audit session of its own, whose number the
/// system picks. Only root can.
fn enter_new_session(uid: u32) -> ResultType<i32> {
    let before = own_session()?;
    let info = AuditInfoAddr {
        auid: uid,
        termid: AuTidAddr { kind: AU_IPV4, ..Default::default() },
        asid: AU_ASSIGN_ASID,
        ..Default::default()
    };
    if unsafe { setaudit_addr(&info, std::mem::size_of::<AuditInfoAddr>() as i32) } != 0 {
        return Err(last_error("no audit session"));
    }
    let session = own_session()?;
    if session <= 0 || session == before {
        bail!("the system gave this session no number of its own");
    }
    Ok(session)
}

struct ThisMac;

impl Programs for ThisMac {
    fn list(&self) -> std::io::Result<Vec<Running>> {
        let mut pids = vec![0i32; 16 * 1024];
        let size = (pids.len() * std::mem::size_of::<i32>()) as i32;
        let count = unsafe { proc_listallpids(pids.as_mut_ptr() as _, size) };
        if count <= 0 || count as usize >= pids.len() {
            return Err(std::io::Error::last_os_error());
        }
        let own = std::process::id() as i32;
        let mut out = Vec::new();
        for pid in pids.into_iter().take(count as usize).filter(|pid| *pid > 0) {
            let mut info = AuditPinfoAddr { pid, ..Default::default() };
            let read = unsafe {
                auditon(A_GETPINFO_ADDR, &mut info as *mut _ as _, std::mem::size_of::<AuditPinfoAddr>() as u32)
            };
            if read == 0 {
                out.push(Running { pid, session: info.asid });
            } else if pid == own || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                // It didn't just end: this Mac doesn't say
                return Err(std::io::Error::last_os_error());
            }
        }
        // A list without this process is none
        if !out.iter().any(|one| one.pid == own) {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        }
        Ok(out)
    }

    fn kill(&self, pid: i32) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

fn pause() {
    std::thread::sleep(Duration::from_millis(20));
}

/// The folder of the notes, when nobody but root can open it.
fn folder() -> ResultType<PathBuf> {
    let folder = PathBuf::from(session_mark::FOLDER);
    match std::fs::DirBuilder::new().mode(0o700).create(&folder) {
        Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => bail!("{}: {err}", folder.display()),
        _ => {}
    }
    let found = std::fs::symlink_metadata(&folder)?;
    if !found.is_dir() || found.uid() != 0 || found.mode() & 0o077 != 0 {
        bail!("{} is not root's alone", folder.display());
    }
    Ok(folder)
}

fn notes() -> Vec<Noted> {
    let Ok(folder) = folder() else { return Vec::new() };
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| session_mark::read_note(&entry.path(), &std::fs::read_to_string(entry.path()).ok()?))
        .collect()
}

pub fn has_notes() -> bool {
    std::fs::read_dir(session_mark::FOLDER).map_or(false, |mut found| found.next().is_some())
}

fn forget(file: &Path) {
    std::fs::remove_file(file).ok();
}

pub fn end_those_over(signed_in: bool) -> Vec<String> {
    session_mark::end_those_over(&ThisMac, notes(), signed_in, pause, forget)
}

/// Ends the sessions whose note starts with `mark`, whoever is signed in.
pub fn end_marked(mark: &str) -> Vec<String> {
    let of_mark = |note: &Noted| note.file.file_name().map_or(false, |name| name.to_string_lossy().starts_with(mark));
    let ours = notes().into_iter().filter(of_mark).collect();
    session_mark::end_those_over(&ThisMac, ours, true, pause, forget)
}

/// Gives root's rights up for the account's: its groups, then its group, then
/// its ID.
fn become_account(account: &Account) -> ResultType<()> {
    let name = CString::new(account.name.clone())?;
    unsafe {
        if libc::initgroups(name.as_ptr(), account.gid as _) != 0 {
            return Err(last_error("the account's groups"));
        }
        if libc::setgid(account.gid) != 0 {
            return Err(last_error("the account's group"));
        }
        if libc::setuid(account.uid) != 0 {
            return Err(last_error("the account's ID"));
        }
        if libc::getuid() != account.uid || libc::geteuid() != account.uid || libc::getegid() != account.gid {
            bail!("root's rights didn't go");
        }
        if account.uid != 0 && libc::setuid(0) == 0 {
            bail!("root's rights can be taken back");
        }
    }
    Ok(())
}

/// What the app at the login window had open is root's: the session gets its
/// three standard ones only, and a terminal of its own belongs to it.
fn leave_roots_files(account: &Account) {
    unsafe {
        if libc::isatty(0) == 1 {
            libc::fchown(0, account.uid, u32::MAX);
        }
        let most = libc::getdtablesize().clamp(256, 65536);
        for fd in 3..most {
            libc::close(fd);
        }
    }
}

fn command_of(account: &Account, what: &[String]) -> ResultType<Command> {
    let mut command = match what {
        [shell] if shell == "shell" => {
            let name = account.shell.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            if !account.shell.is_file() || matches!(name.as_str(), "false" | "nologin") {
                bail!("the account {} has no shell on this Mac", account.name);
            }
            let mut command = Command::new(&account.shell);
            // The dash makes it a login shell, as `login` starts it
            command.arg0(format!("-{name}"));
            command
        }
        [files, connection] if files == "files" && connection.parse::<i32>().is_ok() => {
            let mut command = Command::new(std::env::current_exe()?);
            command.args([FILES_ARG, connection]);
            command
        }
        _ => bail!("neither a shell nor files"),
    };
    let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_owned());
    command
        .env_clear()
        .env("HOME", &account.home)
        .env("USER", &account.name)
        .env("LOGNAME", &account.name)
        .env("SHELL", &account.shell)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("LC_CTYPE", "en_US.UTF-8")
        .env("TERM", term);
    Ok(command)
}

fn start(name: &str, note: &str, what: &[String]) -> ResultType<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("only root's service starts this");
    }
    if !session_mark::is_name(note) {
        bail!("no name for its note");
    }
    let account = find(name);
    may_run_as(name, account.as_ref(), own_word().1).map_err(|why| anyhow!(why))?;
    let account = account.ok_or_else(|| anyhow!("no account"))?;
    let mut command = command_of(&account, what)?;
    // The one that started this is the app at the login window
    let opener = unsafe { libc::getppid() };
    if opener <= 1 {
        bail!("the app that started this is gone");
    }
    let session = enter_new_session(account.uid)?;
    let file = folder()?.join(note);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)?
        .write_all(session_mark::note_text(session, opener).as_bytes())?;
    // What can't be found again can't be ended
    let own = std::process::id() as i32;
    let found = ThisMac.list().map_err(|err| anyhow!("this Mac doesn't say which programs are in a session: {err}"));
    if !found.as_ref().map_or(false, |all| all.contains(&Running { pid: own, session })) {
        forget(&file);
        found?;
        bail!("this session can't be found again");
    }
    // The note is there from here on, so root's service ends this session at a
    // sign-in. One before that is seen here
    if anybody_has_a_session() {
        forget(&file);
        bail!(SESSION_OPEN);
    }
    leave_roots_files(&account);
    become_account(&account)?;
    if std::env::set_current_dir(&account.home).is_err() {
        std::env::set_current_dir("/")?;
    }
    Err(anyhow!("{}", command.exec()))
}

/// The file helper's argument, and the helper itself once root's rights are
/// gone. The program of the service runs it.
pub const FILES_ARG: &str = crate::server::file_helper::ARG;

pub fn run_files(args: &[String]) {
    if unsafe { libc::geteuid() } == 0 && !own_word().1 {
        return;
    }
    crate::server::file_helper::run(args);
}

/// Becomes the session. Returns only when that didn't work; the terminal
/// shows why.
pub fn run(args: &[String]) -> i32 {
    let [name, note, what @ ..] = args else {
        eprintln!("{ARG} is for the app at the login window");
        return 1;
    };
    if let Err(err) = start(name, note, what) {
        eprintln!("NeoDesk can't open this session: {err}");
    }
    1
}
