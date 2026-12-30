//! Whether a Linux desktop is locked, asked of its screen locker
//! (neodeskapp/neodesk-client#589). logind's `LockedHint` is only what a
//! locker tells it, and Xfce's and light-locker never do, so the lockers
//! are asked over the session bus.
//!
//! The bus belongs to the signed-in person, so root never talks to it: the
//! service starts its own program with [`PROBE_ARG`] as that person
//! ([`ask`]), and that process asks ([`probe_main`]) and prints one word.
//! Nothing else the bus said leaves it. The answer is the person's own
//! word, like `LockedHint`: it goes into the message to the technician and
//! decides nothing else.

use super::desktop_message as dm;
use super::linux_message as lm;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The argument that makes this program the probe.
pub const PROBE_ARG: &str = "--nd-lock-probe";

/// How long finding a person's account and bus may take.
const DISCOVERY_LIMIT: Duration = Duration::from_secs(5);
/// How long one probe may run before it is ended.
const PROBE_LIMIT: Duration = Duration::from_secs(5);
/// How long the probe waits for one answer on the bus.
const CALL_LIMIT: Duration = Duration::from_secs(1);
/// The pause before the lockers are asked again: one may be just locking.
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// How long all sessions together may take; they are asked side by side.
const ALL_LIMIT: Duration = Duration::from_secs(20);
/// The most a probe may print: one word and its line end.
const TOKEN_MAX: usize = 16;

/// What is known about a session's screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Locked,
    Open,
    Unknown,
}

impl Screen {
    fn token(self) -> &'static str {
        match self {
            Screen::Locked => "locked",
            Screen::Open => "open",
            Screen::Unknown => "unknown",
        }
    }

    /// The word a probe printed. Anything but exactly one of the three is
    /// no answer.
    fn from_token(out: &[u8]) -> Self {
        match out {
            b"locked\n" => Screen::Locked,
            b"open\n" => Screen::Open,
            _ => Screen::Unknown,
        }
    }
}

/// What the lockers' answers mean. Each answer is what `GetActive` said,
/// None when nothing has the name or it didn't answer. `own` are the names
/// only a locker takes; `freedesktop` is org.freedesktop.ScreenSaver, which
/// also services take that only keep the screen awake, so `is_locker` says
/// whether a known locker has it.
///
/// Active from anyone is locked. Not active is open only from a running
/// locker; from anything else it proves nothing.
fn classify(own: &[Option<bool>], freedesktop: Option<bool>, is_locker: bool) -> Screen {
    if own.contains(&Some(true)) || freedesktop == Some(true) {
        Screen::Locked
    } else if own.contains(&Some(false)) || (is_locker && freedesktop == Some(false)) {
        Screen::Open
    } else {
        Screen::Unknown
    }
}

/// A locker's name on the bus, and the objects and interface it answers
/// `GetActive` on.
struct Locker {
    name: &'static str,
    paths: &'static [&'static str],
    interface: &'static str,
}

const FREEDESKTOP: Locker = Locker {
    name: "org.freedesktop.ScreenSaver",
    paths: &["/org/freedesktop/ScreenSaver", "/ScreenSaver"],
    interface: "org.freedesktop.ScreenSaver",
};

const LOCKERS: &[Locker] = &[
    Locker { name: "org.xfce.ScreenSaver", paths: &["/org/xfce/ScreenSaver"], interface: "org.xfce.ScreenSaver" },
    Locker { name: "org.gnome.ScreenSaver", paths: &["/org/gnome/ScreenSaver"], interface: "org.gnome.ScreenSaver" },
    // KDE's has its own name but answers on the freedesktop interface
    Locker { name: "org.kde.screensaver", paths: FREEDESKTOP.paths, interface: FREEDESKTOP.interface },
    Locker { name: "org.cinnamon.ScreenSaver", paths: &["/org/cinnamon/ScreenSaver"], interface: "org.cinnamon.ScreenSaver" },
    Locker { name: "org.mate.ScreenSaver", paths: &["/org/mate/ScreenSaver"], interface: "org.mate.ScreenSaver" },
];

