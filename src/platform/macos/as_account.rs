//! `service --as-account <account> <note> shell|files <connection>`: root's
//! step in front of a session while nobody is signed in (signed_out.rs). It
//! looks the account up, puts itself into an audit session of its own and
//! notes that (session_mark.rs), gives root's rights up, and becomes the
//! account's login shell or the file helper. Whatever doesn't work ends it:
//! nothing goes on with root's rights.

use super::session_mark::{self, Note, Noted, Programs};
use crate::signed_out::{anybody_has_a_session, may_run_as, own_word, Account, SESSION_OPEN};
use hbb_common::{anyhow::anyhow, bail, libc, ResultType};
use std::{
    ffi::{CString, OsStr},
    io::Write,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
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
    fn sysctlbyname(
        name: *const libc::c_char,
        old: *mut libc::c_void,
        old_size: *mut usize,
        new: *mut libc::c_void,
        new_size: usize,
    ) -> i32;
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
    fn pids(&self) -> std::io::Result<Vec<i32>> {
        let mut room = 4096;
        loop {
            let mut pids = vec![0i32; room];
            let size = (pids.len() * std::mem::size_of::<i32>()) as i32;
            // SAFETY: the buffer has the size that is named
            let count = unsafe { proc_listallpids(pids.as_mut_ptr() as _, size) };
            if count <= 0 {
                return Err(std::io::Error::last_os_error());
            }
            if (count as usize) < room {
                pids.truncate(count as usize);
                // A list without this process is none
                if !pids.contains(&(std::process::id() as i32)) {
                    return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
                }
                return Ok(pids);
            }
            // Full: some may be missing
            room *= 2;
            if room > 4 << 20 {
                return Err(std::io::Error::from(std::io::ErrorKind::OutOfMemory));
            }
        }
    }

    fn session_of(&self, pid: i32) -> std::io::Result<Option<i32>> {
        let mut info = AuditPinfoAddr { pid, ..Default::default() };
        let size = std::mem::size_of::<AuditPinfoAddr>() as u32;
        // SAFETY: the structure is the one of the command, in its size
        if unsafe { auditon(A_GETPINFO_ADDR, &mut info as *mut _ as _, size) } == 0 {
            return Ok(Some(info.asid));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) && pid != std::process::id() as i32 {
            return Ok(None);
        }
        // It didn't just end: this Mac doesn't say
        Err(err)
    }

    fn stop(&self, pid: i32) {
        unsafe { libc::kill(pid, libc::SIGSTOP) };
    }

    fn kill(&self, pid: i32) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// What names this start of the Mac, "" when it can't be read.
fn this_start() -> String {
    let mut text = [0u8; 64];
    let mut size = text.len();
    let name = b"kern.bootsessionuuid\0";
    // SAFETY: the buffer has the size that is named
    let read = unsafe {
        sysctlbyname(name.as_ptr() as _, text.as_mut_ptr() as _, &mut size, std::ptr::null_mut(), 0)
    };
    if read != 0 {
        return String::new();
    }
    let text = text.split(|b| *b == 0).next().unwrap_or(&[]);
    std::str::from_utf8(text).ok().filter(|text| !text.contains(char::is_whitespace)).unwrap_or("").to_owned()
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

fn files() -> Vec<String> {
    std::fs::read_dir(session_mark::FOLDER)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

fn notes() -> Vec<Noted> {
    let Ok(folder) = folder() else { return Vec::new() };
    let start = this_start();
    let mut out = Vec::new();
    for name in files().into_iter().filter(|name| session_mark::is_note(name)) {
        let file = folder.join(name);
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        match session_mark::read_note(&file, &text, &start) {
            Note::Counts(note) => out.push(note),
            Note::Stale => forget(&file),
            Note::Unknown => {}
        }
    }
    out
}

pub fn has_notes() -> bool {
    files().iter().any(|name| session_mark::is_note(name))
}

fn forget(file: &Path) {
    std::fs::remove_file(file).ok();
}

pub fn end_those_over(signed_in: bool) -> Vec<String> {
    session_mark::end_those_over(&ThisMac, notes(), signed_in, pause, forget)
}

/// Gives up the sessions with this mark and ends those that are open. A step
/// that hasn't written its note yet finds that they are given up.
pub fn end_marked(mark: &str) -> Vec<String> {
    let written = folder().and_then(|folder| {
        let file = folder.join(session_mark::given_up_file(mark));
        std::fs::write(&file, "")?;
        Ok(file)
    });
    let of_mark = |note: &Noted| note.file.file_name().map_or(false, |name| name.to_string_lossy().starts_with(mark));
    let ours = notes().into_iter().filter(of_mark).collect();
    let mut wrong = session_mark::end_those_over(&ThisMac, ours, true, pause, forget);
    match written {
        Ok(file) => {
            std::thread::spawn(move || {
                // No step takes that long. What is left goes at a restart
                std::thread::sleep(Duration::from_secs(60));
                forget(&file);
            });
        }
        Err(err) => wrong.push(format!("the end of a session can't be noted: {err}")),
    }
    wrong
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

/// The program a session becomes.
struct Program {
    path: PathBuf,
    args: Vec<String>,
    env: Vec<(&'static str, std::ffi::OsString)>,
}

fn program_of(account: &Account, what: &[String]) -> ResultType<Program> {
    let (path, args) = match what {
        [shell] if shell == "shell" => {
            let name = account.shell.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            if !account.shell.is_file() || matches!(name.as_str(), "false" | "nologin") {
                bail!("the account {} has no shell on this Mac", account.name);
            }
            // The dash makes it a login shell, as `login` starts it
            (account.shell.clone(), vec![format!("-{name}")])
        }
        [files, connection] if files == "files" && connection.parse::<i32>().is_ok() => {
            (std::env::current_exe()?, vec!["service".to_owned(), FILES_ARG.to_owned(), connection.clone()])
        }
        _ => bail!("neither a shell nor files"),
    };
    let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_owned());
    let env = vec![
        ("HOME", account.home.clone().into_os_string()),
        ("USER", account.name.clone().into()),
        ("LOGNAME", account.name.clone().into()),
        ("SHELL", account.shell.clone().into_os_string()),
        ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("LC_CTYPE", "en_US.UTF-8".into()),
        ("TERM", term.into()),
    ];
    Ok(Program { path, args, env })
}

/// spawn.h of macOS: the program takes the place of this process.
const POSIX_SPAWN_SETEXEC: i32 = 0x40;

type Disclaim = unsafe extern "C" fn(*mut libc::posix_spawnattr_t, i32) -> i32;

/// The call that makes a program answer for itself in macOS's privacy
/// settings. It is in no header, so it is looked up. None when this macOS
/// doesn't have it.
fn disclaim() -> Option<Disclaim> {
    // SAFETY: a name with its end; the function has had this form since 10.14
    unsafe {
        let found = libc::dlsym(libc::RTLD_DEFAULT, b"responsibility_spawnattrs_setdisclaim\0".as_ptr() as _);
        (!found.is_null()).then(|| std::mem::transmute::<*mut libc::c_void, Disclaim>(found))
    }
}

/// Becomes `program`, without what macOS allows NeoDesk: the screen, the
/// keyboard and the folders it protects count by the program that is
/// responsible, which would still be the app. Returns only when it failed.
fn become_program(program: &Program, disclaim: Disclaim) -> hbb_common::anyhow::Error {
    let text = |text: Vec<u8>| CString::new(text);
    let args: Result<Vec<CString>, _> = program.args.iter().map(|arg| text(arg.clone().into_bytes())).collect();
    let env: Result<Vec<CString>, _> = program
        .env
        .iter()
        .map(|(name, value)| text([name.as_bytes(), b"=", value.clone().into_vec().as_slice()].concat()))
        .collect();
    let (Ok(path), Ok(args), Ok(env)) = (text(program.path.as_os_str().as_bytes().to_vec()), args, env) else {
        return anyhow!("a name with a zero in it");
    };
    let list = |texts: &[CString]| -> Vec<*mut libc::c_char> {
        texts.iter().map(|text| text.as_ptr() as *mut _).chain(std::iter::once(std::ptr::null_mut())).collect()
    };
    let (args, env) = (list(&args), list(&env));
    // SAFETY: the texts live until the call, and both lists end with null
    unsafe {
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        let (mut all, mut none): (libc::sigset_t, libc::sigset_t) = (std::mem::zeroed(), std::mem::zeroed());
        libc::sigfillset(&mut all);
        libc::sigemptyset(&mut none);
        let flags = POSIX_SPAWN_SETEXEC | libc::POSIX_SPAWN_SETSIGDEF as i32 | libc::POSIX_SPAWN_SETSIGMASK as i32;
        let steps: [(&str, i32); 5] = [
            ("its attributes", libc::posix_spawnattr_init(&mut attr)),
            ("its signals", libc::posix_spawnattr_setsigdefault(&mut attr, &all)),
            ("its signal mask", libc::posix_spawnattr_setsigmask(&mut attr, &none)),
            ("its flags", libc::posix_spawnattr_setflags(&mut attr, flags as _)),
            ("its own privacy settings", disclaim(&mut attr, 1)),
        ];
        if let Some((what, code)) = steps.iter().find(|(_, code)| *code != 0) {
            return anyhow!("{what}: {}", std::io::Error::from_raw_os_error(*code));
        }
        let mut pid = 0;
        let code = libc::posix_spawn(&mut pid, path.as_ptr(), std::ptr::null(), &attr, args.as_ptr(), env.as_ptr());
        anyhow!("{}: {}", program.path.display(), std::io::Error::from_raw_os_error(code))
    }
}

/// What the app's name and root's file say is only known once the app's own
/// settings are loaded, as every other way to start this program does it.
/// Asked here, by root itself, and never taken from the app that started this.
fn root_is_allowed() -> bool {
    crate::common::init_crypto();
    crate::common::load_custom_client();
    own_word().1
}

fn start(name: &str, note: &str, what: &[String]) -> ResultType<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("only root's service starts this");
    }
    if !session_mark::is_name(note) {
        bail!("no name for its note");
    }
    let account = find(name);
    may_run_as(name, account.as_ref(), root_is_allowed()).map_err(|why| anyhow!(why))?;
    let account = account.ok_or_else(|| anyhow!("no account"))?;
    let program = program_of(&account, what)?;
    let disclaim = disclaim().ok_or_else(|| anyhow!("this macOS can't keep the app's privacy settings from it"))?;
    // The one that started this is the app at the login window
    let opener = unsafe { libc::getppid() };
    if opener <= 1 {
        bail!("the app that started this is gone");
    }
    let boot = this_start();
    if boot.is_empty() {
        bail!("this Mac doesn't name its start");
    }
    let session = enter_new_session(account.uid)?;
    let file = folder()?.join(note);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)?
        .write_all(session_mark::note_text(session, opener, &boot).as_bytes())?;
    // The note is there from here on, so root's service ends this session at a
    // sign-in, and the app when its caller goes. What came before is seen here
    if let Err(err) = may_go_on(note, session) {
        forget(&file);
        return Err(err);
    }
    leave_roots_files(&account);
    become_account(&account)?;
    if std::env::set_current_dir(&account.home).is_err() {
        std::env::set_current_dir("/")?;
    }
    Err(become_program(&program, disclaim))
}

fn may_go_on(note: &str, session: i32) -> ResultType<()> {
    // What can't be found again can't be ended
    let own = std::process::id() as i32;
    let unknown = |err| anyhow!("this Mac doesn't say which programs are in a session: {err}");
    if !ThisMac.pids().map_err(unknown)?.contains(&own) || ThisMac.session_of(own).map_err(unknown)? != Some(session) {
        bail!("this session can't be found again");
    }
    if session_mark::is_given_up(note, &files()) {
        bail!("the caller is gone");
    }
    if anybody_has_a_session() {
        bail!(SESSION_OPEN);
    }
    Ok(())
}

/// The file helper's argument, and the helper itself once root's rights are
/// gone. The program of the service runs it.
pub const FILES_ARG: &str = crate::server::file_helper::ARG;

pub fn run_files(args: &[String]) {
    if unsafe { libc::geteuid() } == 0 && !root_is_allowed() {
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
