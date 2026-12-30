//! The message window on a Linux desktop (neodeskapp/neodesk#977): finds
//! the person at the screen and their display (desktop_message.rs has the
//! rules), then runs zenity or kdialog there as that person.
//!
//! The helpers it runs (loginctl, getent, systemctl, the dialog) each get a
//! process group of their own: at a deadline the whole group ends, also a
//! descendant that still holds the output. Their output is read without
//! blocking, against the same deadline, so nothing is left waiting. The
//! dialog inherits no descriptor of the service but stdin, stdout and
//! stderr, which point at /dev/null.
//!
//! Built for the 64-bit targets the client ships (x86_64 and aarch64),
//! whose system calls it makes directly.

use super::actions::{message_body, window_title, Pressed};
use super::desktop_message::{self as dm, Session, Tool};
use super::wire::MessageArgs;
use crate::platform::linux::account::{self, Account};
use nix::libc;
use std::io::Read;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// How long finding the person and their display may take in all: a
/// stalled loginctl, directory service or user manager must not hold the
/// message worker.
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(5);

/// Whether this desktop can show the window: zenity or kdialog is there.
pub fn can_message() -> bool {
    !tools().is_empty()
}

/// The dialog tools of this desktop, in the order they are tried:
/// executable files from the system's program folders, never found
/// through PATH.
fn tools() -> Vec<(Tool, PathBuf)> {
    let dirs: Vec<&Path> = dm::TOOL_DIRS.iter().map(Path::new).collect();
    dm::find_tools(&dirs, is_executable)
}

/// Whether `path` is a file anyone may run (the window runs as the
/// signed-in person, not as the service's account).
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map_or(false, |m| m.is_file() && m.permissions().mode() & 0o001 != 0)
}

/// The first of `paths` that is a file.
pub(super) fn system_program(paths: &[&str]) -> Option<PathBuf> {
    paths.iter().map(PathBuf::from).find(|p| p.is_file())
}

/// Ends every process of the group `group`.
fn end_group(group: u32) {
    if group > 0 {
        unsafe { libc::kill(-(group as libc::pid_t), libc::SIGKILL) };
    }
}

/// Runs `cmd` in a process group of its own and reads its output until
/// `deadline`. None when it didn't end with all its output by then: the
/// whole group is ended, the program reaped and the pipe closed, so no
/// process, thread or descriptor is left behind.
fn output_until(cmd: Command, deadline: Instant) -> Option<Output> {
    output_limited(cmd, deadline, usize::MAX)
}

/// [`output_until`] for a program whose output isn't trusted: one that
/// prints more than `max` bytes is ended the same way.
pub(super) fn output_limited(mut cmd: Command, deadline: Instant, max: usize) -> Option<Output> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
    let mut child = cmd.spawn().ok()?;
    let group = child.id();
    let give_up = |child: &mut std::process::Child| {
        end_group(group);
        let _ = child.kill();
        let _ = child.wait();
        None
    };
    let Some(mut stdout) = child.stdout.take() else {
        return give_up(&mut child);
    };
    let fd = stdout.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return give_up(&mut child);
        }
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut eof = false;
    let mut status = None;
    loop {
        while !eof {
            match stdout.read(&mut buf) {
                Ok(0) => eof = true,
                Ok(n) if n > max - out.len() => return give_up(&mut child),
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return give_up(&mut child),
            }
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(found) => status = found,
                Err(_) => return give_up(&mut child),
            }
        }
        if let (true, Some(status)) = (eof, status) {
            return Some(Output { status, stdout: out, stderr: Vec::new() });
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            // A descendant that still holds the output is in the group
            return give_up(&mut child);
        }
        let wait = left.min(Duration::from_millis(50)).as_millis() as libc::c_int;
        if eof {
            std::thread::sleep(Duration::from_millis(wait as u64));
        } else {
            let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut pfd, 1, wait.max(1)) };
        }
    }
}

/// What logind says: the session the window opens in, every session it
/// described, and whether it failed to describe one it listed.
struct Discovered {
    chosen: Session,
    all: Vec<Session>,
    unresolved: bool,
}