/// The programs that lock the screen and may have the freedesktop name.
const LOCKER_PROGRAMS: &[&str] = &[
    "xfce4-screensaver",
    "gnome-screensaver",
    "cinnamon-screensaver",
    "mate-screensaver",
    "light-locker",
    "xscreensaver",
    "kscreenlocker",
    "kscreenlocker_greet",
];

/// Whether `comm` (/proc/<pid>/comm) is a known locker's. The kernel keeps
/// the first 15 characters of a program's name there.
fn is_locker_program(comm: &str) -> bool {
    let comm = comm.trim_end_matches('\n');
    LOCKER_PROGRAMS.iter().any(|name| comm == &name[..name.len().min(15)])
}

/// The bus itself didn't answer, so nothing it would say is known.
struct NoBus;

/// The questions the probe asks, on the session bus of the environment.
struct Bus(dbus::blocking::Connection);

impl Bus {
    fn daemon(&self) -> dbus::blocking::Proxy<'_, &dbus::blocking::Connection> {
        self.0.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", CALL_LIMIT)
    }

    /// The connection that has `name` now, None when nothing has it. This
    /// question starts no service, and asking that connection by its own
    /// name afterwards doesn't either.
    fn owner(&self, name: &str) -> Result<Option<dbus::strings::BusName<'static>>, NoBus> {
        match self.daemon().method_call("org.freedesktop.DBus", "GetNameOwner", (name,)) {
            Ok((owner,)) => {
                let owner: String = owner;
                // new() checks the name, which From would panic on
                dbus::strings::BusName::new(owner).map(Some).map_err(|_| NoBus)
            }
            Err(err) if err.name() == Some("org.freedesktop.DBus.Error.NameHasNoOwner") => Ok(None),
            Err(_) => Err(NoBus),
        }
    }

    /// Whether the locker at `owner` says the screen is locked.
    fn active(&self, owner: &dbus::strings::BusName<'static>, locker: &Locker) -> Option<bool> {
        locker.paths.iter().find_map(|path| {
            let answer: Result<(bool,), dbus::Error> =
                self.0.with_proxy(owner.clone(), *path, CALL_LIMIT).method_call(locker.interface, "GetActive", ());
            answer.ok().map(|(active,)| active)
        })
    }

    /// Whether the process of `owner` is a known locker.
    fn is_locker(&self, owner: &dbus::strings::BusName<'static>) -> bool {
        let pid: Result<(u32,), dbus::Error> =
            self.daemon().method_call("org.freedesktop.DBus", "GetConnectionUnixProcessID", (&**owner,));
        pid.ok()
            .and_then(|(pid,)| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
            .map_or(false, |comm| is_locker_program(&comm))
    }

    fn screen(&self) -> Result<Screen, NoBus> {
        let mut own = Vec::new();
        for locker in LOCKERS {
            own.push(self.owner(locker.name)?.and_then(|owner| self.active(&owner, locker)));
        }
        let (freedesktop, is_locker) = match self.owner(FREEDESKTOP.name)? {
            Some(owner) => (self.active(&owner, &FREEDESKTOP), self.is_locker(&owner)),
            None => (None, false),
        };
        Ok(classify(&own, freedesktop, is_locker))
    }
}

/// Runs the probe and ends the process when the program was started as
/// one (`--nd-lock-probe` alone); returns otherwise. It runs before
/// anything reads settings, writes a log or opens a window.
pub fn dispatch_probe() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new(PROBE_ARG)) && args.next().is_none() {
        probe_main();
    }
}

/// Asks the lockers on this session's bus and prints `locked`, `open` or
/// `unknown`, never a word of what the bus said.
fn probe_main() -> ! {
    use std::io::Write;
    let screen = dbus::blocking::Connection::new_session()
        .ok()
        .and_then(|conn| Bus(conn).screen().ok())
        .unwrap_or(Screen::Unknown);
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}", screen.token());
    let _ = out.flush();
    std::process::exit(0)
}