/// The sessions logind knows (loginctl from its system path, with an
/// empty environment, no pager, within `deadline`).
fn discover_sessions(loginctl: &Path, deadline: Instant) -> Option<Discovered> {
    let run = |args: &[&str]| -> Option<String> {
        if Instant::now() >= deadline {
            return None;
        }
        let mut cmd = Command::new(loginctl);
        cmd.arg("--no-pager").args(args).env_clear();
        let out = output_until(cmd, deadline)?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let ids = dm::session_ids(&run(&["list-sessions", "--no-legend"])?);
    let mut all = Vec::new();
    let mut unresolved = false;
    for id in &ids {
        match run(&["show-session", id]) {
            Some(text) => all.push(dm::parse_session(id, &text)),
            None if Instant::now() >= deadline => return None,
            None => unresolved = true,
        }
    }
    let chosen = dm::choose_session(&all)?.clone();
    Some(Discovered { chosen, all, unresolved })
}

/// The environment of the user manager of `uid` (systemctl from its
/// system path, no pager, within `deadline`): as root through
/// `--machine`, as that account through its own runtime folder.
pub(super) fn manager_env(systemctl: &Path, uid: u32, as_root: bool, deadline: Instant) -> Option<dm::ManagerEnv> {
    if Instant::now() >= deadline {
        return None;
    }
    let mut cmd = Command::new(systemctl);
    cmd.args(dm::manager_args(uid, as_root)).env_clear();
    if !as_root {
        let (key, value) = dm::manager_runtime_env(uid);
        cmd.env(key, value);
    }
    let out = output_until(cmd, deadline)?;
    out.status.success().then(|| dm::parse_manager_env(&String::from_utf8_lossy(&out.stdout)))
}

/// The lookup didn't end by its deadline.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TimedOut;

/// The account `uid`, asked for through getent: the directory service that
/// answers for it (LDAP, SSSD) can stall, and a call into the C library
/// from this process would wait for as long. None when nothing knows the
/// account.
pub(crate) fn account_until(uid: u32, deadline: Instant) -> Result<Option<Account>, TimedOut> {
    match system_program(account::GETENT) {
        Some(getent) => account_of(&getent, uid, deadline),
        // No getent: the accounts of this computer itself
        None => Ok(account::find(&std::fs::read_to_string("/etc/passwd").unwrap_or_default(), uid)),
    }
}

fn account_of(getent: &Path, uid: u32, deadline: Instant) -> Result<Option<Account>, TimedOut> {
    if Instant::now() >= deadline {
        return Err(TimedOut);
    }
    let mut cmd = Command::new(getent);
    cmd.args(["passwd", &uid.to_string()]).env_clear();
    match output_until(cmd, deadline) {
        Some(out) => Ok(account::find(&String::from_utf8_lossy(&out.stdout), uid)),
        None => Err(TimedOut),
    }
}

/// The person's runtime folder, when it is a real folder of that account
/// (no symlink, owned by `uid`).
pub(super) fn runtime_dir(uid: u32) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let dir = PathBuf::from(format!("/run/user/{uid}"));
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    (meta.file_type().is_dir() && meta.uid() == uid).then_some(dir)
}

/// Where the window goes and as whom.
struct Desk {
    env: Vec<(&'static str, String)>,
    /// (uid, gid) to run the tool as, when the service runs as root
    as_user: Option<(u32, u32)>,
}

/// Finds the person at the screen and their display within `deadline`;
/// Err is the result to report.
fn find_desk(loginctl: &Path, systemctl: &Path, deadline: Instant) -> Result<Desk, Pressed> {
    let Some(Discovered { chosen: session, all, unresolved }) = discover_sessions(loginctl, deadline) else {
        return Err(Pressed::NoUser);
    };
    let me = nix::unistd::geteuid();
    if !me.is_root() && me.as_raw() != session.uid {
        return Err(Pressed::Failed("Another person is signed in at the screen.".to_owned()));
    }
    let account = match account_until(session.uid, deadline) {
        Ok(Some(account)) => account,
        Ok(None) => return Err(Pressed::Failed(format!("The account of {} was not found.", session.user))),
        Err(TimedOut) => {
            return Err(Pressed::Failed(format!("Looking up the account of {} took too long.", session.user)))
        }
    };
    if account.is_login_screen() {
        // A login screen logind doesn't class as one: nobody is signed in
        return Err(Pressed::NoUser);
    }
    let Some(runtime) = runtime_dir(session.uid) else {
        return Err(Pressed::Failed(format!("The runtime folder of {} is missing or not theirs.", session.user)));
    };
    let Some(manager) = manager_env(systemctl, session.uid, me.is_root(), deadline) else {
        hbb_common::log::info!("response: no message window, the user manager of {} didn't answer", session.user);
        return Err(Pressed::NoUser);
    };
    // A regular file only: root follows no link out of the runtime folder
    let gdm = || {
        let path = dm::gdm_xauthority(session.uid);
        std::fs::symlink_metadata(&path).map_or(false, |m| m.file_type().is_file()).then_some(path)
    };
    match dm::session_env(&session, &all, unresolved, &manager, &account.home, &runtime.to_string_lossy(), gdm) {
        Ok(env) => Ok(Desk { env, as_user: me.is_root().then(|| (session.uid, account.gid)) }),
        Err(why) => {
            hbb_common::log::info!("response: no message window, the session's display is unclear ({why:?})");
            Err(Pressed::NoUser)
        }
    }
}

/// Shows the window with zenity or kdialog in the session of the person
/// signed in at the screen, as that person, with an environment of that
/// session alone, also when the server process runs as root.
pub fn show(args: &MessageArgs, it_name: &str, shown: impl FnOnce()) -> Pressed {
    let tools = tools();
    if tools.is_empty() {
        return Pressed::Failed("Neither zenity nor kdialog is installed.".to_owned());
    }
    let (Some(loginctl), Some(systemctl)) = (system_program(dm::LOGINCTL), system_program(dm::SYSTEMCTL)) else {
        return Pressed::NoUser;
    };
    let desk = match find_desk(&loginctl, &systemctl, Instant::now() + DISCOVERY_DEADLINE) {
        Ok(desk) => desk,
        Err(pressed) => return pressed,
    };
    let title = window_title(it_name);
    let body = message_body(&args.title, &args.text);
    launch_any(&tools, args.wait_seconds, &title, &body, &desk.env, desk.as_user, shown)
}

/// Runs the first tool of `tools` that starts; one that can't be run
/// (no permission, gone) gives way to the next.
fn launch_any(
    tools: &[(Tool, PathBuf)],
    wait_seconds: u64,
    title: &str,
    body: &str,
    env: &[(&'static str, String)],
    as_user: Option<(u32, u32)>,
    shown: impl FnOnce(),
) -> Pressed {
    let mut shown = Some(shown);
    let mut last = Pressed::Failed("Neither zenity nor kdialog is installed.".to_owned());
    for (tool, path) in tools {
        // zenity ends itself at the limit; a few seconds more for it to do so
        let limit = Duration::from_secs(wait_seconds)
            + if *tool == Tool::Zenity { Duration::from_secs(5) } else { Duration::ZERO };
        let tool_args = dm::args(*tool, title, body, wait_seconds);
        match launch(*tool, path, &tool_args, env, as_user, limit, &mut shown) {
            Launched::NotStarted(err) if matches!(err.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound) => {
                last = Pressed::Failed(format!("{} did not start: {err}", tool.program()));
            }
            Launched::NotStarted(err) => return Pressed::Failed(format!("{} did not start: {err}", tool.program())),
            Launched::Ended(pressed) => return pressed,
        }
    }
    last
}

/// What came of starting a tool.
enum Launched {
    NotStarted(std::io::Error),
    Ended(Pressed),
}

/// In the child before exec: marks every descriptor above stderr
/// close-on-exec, so the tool inherits none of the service's (one that
/// another thread opened without the flag, too). Raw system calls only:
/// the child of a fork may run nothing that isn't async-signal-safe.
pub(super) fn close_inherited() -> std::io::Result<()> {
    unsafe {
        if libc::syscall(libc::SYS_close_range, 3 as libc::c_uint, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC) == 0 {
            return Ok(());
        }
        // Before Linux 5.11: every descriptor up to the limit
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::syscall(libc::SYS_prlimit64, 0 as libc::pid_t, libc::RLIMIT_NOFILE, std::ptr::null::<libc::rlimit>(), &mut limit) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let top = limit.rlim_cur.min(1 << 20) as libc::c_int;
        for fd in 3..top {
            let flags = libc::syscall(libc::SYS_fcntl, fd, libc::F_GETFD);
            if flags >= 0 && flags as libc::c_int & libc::FD_CLOEXEC == 0 {
                libc::syscall(libc::SYS_fcntl, fd, libc::F_SETFD, flags as libc::c_int | libc::FD_CLOEXEC);
            }
        }
    }
    Ok(())
}

/// In the child before exec: becomes `uid` and `gid` with no
/// supplementary group, in that order (groups, group, user), each call
/// checked. With the service's privileges setgid and setuid set the real,
/// effective and saved IDs. Raw system calls, as in [`close_inherited`].
pub(super) fn become_user(uid: u32, gid: u32) -> std::io::Result<()> {
    let call = |rc: libc::c_long| if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) };
    unsafe {
        call(libc::syscall(libc::SYS_setgroups, 0 as libc::size_t, std::ptr::null::<libc::gid_t>()))?;
        call(libc::syscall(libc::SYS_setgid, gid as libc::gid_t))?;
        call(libc::syscall(libc::SYS_setuid, uid as libc::uid_t))?;
    }
    Ok(())
}

/// Runs the dialog tool `path` with `tool_args` and only the variables
/// `env`, in a process group of its own, as `as_user` (uid, gid) when
/// given; the tool doesn't start when dropping to that account fails. It
/// waits at most `limit`; a tool still open then is ended with its whole
/// group and reaped. `shown` runs once the tool started.
fn launch(
    tool: Tool,
    path: &Path,
    tool_args: &[String],
    env: &[(&'static str, String)],
    as_user: Option<(u32, u32)>,
    limit: Duration,
    shown: &mut Option<impl FnOnce()>,
) -> Launched {
    use dm::Closed;
    let mut cmd = Command::new(path);
    cmd.args(tool_args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    // Runs in the child before exec; any error ends the child before the
    // tool runs and comes back from spawn
    unsafe {
        cmd.pre_exec(move || {
            close_inherited()?;
            match as_user {
                Some((uid, gid)) => become_user(uid, gid),
                None => Ok(()),
            }
        });
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return Launched::NotStarted(err),
    };
    let group = child.id();
    if let Some(shown) = shown.take() {
        shown();
    }
    let start = Instant::now();
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break dm::closed(tool, status.code(), false),
            Ok(None) if start.elapsed() >= limit => {
                end_group(group);
                let _ = child.kill();
                let _ = child.wait();
                break dm::closed(tool, None, true);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(err) => break Closed::Failed(format!("{}: {err}", tool.program())),
        }
    };
    Launched::Ended(match ended {
        Closed::Ok => Pressed::Ok,
        Closed::TimedOut => Pressed::TimedOut,
        Closed::Failed(why) => Pressed::Failed(why),
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A fake helper in a folder of its own: it writes its arguments, its
    /// environment and its pid, then runs `then`.
    pub(in crate::response) fn fake_tool(name: &str, then: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nd-dialog-{}-{name}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = --nd-settle ] && exit 0\necho $$ > \"$OUT/pid\"\nprintf '%s\\n' \"$@\" > \"$OUT/args\"\nenv > \"$OUT/env\"\n{then}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        settle(&path);
        (dir, path)
    }

    /// A fork in another test's thread can hold a script just written open
    /// for writing a moment longer ("Text file busy"): run it once until
    /// that's over, so the test's own start never meets it.
    fn settle(path: &Path) {
        for _ in 0..200 {
            match Command::new(path).arg("--nd-settle").status() {
                Err(err) if err.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(5)),
                _ => break,
            }
        }
    }

    /// A wrapper that runs `target` with `OUT` and `DELAY` set, for helpers
    /// that run with an empty environment.
    fn wrapper(dir: &Path, name: &str, target: &Path, delay: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let script = format!("#!/bin/sh\nOUT=\"{}\" DELAY={delay} exec \"{}\" \"$@\"\n", dir.display(), target.display());
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        settle(&path);
        path
    }

    /// Whether process `pid` is gone (or a zombie its new parent hasn't
    /// reaped yet), waiting up to two seconds.
    fn gone(pid: &str) -> bool {
        let stat = format!("/proc/{}/stat", pid.trim());
        for _ in 0..100 {
            match std::fs::read_to_string(&stat) {
                Err(_) => return true,
                Ok(s) if s.rsplit_once(')').map_or(false, |(_, rest)| rest.trim_start().starts_with('Z')) => return true,
                Ok(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        false
    }

    fn pressed_name(p: &Pressed) -> &'static str {
        match p {
            Pressed::Ok => "ok",
            Pressed::TimedOut => "timeout",
            Pressed::Failed(_) => "failed",
            Pressed::NoUser => "no user",
        }
    }

    fn ended(launched: Launched) -> Pressed {
        match launched {
            Launched::Ended(p) => p,
            Launched::NotStarted(err) => panic!("did not start: {err}"),
        }
    }

    fn x11_env() -> Vec<(&'static str, String)> {
        let session = dm::parse_session("2", "User=1000\nName=anna\nType=x11\nClass=user\nState=active\n");
        dm::session_env(&session, &[session.clone()], false, &dm::parse_manager_env("DISPLAY=:1\n"), "/home/anna", "/run/user/1000", || None).unwrap()
    }

    /// The real launch path with a fake dialog: only the session's
    /// variables, the title as one argument, OK, the tool's own time
    /// limit, the app's time limit with the tool's whole group ended and
    /// reaped (#977).
    #[test]
    fn the_dialog_runs_with_only_the_session_environment_and_ends_as_it_says() {
        for (code, want) in [("exit 0", "ok"), ("exit 5", "timeout"), ("exit 1", "failed")] {
            let (dir, path) = fake_tool("zenity", code);
            let mut env = x11_env();
            env.push(("OUT", dir.to_string_lossy().into_owned()));
            let args = dm::args(Tool::Zenity, "-platform", "From your IT\n\nHello", 30);
            let mut shown = false;
            let pressed = ended(launch(Tool::Zenity, &path, &args, &env, None, Duration::from_secs(20), &mut Some(|| shown = true)));
            assert!(shown);
            assert_eq!(pressed_name(&pressed), want, "{code}");
            let seen_env = std::fs::read_to_string(dir.join("env")).unwrap();
            // The rest comes from the shell that runs the fake tool
            let given: Vec<&str> = env.iter().map(|(name, _)| *name).chain(["PATH", "PWD", "OLDPWD", "SHLVL", "_"]).collect();
            for line in seen_env.lines() {
                let name = line.split('=').next().unwrap_or_default();
                assert!(given.contains(&name), "{name} is not from the session: {seen_env}");
            }
            assert!(seen_env.lines().any(|l| l == format!("PATH={}", dm::TOOL_PATH)), "{seen_env}");
            assert!(seen_env.lines().any(|l| l == "DISPLAY=:1"), "{seen_env}");
            let seen_args = std::fs::read_to_string(dir.join("args")).unwrap();
            assert!(seen_args.lines().any(|l| l == "--title=-platform"), "{seen_args}");
            let _ = std::fs::remove_dir_all(&dir);
        }
        // kdialog has no time limit of its own: the app ends it, with what
        // it started, and reaps it
        let (dir, path) = fake_tool("kdialog", "sleep 30 &\necho $! > \"$OUT/child\"\nexec sleep 30");
        let env = vec![("PATH", dm::TOOL_PATH.to_owned()), ("OUT", dir.to_string_lossy().into_owned())];
        let started = Instant::now();
        let pressed = ended(launch(Tool::Kdialog, &path, &dm::args(Tool::Kdialog, "T", "x", 1), &env, None, Duration::from_millis(500), &mut Some(|| {})));
        assert!(matches!(pressed, Pressed::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        assert!(!Path::new(&format!("/proc/{}", pid.trim())).exists(), "the tool is ended and reaped");
        let child = std::fs::read_to_string(dir.join("child")).unwrap();
        assert!(gone(&child), "what the tool started is ended too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The dialog reads its text in a UTF-8 locale, so a message with
    /// umlauts or another script shows instead of ending zenity before its
    /// window, and the text reaches it byte for byte (#977).
    #[test]
    fn the_dialog_reads_its_text_in_utf8() {
        // Like zenity in the C locale: no window unless the locale is UTF-8
        let (dir, path) = fake_tool("zenity", "[ \"$(locale charmap)\" = UTF-8 ] || exit 3; exit 0");
        let title = "Von deiner IT (Größe & Co)";
        let text = "Ein Gerät benötigt einen Neustart.\n\nПерезагрузка в 18:00. 再起動します。";
        let session = dm::parse_session("2", "User=1000\nName=anna\nType=x11\nClass=user\nState=active\n");
        for manager in ["DISPLAY=:1\n", "DISPLAY=:1\nLANG=C\n", "DISPLAY=:1\nLANG=C.UTF-8\n"] {
            let mut env = dm::session_env(&session, &[session.clone()], false, &dm::parse_manager_env(manager), "/home/anna", "/run/user/1000", || None).unwrap();
            env.push(("OUT", dir.to_string_lossy().into_owned()));
            let args = dm::args(Tool::Zenity, title, text, 30);
            let pressed = ended(launch(Tool::Zenity, &path, &args, &env, None, Duration::from_secs(20), &mut Some(|| {})));
            assert_eq!(pressed_name(&pressed), "ok", "{manager:?}: {:?}", std::fs::read_to_string(dir.join("env")));
            let seen = std::fs::read(dir.join("args")).unwrap();
            let want: Vec<u8> = args.iter().flat_map(|a| a.bytes().chain(std::iter::once(b'\n'))).collect();
            assert_eq!(seen, want, "{manager:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The dialog inherits no descriptor of the service above stderr, also
    /// one opened without close-on-exec (#977).
    #[test]
    fn the_dialog_inherits_no_descriptor_of_the_service() {
        let (dir, path) = fake_tool("zenity", "ls /proc/$$/fd > \"$OUT/fds\"; exit 0");
        let file = std::fs::File::open(&path).unwrap();
        // High, away from the descriptors the shell itself opens
        let leaked = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 900) };
        assert!(leaked >= 900);
        assert_eq!(unsafe { libc::fcntl(leaked, libc::F_GETFD) } & libc::FD_CLOEXEC, 0, "a descriptor without the flag");
        let env = vec![("PATH", dm::TOOL_PATH.to_owned()), ("OUT", dir.to_string_lossy().into_owned())];
        let pressed = ended(launch(Tool::Zenity, &path, &dm::args(Tool::Zenity, "T", "x", 5), &env, None, Duration::from_secs(20), &mut Some(|| {})));
        unsafe { libc::close(leaked) };
        assert_eq!(pressed_name(&pressed), "ok");
        let fds = std::fs::read_to_string(dir.join("fds")).unwrap();
        let fds: Vec<i32> = fds.split_whitespace().filter_map(|f| f.parse().ok()).collect();
        // 0-2 and the shell's own (its script, a saved stdout)
        assert!(!fds.contains(&leaked), "fd {leaked} inherited: {fds:?}");
        assert!(fds.contains(&0) && fds.contains(&2), "{fds:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tool runs as the person with no other group, or not at all: as
    /// root the groups, the group and the user are set in that order (IDs
    /// above 65535, a supplementary group to clear); when that fails (not
    /// root), the tool never runs and no window shows.
    #[test]
    fn the_dialog_runs_as_the_person_with_their_group_only_or_not_at_all() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path) = fake_tool("zenity", "id -u > \"$OUT/uid\"; id -g > \"$OUT/gid\"; id -G > \"$OUT/groups\"; exit 0");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let env = vec![("PATH", dm::TOOL_PATH.to_owned()), ("OUT", dir.to_string_lossy().into_owned())];
        let args = dm::args(Tool::Zenity, "T", "x", 5);
        let root = nix::unistd::geteuid().is_root();
        let mut before = vec![0 as libc::gid_t; 256];
        if root {
            // A supplementary group for this thread alone (the raw call
            // leaves the other test threads as they are), which the drop
            // has to clear
            let n = unsafe { libc::syscall(libc::SYS_getgroups, before.len() as libc::c_int, before.as_mut_ptr()) };
            before.truncate(n.max(0) as usize);
            let extra: [libc::gid_t; 1] = [4242];
            assert_eq!(unsafe { libc::syscall(libc::SYS_setgroups, 1 as libc::size_t, extra.as_ptr()) }, 0);
        }
        let launched = launch(Tool::Zenity, &path, &args, &env, Some((100_000, 100_001)), Duration::from_secs(20), &mut Some(|| {}));
        if root {
            unsafe { libc::syscall(libc::SYS_setgroups, before.len() as libc::size_t, before.as_ptr()) };
            assert_eq!(pressed_name(&ended(launched)), "ok");
            assert_eq!(std::fs::read_to_string(dir.join("uid")).unwrap().trim(), "100000");
            assert_eq!(std::fs::read_to_string(dir.join("gid")).unwrap().trim(), "100001");
            assert_eq!(std::fs::read_to_string(dir.join("groups")).unwrap().trim(), "100001", "no supplementary group");
        } else {
            assert!(matches!(launched, Launched::NotStarted(_)), "not root: the drop fails and nothing runs");
            assert!(!dir.join("pid").exists(), "the tool never ran");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A zenity that can't be run gives way to kdialog.
    #[test]
    fn a_tool_that_cannot_start_gives_way_to_the_next() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, kdialog) = fake_tool("kdialog", "exit 0");
        let zenity = dir.join("zenity");
        std::fs::write(&zenity, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&zenity, std::fs::Permissions::from_mode(0o644)).unwrap();
        let env = vec![("PATH", dm::TOOL_PATH.to_owned()), ("OUT", dir.to_string_lossy().into_owned())];
        let mut shown = 0;
        let pressed = launch_any(&[(Tool::Zenity, zenity), (Tool::Kdialog, kdialog)], 5, "T", "x", &env, None, || shown += 1);
        assert_eq!(pressed_name(&pressed), "ok");
        assert_eq!(shown, 1);
        assert!(std::fs::read_to_string(dir.join("args")).unwrap().contains("--msgbox="), "kdialog ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The tools are files anyone may run: a zenity only its owner can run
    /// (0700) or none can (0644) doesn't hide kdialog.
    #[test]
    fn only_a_tool_anyone_can_run_counts() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, kdialog) = fake_tool("kdialog", "exit 0 ");
        let zenity = dir.join("zenity");
        std::fs::write(&zenity, "#!/bin/sh\nexit 0\n").unwrap();
        for mode in [0o644, 0o700] {
            std::fs::set_permissions(&zenity, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(dm::find_tools(&[dir.as_path()], is_executable), vec![(Tool::Kdialog, kdialog.clone())], "{mode:o}");
        }
        std::fs::set_permissions(&zenity, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(dm::find_tools(&[dir.as_path()], is_executable), vec![(Tool::Zenity, zenity), (Tool::Kdialog, kdialog)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stalled helper ends at the deadline with its whole group: also a
    /// descendant that still holds the output is gone afterwards, and the
    /// read never outlasts the deadline; a quick one gives its output.
    #[test]
    fn a_stalled_helper_ends_at_its_deadline_with_its_descendants() {
        let (dir, slow) = fake_tool("loginctl", "exec sleep 30");
        let mut cmd = Command::new(&slow);
        cmd.env_clear().env("OUT", &dir);
        let started = Instant::now();
        assert!(output_until(cmd, Instant::now() + Duration::from_millis(300)).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        assert!(!Path::new(&format!("/proc/{}", pid.trim())).exists(), "ended and reaped");
        // The program exits at once, a descendant keeps its output open
        let (dir2, quick) = fake_tool("loginctl", "sleep 30 &\necho $! > \"$OUT/child\"\necho partial");
        let mut cmd = Command::new(&quick);
        cmd.env_clear().env("OUT", &dir2);
        let started = Instant::now();
        assert!(output_until(cmd, Instant::now() + Duration::from_millis(500)).is_none());
        assert!(started.elapsed() < Duration::from_secs(2), "the read is bounded by the deadline: {:?}", started.elapsed());
        let child = std::fs::read_to_string(dir2.join("child")).unwrap();
        assert!(gone(&child), "the descendant holding the output is ended");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo 2 1000 anna seat0"]).env_clear();
        let out = output_until(cmd, Instant::now() + Duration::from_secs(5)).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2 1000 anna seat0");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    const LOGIND: &str = r#"case "$*" in *list-sessions*) printf '2 1000 anna seat0\n3 1000 anna seat0\n4 1000 anna seat0\n';; *show-session\ 3*) sleep "${DELAY:-0}"; exit 1;; *show-session\ 4*) sleep "${DELAY:-0}"; printf 'User=1000\nName=anna\nSeat=seat0\nType=tty\nClass=user\nState=online\n';; *show-session*) sleep "${DELAY:-0}"; printf 'Id=2\nUser=1000\nName=anna\nSeat=seat0\nType=x11\nClass=user\nState=active\nDisplay=:1\n';; esac"#;

    /// The whole lookup has one deadline: three descriptions that each fit
    /// in it but not together end it, as no deadline per call would; the
    /// user manager's call counts too. loginctl and systemctl get
    /// --no-pager; a session loginctl can't describe is noted.
    #[test]
    fn the_lookup_has_one_deadline() {
        let (dir, loginctl) = fake_tool("loginctl", LOGIND);
        // Each description takes 0.4 s, under the 1 s deadline; the three
        // take 1.2 s
        assert!(discover_sessions(&wrapper(&dir, "slow", &loginctl, "0.4"), Instant::now() + Duration::from_secs(1)).is_none());
        // Quick: two described, one (3) not
        let found = discover_sessions(&wrapper(&dir, "quick", &loginctl, "0"), Instant::now() + Duration::from_secs(5)).expect("sessions");
        assert_eq!(found.chosen.display, ":1");
        assert!(found.unresolved, "session 3 wasn't described");
        assert_eq!(std::fs::read_to_string(dir.join("args")).unwrap().lines().next(), Some("--no-pager"));
        // The user manager's call after a lookup that used most of it
        let (mdir, systemctl) = fake_tool("systemctl", "sleep \"${DELAY:-0}\"; printf 'DISPLAY=:0\\nXDG_RUNTIME_DIR=/run/user/1000\\n'");
        let deadline = Instant::now() + Duration::from_secs(4);
        assert!(discover_sessions(&wrapper(&dir, "fast", &loginctl, "0.2"), deadline).is_some());
        assert!(manager_env(&wrapper(&mdir, "slow", &systemctl, "3.9"), 1000, true, deadline).is_none(), "past the one deadline");
        let env = manager_env(&wrapper(&mdir, "quick", &systemctl, "0"), 1000, true, Instant::now() + Duration::from_secs(5)).expect("its values");
        assert_eq!(env.display.as_deref(), Some(":0"));
        let args = std::fs::read_to_string(mdir.join("args")).unwrap();
        assert_eq!(args.lines().collect::<Vec<_>>(), vec!["--user", "--machine=1000@.host", "--no-pager", "show-environment"]);
        // As the account itself: its own manager through its runtime folder
        manager_env(&wrapper(&mdir, "own", &systemctl, "0"), 1000, false, Instant::now() + Duration::from_secs(5)).expect("its values");
        assert_eq!(std::fs::read_to_string(mdir.join("args")).unwrap().lines().collect::<Vec<_>>(), vec!["--user", "--no-pager", "show-environment"]);
        assert!(std::fs::read_to_string(mdir.join("env")).unwrap().lines().any(|l| l == "XDG_RUNTIME_DIR=/run/user/1000"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&mdir);
    }

    /// The account lookup has the same deadline (#1160): a directory
    /// service that stalls ends it, with whatever getent started.
    #[test]
    fn a_stalled_account_lookup_ends_at_the_deadline() {
        let (dir, getent) = fake_tool("getent", "sleep \"${DELAY:-0}\"; echo 'anna:x:1000:1001:Anna:/home/anna:/bin/bash'");
        let started = Instant::now();
        assert_eq!(account_of(&wrapper(&dir, "slow", &getent, "20"), 1000, Instant::now() + Duration::from_millis(400)), Err(TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        let quick = wrapper(&dir, "quick", &getent, "0");
        let anna = account_of(&quick, 1000, Instant::now() + Duration::from_secs(5)).unwrap().expect("the account");
        assert_eq!((anna.name.as_str(), anna.gid, anna.home.as_str()), ("anna", 1001, "/home/anna"));
        assert_eq!(std::fs::read_to_string(dir.join("args")).unwrap().lines().collect::<Vec<_>>(), vec!["passwd", "1000"]);
        // An answer about another account is none
        assert_eq!(account_of(&quick, 1002, Instant::now() + Duration::from_secs(5)), Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only a runtime folder of the person's own counts, never a symlink.
    #[test]
    fn the_runtime_folder_must_be_the_persons_own() {
        let me = nix::unistd::geteuid().as_raw();
        let mine = PathBuf::from(format!("/run/user/{me}"));
        if std::fs::symlink_metadata(&mine).map_or(false, |m| m.is_dir()) {
            assert_eq!(runtime_dir(me), Some(mine));
        }
        // Nobody has uid 4000000000's folder
        assert_eq!(runtime_dir(4_000_000_000), None);
    }
}