/// The probe's environment: the person's bus, their runtime folder and
/// home, and nothing of the service. `dbus` is the address their user
/// manager names; without one it is the account's own bus.
fn probe_env(home: &str, runtime: &str, dbus: Option<String>) -> Vec<(&'static str, String)> {
    vec![
        ("PATH", dm::TOOL_PATH.to_owned()),
        ("HOME", home.to_owned()),
        ("XDG_RUNTIME_DIR", runtime.to_owned()),
        ("DBUS_SESSION_BUS_ADDRESS", dbus.unwrap_or_else(|| format!("unix:path={runtime}/bus"))),
    ]
}

/// Runs the probe `program` once with only the variables `env`, as
/// `as_user` (uid, gid) when given, and reads its word. It doesn't start
/// when dropping to that account fails, and is ended with its whole group
/// after `limit` or when it prints more than a word.
fn run_probe(program: &Path, env: &[(&'static str, String)], as_user: Option<(u32, u32)>, limit: Duration) -> Screen {
    let mut cmd = Command::new(program);
    cmd.arg(PROBE_ARG).env_clear().envs(env.iter().map(|(k, v)| (*k, v.as_str()))).current_dir("/");
    // Runs in the child before exec; any error ends the child before the
    // program runs
    unsafe {
        cmd.pre_exec(move || {
            lm::close_inherited()?;
            match as_user {
                Some((uid, gid)) => lm::become_user(uid, gid),
                None => Ok(()),
            }
        });
    }
    match lm::output_limited(cmd, Instant::now() + limit, TOKEN_MAX) {
        Some(out) if out.status.success() => Screen::from_token(&out.stdout),
        _ => Screen::Unknown,
    }
}

/// Asks twice at most: again after `pause` when the first answer is not
/// known.
fn ask_twice(pause: Duration, mut ask: impl FnMut() -> Screen) -> Screen {
    match ask() {
        Screen::Unknown => {
            std::thread::sleep(pause);
            ask()
        }
        known => known,
    }
}

/// Asks the lockers of the account `uid` (logind's word, never the
/// session's own) as that account.
fn ask(uid: u32) -> Screen {
    let me = nix::unistd::geteuid();
    if !me.is_root() && me.as_raw() != uid {
        return Screen::Unknown;
    }
    let deadline = Instant::now() + DISCOVERY_LIMIT;
    let Ok(Some(account)) = lm::account_until(uid, deadline) else {
        return Screen::Unknown;
    };
    let Some(runtime) = lm::runtime_dir(uid) else {
        return Screen::Unknown;
    };
    let Ok(program) = std::env::current_exe() else {
        return Screen::Unknown;
    };
    let dbus = lm::system_program(dm::SYSTEMCTL)
        .and_then(|systemctl| lm::manager_env(&systemctl, uid, me.is_root(), deadline))
        .and_then(|manager| manager.dbus);
    let env = probe_env(&account.home, &runtime.to_string_lossy(), dbus);
    let as_user = me.is_root().then_some((uid, account.gid));
    ask_twice(ASK_AGAIN, || run_probe(&program, &env, as_user, PROBE_LIMIT))
}

/// What the lockers say about the screens of the sessions whose accounts
/// are `uids`, in that order. `all` are the accounts of every session that
/// was locked: one with several sessions shares a bus between them, and an
/// answer there doesn't say which session it is about, so it isn't asked.
pub fn screens(uids: &[u32], all: &[u32]) -> Vec<Screen> {
    screens_with(uids, all, ALL_LIMIT, ask)
}

/// [`screens`] with `ask` for each account. Every one is asked on a thread
/// of its own that isn't waited for past `limit`, so a person who holds up
/// their own probe holds up nobody else's lock.
fn screens_with(uids: &[u32], all: &[u32], limit: Duration, ask: fn(u32) -> Screen) -> Vec<Screen> {
    let deadline = Instant::now() + limit;
    let mut screens = vec![Screen::Unknown; uids.len()];
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, &uid) in uids.iter().enumerate() {
        if all.iter().filter(|u| **u == uid).count() > 1 {
            continue;
        }
        let tx = tx.clone();
        let _ = std::thread::Builder::new().name("response-lock-probe".to_owned()).spawn(move || {
            let _ = tx.send((i, ask(uid)));
        });
    }
    drop(tx);
    while let Ok((i, screen)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        screens[i] = screen;
    }
    screens
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const NOBODY: [Option<bool>; 5] = [None; 5];

    /// `own` with one locker's answer.
    fn only(name: &str, active: bool) -> Vec<Option<bool>> {
        assert!(LOCKERS.iter().any(|l| l.name == name));
        LOCKERS.iter().map(|l| (l.name == name).then_some(active)).collect()
    }

    #[test]
    fn a_locker_that_says_active_means_locked() {
        for locker in LOCKERS {
            assert_eq!(classify(&only(locker.name, true), None, false), Screen::Locked, "{}", locker.name);
        }
        assert_eq!(classify(&NOBODY, Some(true), true), Screen::Locked);
        // From any name, also one no known locker has
        assert_eq!(classify(&NOBODY, Some(true), false), Screen::Locked);
        // light-locker locked beside an xfce4-screensaver that didn't, and
        // the other way round
        assert_eq!(classify(&only("org.xfce.ScreenSaver", false), Some(true), true), Screen::Locked);
        assert_eq!(classify(&only("org.xfce.ScreenSaver", true), Some(false), true), Screen::Locked);
    }

    #[test]
    fn only_a_running_locker_can_say_the_screen_is_open() {
        for locker in LOCKERS {
            assert_eq!(classify(&only(locker.name, false), None, false), Screen::Open, "{}", locker.name);
        }
        assert_eq!(classify(&NOBODY, Some(false), true), Screen::Open);
        // A service that only keeps the screen awake proves nothing
        assert_eq!(classify(&NOBODY, Some(false), false), Screen::Unknown);
        // Nothing there, or a locker that gave no answer
        assert_eq!(classify(&NOBODY, None, false), Screen::Unknown);
        assert_eq!(classify(&NOBODY, None, true), Screen::Unknown);
    }

    /// The kernel cuts the name after 15 characters.
    #[test]
    fn a_locker_is_known_by_the_name_the_kernel_keeps() {
        for comm in ["xfce4-screensav\n", "gnome-screensav\n", "cinnamon-screen\n", "mate-screensave\n", "light-locker\n", "xscreensaver\n", "kscreenlocker_g\n"] {
            assert!(is_locker_program(comm), "{comm:?}");
        }
        // xscreensaver's helper that only keeps the screen awake, a browser
        for comm in ["xscreensaver-sy\n", "firefox\n", "light-locker-co\n", "\n", ""] {
            assert!(!is_locker_program(comm), "{comm:?}");
        }
    }

    #[test]
    fn only_the_exact_word_counts() {
        for screen in [Screen::Locked, Screen::Open, Screen::Unknown] {
            assert_eq!(Screen::from_token(format!("{}\n", screen.token()).as_bytes()), screen);
        }
        for out in ["", "locked", "locked\nopen\n", "locked \n", "LOCKED\n", "\nlocked\n"] {
            assert_eq!(Screen::from_token(out.as_bytes()), Screen::Unknown, "{out:?}");
        }
    }

    #[test]
    fn a_locker_is_asked_again_only_when_the_first_answer_is_not_known() {
        for (answers, want, asked) in [
            (vec![Screen::Unknown, Screen::Locked], Screen::Locked, 2),
            (vec![Screen::Unknown, Screen::Unknown, Screen::Locked], Screen::Unknown, 2),
            (vec![Screen::Open, Screen::Locked], Screen::Open, 1),
        ] {
            let mut n = 0;
            let got = ask_twice(Duration::ZERO, || {
                n += 1;
                answers[n - 1]
            });
            assert_eq!((got, n), (want, asked));
        }
    }

    /// Two sessions of one account share the bus: a lock one of them
    /// reports never counts for the other. A person whose probe hangs
    /// doesn't hold up the rest.
    #[test]
    fn each_account_answers_for_its_one_session() {
        fn ask(uid: u32) -> Screen {
            match uid {
                1001 => Screen::Open,
                1002 => {
                    std::thread::sleep(Duration::from_secs(60));
                    Screen::Locked
                }
                _ => Screen::Locked,
            }
        }
        let limit = Duration::from_secs(2);
        let got = screens_with(&[1000, 1001, 1002, 1003], &[1003, 1000, 1001, 1002, 1003], limit, ask);
        assert_eq!(got, vec![Screen::Locked, Screen::Open, Screen::Unknown, Screen::Unknown]);
    }

    /// A stand-in for the program, run through the real launch.
    fn fake_program(then: &str) -> (PathBuf, PathBuf) {
        lm::tests::fake_tool("probe", then)
    }

    #[test]
    fn the_probe_gets_only_the_sessions_environment_and_one_word_is_read() {
        for (then, want) in [
            ("echo locked", Screen::Locked),
            ("echo open", Screen::Open),
            ("echo unknown", Screen::Unknown),
            ("echo locked; exit 1", Screen::Unknown),
            ("echo locked; echo more", Screen::Unknown),
            // Without end: ended at the limit of what it may print
            ("exec yes locked", Screen::Unknown),
        ] {
            let (dir, program) = fake_program(then);
            let mut env = probe_env("/home/anna", "/run/user/1000", None);
            env.push(("OUT", dir.to_string_lossy().into_owned()));
            let started = Instant::now();
            assert_eq!(run_probe(&program, &env, None, Duration::from_secs(20)), want, "{then}");
            assert!(started.elapsed() < Duration::from_secs(20), "{then}");
            let seen = std::fs::read_to_string(dir.join("env")).unwrap();
            assert!(seen.lines().any(|l| l == "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus"), "{seen}");
            // The rest comes from the shell that runs the stand-in
            let given: Vec<&str> = env.iter().map(|(name, _)| *name).chain(["PWD", "OLDPWD", "SHLVL", "_"]).collect();
            for line in seen.lines() {
                assert!(given.contains(&line.split('=').next().unwrap_or_default()), "{line} is not from the session");
            }
            assert_eq!(std::fs::read_to_string(dir.join("args")).unwrap(), format!("{PROBE_ARG}\n"));
            let _ = std::fs::remove_dir_all(&dir);
        }
        let named = probe_env("/home/anna", "/run/user/1000", Some("unix:path=/tmp/own".to_owned()));
        assert!(named.contains(&("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/own".to_owned())));
    }

    #[test]
    fn a_probe_that_hangs_is_ended_and_not_known() {
        let (dir, program) = fake_program("echo locked; exec sleep 30");
        let env = vec![("PATH", dm::TOOL_PATH.to_owned()), ("OUT", dir.to_string_lossy().into_owned())];
        let started = Instant::now();
        assert_eq!(run_probe(&program, &env, None, Duration::from_millis(500)), Screen::Unknown);
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// As root the probe has the person's user and group and no other
    /// group; when it can't drop to them (not root) it never runs.
    #[test]
    fn the_probe_runs_as_the_person_or_not_at_all() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, program) = fake_program("id -u > \"$OUT/ids\"; id -G >> \"$OUT/ids\"; echo locked");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let env = vec![("PATH", dm::TOOL_PATH.to_owned()), ("OUT", dir.to_string_lossy().into_owned())];
        let got = run_probe(&program, &env, Some((100_000, 100_001)), Duration::from_secs(20));
        if nix::unistd::geteuid().is_root() {
            assert_eq!(got, Screen::Locked);
            assert_eq!(std::fs::read_to_string(dir.join("ids")).unwrap(), "100000\n100001\n");
        } else {
            assert_eq!(got, Screen::Unknown);
            assert!(!dir.join("pid").exists(), "the probe never ran");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
