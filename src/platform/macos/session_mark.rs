//! Sessions a managed Mac opens while nobody is signed in (signed_out.rs)
//! run as another account, and everything they started ends with them. macOS
//! has no container for that, so each session gets an audit session of its
//! own: every program inherits its number, and only root can change it. Some
//! programs of macOS that run as root do change it for what they start. So the
//! end also covers what descends from the session's programs, and what else its
//! account started since. What runs as another account and detached itself
//! goes on, and so does what the account scheduled, at its next time.
//!
//! A session notes its number, its account and its start in a folder that only
//! root can open, before it gives root's rights up. So root's service can end
//! it too when the app at the login window is gone already.
//!
//! Std only, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/session_mark.rs`.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Emptied when the Mac starts, as the numbers are. A note says which start it
/// is from, so one that is left all the same ends nothing.
pub const FOLDER: &str = "/private/var/run/neodesk-signed-out";
/// In front of the name of a session that its app gave up: the step that would
/// open it sees that and doesn't.
const GIVEN_UP: &str = "over-";
/// In front of the name of a session that ended while another one of its
/// account was open. What else the account started since can belong to either,
/// so it ends with the last one.
const REST: &str = "rest-";

/// What a session noted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Noted {
    pub file: PathBuf,
    /// Its audit session
    pub session: i32,
    /// The process that opened it
    pub opener: i32,
    /// The user ID it runs as
    pub account: u32,
    /// When it began ([`Program::began`])
    pub since: u64,
}

impl Noted {
    fn name(&self) -> &str {
        self.file.file_name().and_then(|name| name.to_str()).unwrap_or("")
    }

    fn is_rest(&self) -> bool {
        self.name().starts_with(REST)
    }
}

/// What the kernel says about a program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    /// Its audit session
    pub session: i32,
    pub parent: i32,
    /// Its audit session is a login from another address, over SSH
    pub remote: bool,
    /// Root's own SSH service, by its name. What it started is a login too,
    /// also before that has its audit session
    pub sshd: bool,
    /// The account that started it, its real user ID. A program of the system
    /// that works for an account for a while keeps its own
    pub account: u32,
    /// When it began, by the kernel's clock that nobody sets and that only
    /// goes forward. None when that can't be read
    pub began: Option<u64>,
}

/// Who has a session at the screen, the login window's own included.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Screen {
    /// The audit sessions
    pub sessions: Vec<i32>,
    /// The user IDs
    pub accounts: Vec<u32>,
}

/// The programs of this Mac, as the end of a session sees them.
pub trait Programs {
    /// Every program that runs. Err when they can't be read: nothing may
    /// count as ended then
    fn pids(&self) -> std::io::Result<Vec<i32>>;
    /// None when it just ended
    fn about(&self, pid: i32) -> std::io::Result<Option<Program>>;
    /// None when that can't be told
    fn at_screen(&self) -> Option<Screen>;
    /// The clock of [`Program::began`]
    fn now(&self) -> u64;
    /// A stopped program starts no other one
    fn stop(&self, pid: i32);
    fn kill(&self, pid: i32);
    /// How long [`end`] goes on before it gives up for now
    fn patience(&self) -> Duration {
        Duration::from_secs(10)
    }
}

/// How long what is known about the screen counts while a session ends.
const SCREEN_AGE: Duration = Duration::from_millis(100);

/// Ends the session of `note`: everything in its audit session and what
/// descends from that. With `the_last` of its account it ends what else the
/// account started since the session began, too, but nothing of a session at
/// the screen or an independent SSH login, which may use the same account. Never that for
/// root, as whom macOS itself runs.
///
/// Ok once nothing of it runs any more. A program can start another one
/// meanwhile, or do that all the time and end itself, to be gone when its turn
/// comes. So each is stopped the moment it is found, all are looked through
/// until no new one appears, and only then they are killed. One that ended
/// between the list and the question may have left another one that isn't on
/// the list: that look says nothing, and the next one follows at once.
pub fn end(programs: &impl Programs, note: &Noted, the_last: bool, pause: impl Fn()) -> Result<(), String> {
    if note.session <= 0 {
        // Root's own programs from the start of the Mac are in none
        return Err(format!("{} is no session of ours", note.session));
    }
    if programs.about(own()).map_err(cannot_tell)?.map(|own| own.session) == Some(note.session) {
        return Err("this program is in it itself".to_owned());
    }
    let whole_account = the_last && note.account != 0;
    let (began, first) = (Instant::now(), programs.now());
    let (mut screen, mut asked) = (None, None::<Instant>);
    let (mut stopped, mut ended) = (BTreeSet::new(), BTreeSet::new());
    let mut ssh_sessions = BTreeSet::new();
    while began.elapsed() < programs.patience() {
        if whole_account && asked.map_or(true, |at| at.elapsed() >= SCREEN_AGE) {
            screen = programs.at_screen();
            asked = Some(Instant::now());
        }
        let (mut there, mut gone, mut new) = (BTreeSet::new(), BTreeSet::new(), false);
        let mut others = Vec::new();
        let mut found = |pid: i32, there: &mut BTreeSet<i32>| {
            there.insert(pid);
            if !stopped.contains(&pid) {
                programs.stop(pid);
                new = true;
            }
        };
        look(programs, |pid, about| match about {
            Some(program) => {
                if program.session == note.session {
                    found(pid, &mut there);
                } else {
                    others.push((pid, program));
                }
            }
            None => {
                gone.insert(pid);
            }
        })?;
        // An SSH login may have begun since this session opened. See its
        // whole tree before stopping anything by account, in either PID order.
        // Only a remote address speaks for the whole audit session. A name
        // speaks for what descends from the program.
        if let Some(screen) = &screen {
            let mut ssh = BTreeSet::new();
            ssh_sessions.extend(others.iter().filter(|(_, program)| program.remote && program.session > 0).map(|(_, program)| program.session));
            loop {
                let before = ssh.len();
                for (pid, program) in &others {
                    if program.remote || program.sshd || ssh.contains(&program.parent) || ssh_sessions.contains(&program.session) {
                        ssh.insert(*pid);
                    }
                }
                if ssh.len() == before {
                    break;
                }
            }
            others.retain(|(pid, program)| {
                if !ssh.contains(pid) && is_accounts(program, note, screen, first) {
                    found(*pid, &mut there);
                    false
                } else {
                    true
                }
            });
        }
        // A stopped program keeps its children, so a look finds one generation
        // after the other
        while let Some(at) = others.iter().position(|(_, program)| there.contains(&program.parent)) {
            found(others.swap_remove(at).0, &mut there);
        }
        // One that had ended at the last look too starts nothing: it stays on
        // the list until its parent asks for it
        new |= gone.iter().any(|pid| !ended.contains(pid));
        if there.is_empty() && !new {
            if whole_account && screen.is_none() {
                return Err("the sessions at the screen can't be told".to_owned());
            }
            return Ok(());
        }
        // A number is given out again: only those that are there count
        (stopped, ended) = (there, gone);
        if !new {
            stopped.iter().for_each(|pid| programs.kill(*pid));
            stopped.clear();
            pause();
        }
    }
    Err(format!("some programs of the session {} go on", note.session))
}

/// Whether the account of `note` started the program since that session
/// began. What belongs to the screen isn't meant. While the account itself is
/// there, only what ran before the end did (`first`): launchd starts new
/// helpers for the person then.
fn is_accounts(program: &Program, note: &Noted, screen: &Screen, first: u64) -> bool {
    let Some(began) = program.began else { return false };
    program.account == note.account
        && began > note.since
        && !screen.sessions.contains(&program.session)
        && (began <= first || !screen.accounts.contains(&note.account))
}

fn cannot_tell(err: std::io::Error) -> String {
    format!("the programs can't be told apart: {err}")
}

/// Asks about every program. One that can't be asked fails the look.
fn look(programs: &impl Programs, mut each: impl FnMut(i32, Option<Program>)) -> Result<(), String> {
    for pid in programs.pids().map_err(cannot_tell)?.into_iter().filter(|pid| *pid > 1) {
        each(pid, programs.about(pid).map_err(cannot_tell)?);
    }
    Ok(())
}

/// Whether [`end`] could end the session `session` that this program is in:
/// the same look over all programs works, and finds this one. To be asked
/// before the session opens.
pub fn can_be_ended(programs: &impl Programs, session: i32) -> Result<(), String> {
    let mut found = false;
    look(programs, |pid, about| found |= pid == own() && about.map(|own| own.session) == Some(session))?;
    if session <= 0 || !found {
        return Err("this session can't be found again".to_owned());
    }
    Ok(())
}

fn own() -> i32 {
    std::process::id() as i32
}

/// Ends the noted sessions that are over: all of them once somebody is signed
/// in, and otherwise those whose app doesn't run any more or gave them up
/// (`mark`). A note goes only when its session ended, so it is tried again.
/// While another session of the account is open, `set_aside` keeps the note for
/// what else the account started. Returns what went wrong.
pub fn end_those_over(
    programs: &impl Programs,
    notes: Vec<Noted>,
    somebody_signed_in: bool,
    mark: Option<&str>,
    pause: impl Fn(),
    forget: impl Fn(&Path),
    set_aside: impl Fn(&Path),
) -> Vec<String> {
    if notes.is_empty() {
        return Vec::new();
    }
    let running = match programs.pids() {
        Ok(running) => running,
        Err(err) => return vec![format!("the programs can't be listed: {err}")],
    };
    let (over, open): (Vec<Noted>, Vec<Noted>) = notes.into_iter().partition(|note| {
        let given_up = mark.map_or(false, |mark| !mark.is_empty() && note.name().starts_with(mark));
        somebody_signed_in || note.is_rest() || given_up || !running.contains(&note.opener)
    });
    let mut wrong = Vec::new();
    for note in over {
        let the_last = open.iter().all(|other| other.account != note.account);
        if note.is_rest() && !the_last {
            continue;
        }
        match end(programs, &note, the_last, &pause) {
            Ok(()) if the_last || note.account == 0 => forget(&note.file),
            Ok(()) => set_aside(&note.file),
            Err(why) => wrong.push(why),
        }
    }
    wrong
}

/// The text of a note. `start` names this start of the Mac.
pub fn note_text(session: i32, opener: i32, account: u32, since: u64, start: &str) -> String {
    format!("{session} {opener} {account} {since} {start}\n")
}

/// What a note says to this start of the Mac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    Counts(Noted),
    /// From an earlier start: its number may be somebody else's by now. It goes
    /// and ends nothing
    Stale,
    /// No note of ours
    Unknown,
}

pub fn read_note(file: &Path, text: &str, start: &str) -> Note {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [session, opener, account, since, from] = words.as_slice() else { return Note::Unknown };
    let (Ok(session), Ok(opener), Ok(account), Ok(since)) = (session.parse(), opener.parse(), account.parse(), since.parse())
    else {
        return Note::Unknown;
    };
    if session <= 0 || opener <= 1 || since == 0 || start.is_empty() {
        return Note::Unknown;
    }
    if *from != start {
        return Note::Stale;
    }
    Note::Counts(Noted { file: file.to_owned(), session, opener, account, since })
}

/// A session's name for its note: letters and digits, so it is no path.
pub fn is_name(name: &str) -> bool {
    (8..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The file that says that the sessions with this mark are given up.
pub fn given_up_file(mark: &str) -> String {
    format!("{GIVEN_UP}{mark}")
}

/// Whether one of the files in the folder gives up the session `name`.
pub fn is_given_up(name: &str, files: &[String]) -> bool {
    files.iter().any(|file| file.strip_prefix(GIVEN_UP).map_or(false, |mark| !mark.is_empty() && name.starts_with(mark)))
}

/// The name of a note that is set aside, None when it is already.
pub fn set_aside_file(name: &str) -> Option<String> {
    is_name(name).then(|| format!("{REST}{name}"))
}

/// Whether a file in the folder is a note, and not that a session is given up.
pub fn is_note(file: &str) -> bool {
    is_name(file.strip_prefix(REST).unwrap_or(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct One {
        pid: i32,
        session: i32,
        parent: i32,
        account: u32,
        began: Option<u64>,
        stopped: bool,
        remote: bool,
        sshd: bool,
    }

    /// The account of the sessions, and when they began.
    const OPS: u32 = 502;
    const SINCE: u64 = 1000;

    /// A program of the system's, from before the session.
    fn one(pid: i32, session: i32) -> One {
        One { pid, session, parent: 1, account: 0, began: Some(1), stopped: false, remote: false, sshd: false }
    }

    /// A Mac on which programs start others while their session is ended.
    #[derive(Default)]
    struct Mac {
        running: RefCell<Vec<One>>,
        /// How many programs a stopped or killed one still left behind
        restless: RefCell<i32>,
        /// How often a program that starts itself anew all the time is gone
        /// when its turn comes
        slips: RefCell<i32>,
        /// The same, but between the list and the question for its session
        hides: RefCell<i32>,
        /// Ended, and its parent didn't ask for it yet: stays on the list
        dead: Option<i32>,
        hurried: bool,
        /// Its session can't be read
        odd: Option<i32>,
        blind: bool,
        screen: RefCell<Option<Screen>>,
    }

    impl Mac {
        fn new(running: &[(i32, i32)]) -> Self {
            Self::of(running.iter().map(|&(pid, session)| one(pid, session)).collect())
        }

        fn of(running: Vec<One>) -> Self {
            Self { running: RefCell::new(running), screen: RefCell::new(Some(Screen::default())), ..Default::default() }
        }

        fn alive(&self) -> Vec<i32> {
            self.running.borrow().iter().map(|one| one.pid).collect()
        }
    }

    impl Programs for Mac {
        fn pids(&self) -> std::io::Result<Vec<i32>> {
            if self.blind {
                return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
            }
            Ok(self.alive().into_iter().chain(self.dead).collect())
        }

        fn about(&self, pid: i32) -> std::io::Result<Option<Program>> {
            if self.odd == Some(pid) {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            let mut running = self.running.borrow_mut();
            let next = running.iter().map(|one| one.pid).max().unwrap() + 1;
            let Some(one) = running.iter_mut().find(|one| one.pid == pid) else { return Ok(None) };
            let mut hides = self.hides.borrow_mut();
            if *hides > 0 && one.session == 100_010 && !one.stopped {
                *hides -= 1;
                one.pid = next;
                return Ok(None);
            }
            Ok(Some(Program { session: one.session, parent: one.parent, account: one.account, began: one.began, remote: one.remote, sshd: one.sshd }))
        }

        fn at_screen(&self) -> Option<Screen> {
            self.screen.borrow().clone()
        }

        fn now(&self) -> u64 {
            5000
        }

        fn stop(&self, pid: i32) {
            let mut running = self.running.borrow_mut();
            let Some(at) = running.iter().position(|one| one.pid == pid) else { return };
            let next = running.iter().map(|one| one.pid).max().unwrap() + 1;
            let mut slips = self.slips.borrow_mut();
            if *slips > 0 {
                // It started itself anew and ended, just before the signal
                *slips -= 1;
                running[at].pid = next;
                return;
            }
            let mut restless = self.restless.borrow_mut();
            if *restless > 0 {
                *restless -= 1;
                let child = One { pid: next, ..running[at] };
                running.push(child);
            }
            running[at].stopped = true;
        }

        fn kill(&self, pid: i32) {
            let mut running = self.running.borrow_mut();
            // One that still runs could start another one here
            assert!(running.iter().all(|one| one.pid != pid || one.stopped), "{pid} was killed while it ran");
            running.retain(|one| one.pid != pid);
        }

        fn patience(&self) -> Duration {
            Duration::from_millis(if self.hurried { 50 } else { 10_000 })
        }
    }

    fn note(name: &str, session: i32, opener: i32) -> Noted {
        Noted { file: name.into(), session, opener, account: OPS, since: SINCE }
    }

    /// The end of the session 100010 alone.
    fn end_it(mac: &Mac) -> Result<(), String> {
        end(mac, &note("a", 100_010, 90), true, || ())
    }

    fn end_over(mac: &Mac, notes: Vec<Noted>, signed_in: bool, forget: impl Fn(&Path)) -> Vec<String> {
        end_those_over(mac, notes, signed_in, None, || (), forget, |file| panic!("{file:?} set aside"))
    }

    /// Somebody signs in: every program of the session ends, those it left in
    /// the background and those that start while it ends too. Nothing else
    /// does.
    #[test]
    fn a_session_ends_with_everything_it_started_when_somebody_signs_in() {
        let mac = Mac::new(&[(1, 0), (90, 0), (400, 100_010), (401, 100_010), (402, 100_010), (500, 100_020)]);
        *mac.restless.borrow_mut() = 5;
        let forgotten = RefCell::new(Vec::new());
        let forget = |file: &Path| forgotten.borrow_mut().push(file.to_owned());
        let notes = || vec![note("a", 100_010, 90)];

        // Nobody signed in, and its app runs: it goes on
        assert!(end_over(&mac, notes(), false, forget).is_empty());
        assert_eq!(mac.alive().len(), 6);

        assert!(end_over(&mac, notes(), true, forget).is_empty());
        assert_eq!(mac.alive(), [1, 90, 500]);
        assert_eq!(forgotten.borrow().as_slice(), [PathBuf::from("a")]);
    }

    /// A program that forks and ends itself all the time has another number
    /// whenever its turn comes. It is looked for again at once, many times.
    #[test]
    fn a_program_that_starts_itself_anew_does_not_outrun_the_end() {
        let mac = Mac::new(&[(1, 0), (400, 100_010), (500, 100_020)]);
        *mac.slips.borrow_mut() = 900;
        let pauses = RefCell::new(0);
        assert_eq!(end(&mac, &note("a", 100_010, 90), true, || *pauses.borrow_mut() += 1), Ok(()));
        assert_eq!(mac.alive(), [1, 500]);
        assert_eq!(*pauses.borrow(), 1, "no pause before all of them stand still");
    }

    /// It ended after the list was made, so the one it started isn't on it.
    /// That look must not count as "nothing runs any more". One that ended long
    /// ago and is still listed holds nothing up.
    #[test]
    fn a_program_that_just_ended_does_not_hide_the_one_it_started() {
        let mac = Mac { dead: Some(600), ..Mac::new(&[(1, 0), (400, 100_010), (500, 100_020)]) };
        *mac.hides.borrow_mut() = 50;
        assert_eq!(end_it(&mac), Ok(()));
        assert_eq!(mac.alive(), [1, 500]);
    }

    /// What the account started in other ways has other numbers. All of that
    /// ends, and nothing else does.
    #[test]
    fn what_the_account_started_since_ends_too() {
        let ops = |pid, session, parent, began| One { parent, account: OPS, began, ..one(pid, session) };
        let mac = Mac::of(vec![
            one(1, 0),
            ops(400, 100_010, 90, Some(1000)),
            // Another account's shell inside the session, and its program
            One { account: 503, ..ops(410, 100_064, 400, Some(1100)) },
            One { account: 503, ..ops(411, 100_064, 410, Some(1101)) },
            // Detached, or started by a service of the system
            ops(420, 100_065, 1, Some(1200)),
            // The account's from before, and one that doesn't say when it began
            ops(430, 100_000, 1, Some(900)),
            ops(431, 100_000, 1, None),
            // Another account's, and the system's that works for this one
            One { account: 503, ..ops(440, 100_070, 1, Some(1300)) },
            One { account: 0, ..ops(441, 100_000, 1, Some(1300)) },
        ]);
        assert_eq!(end_it(&mac), Ok(()));
        assert_eq!(mac.alive(), [1, 430, 431, 440, 441]);
    }

    #[test]
    fn closing_a_session_leaves_an_independent_ssh_login_and_its_jobs_running() {
        for login in [SINCE - 1, SINCE + 1] {
            let ops = |pid, session, parent| One { account: OPS, parent, began: Some(2000), ..one(pid, session) };
            let mac = Mac::of(vec![
                one(1, 0),
                ops(400, 100_010, 90),
                ops(401, 100_011, 400), // our own child with another session
                ops(500, 100_030, 501), // an SSH job in another session
                ops(502, 100_020, 1),   // detached from the SSH shell
                One { began: Some(login), remote: true, ..ops(501, 100_020, 600) },
                ops(503, 100_040, 600), // a login that has no address yet
                One { sshd: true, ..one(600, 0) },
                // The name alone doesn't speak for others in its session
                One { sshd: true, ..one(700, 100_050) },
                ops(701, 100_050, 1),
            ]);
            assert_eq!(end_it(&mac), Ok(()));
            assert_eq!(mac.alive(), [1, 500, 502, 501, 503, 600, 700]);
        }
    }

    /// macOS itself runs as root: of a session as root only what has its
    /// number, or descends from it, ends.
    #[test]
    fn a_session_as_root_ends_nothing_of_the_systems() {
        let mac = Mac::of(vec![
            one(1, 0),
            One { began: Some(1000), ..one(400, 100_010) },
            One { began: Some(1100), parent: 400, ..one(410, 100_064) },
            // Started since then, as root is
            One { began: Some(1200), ..one(500, 100_000) },
        ]);
        let root = Noted { account: 0, ..note("a", 100_010, 90) };
        // Even without knowing who is at the screen
        *mac.screen.borrow_mut() = None;
        let forgotten = RefCell::new(0);
        assert!(end_over(&mac, vec![root], true, |_| *forgotten.borrow_mut() += 1).is_empty());
        assert_eq!((mac.alive(), *forgotten.borrow()), (vec![1, 500], 1));
    }

    /// The one who signs in may use the account of the session.
    #[test]
    fn nothing_of_the_screen_ends() {
        let ops = |pid, session, began| One { account: OPS, began: Some(began), ..one(pid, session) };
        let running = || Mac::of(vec![one(1, 0), ops(400, 100_010, 1000), ops(420, 100_065, 1200), ops(600, 100_002, 4000), ops(601, 100_071, 6000)]);
        let mac = running();
        *mac.screen.borrow_mut() = Some(Screen { sessions: vec![100_002], accounts: vec![OPS] });
        assert_eq!(end_it(&mac), Ok(()));
        // 601 began after the end did, as launchd's helpers for the person
        assert_eq!(mac.alive(), [1, 600, 601]);

        // Somebody else at the screen
        let mac = running();
        *mac.screen.borrow_mut() = Some(Screen { sessions: vec![100_002], accounts: vec![501] });
        assert_eq!(end_it(&mac), Ok(()));
        assert_eq!(mac.alive(), [1, 600]);

        // It can't be told: the session itself ends, and it is tried again
        let mac = running();
        *mac.screen.borrow_mut() = None;
        assert!(end_it(&mac).is_err());
        assert_eq!(mac.alive(), [1, 420, 600, 601]);
    }

    /// A terminal and the files are two sessions of one account. What can
    /// belong to either ends with the last one.
    #[test]
    fn a_session_leaves_the_accounts_other_one_alone() {
        let ops = |pid, session, began| One { account: OPS, began: Some(began), ..one(pid, session) };
        let mac = Mac::of(vec![one(1, 0), one(90, 0), ops(400, 100_010, 1000), ops(420, 100_065, 1200), ops(500, 100_020, 1500)]);
        let folder = RefCell::new(vec![note("aaaaaaaa0", 100_010, 90), Noted { since: 1500, ..note("bbbbbbbb0", 100_020, 90) }]);
        let end_marked = |mark: Option<&str>| {
            let notes = folder.borrow().clone();
            let forget = |file: &Path| folder.borrow_mut().retain(|note| note.file != file);
            let set_aside = |file: &Path| {
                let new = set_aside_file(file.to_str().unwrap()).unwrap();
                folder.borrow_mut().iter_mut().filter(|note| note.file == file).for_each(|note| note.file = new.clone().into());
            };
            assert!(end_those_over(&mac, notes, false, mark, || (), forget, set_aside).is_empty());
        };
        end_marked(Some("aaaaaaaa"));
        assert_eq!(mac.alive(), [1, 90, 420, 500]);
        assert_eq!(folder.borrow().len(), 2);
        end_marked(None);
        assert_eq!(mac.alive(), [1, 90, 420, 500], "the other one is still open");
        end_marked(Some("bbbbbbbb"));
        assert_eq!(mac.alive(), [1, 90]);
        end_marked(None);
        assert!(folder.borrow().is_empty());
    }

    /// The app at the login window is gone, as when macOS ends it at a sign-in.
    #[test]
    fn a_session_whose_app_is_gone_ends_too() {
        let mac = Mac::new(&[(1, 0), (400, 100_010), (500, 100_020), (91, 0)]);
        let notes = vec![note("a", 100_010, 90), Noted { account: 503, ..note("b", 100_020, 91) }];
        assert!(end_over(&mac, notes, false, |_| ()).is_empty());
        assert_eq!(mac.alive(), [1, 500, 91]);
    }

    #[test]
    fn a_session_that_cannot_be_ended_keeps_its_note() {
        let forgotten = RefCell::new(0);
        let forget = |_: &Path| *forgotten.borrow_mut() += 1;
        let endless = Mac { hurried: true, ..Mac::new(&[(400, 100_010)]) };
        *endless.slips.borrow_mut() = i32::MAX;
        assert_eq!(end_over(&endless, vec![note("a", 100_010, 90)], true, forget).len(), 1);
        let blind = Mac { blind: true, ..Mac::new(&[(400, 100_010)]) };
        assert_eq!(end_over(&blind, vec![note("a", 100_010, 90)], true, forget).len(), 1);
        assert_eq!(*forgotten.borrow(), 0);
        // Never the programs that are in no session, nor this one's
        let mac = Mac::new(&[(1, 0), (50, 0), (own(), 7)]);
        for session in [0, -1, 7] {
            assert!(end(&mac, &note("a", session, 90), true, || ()).is_err(), "{session}");
        }
        assert_eq!(mac.alive(), [1, 50, own()]);
    }

    /// One program of the system that can't be asked keeps every session from
    /// being ended, so none may open.
    #[test]
    fn a_session_that_could_not_be_ended_does_not_open() {
        let running = [(1, 0), (50, 0), (own(), 100_010)];
        assert_eq!(can_be_ended(&Mac::new(&running), 100_010), Ok(()));
        assert!(can_be_ended(&Mac { odd: Some(50), ..Mac::new(&running) }, 100_010).is_err());
        assert!(can_be_ended(&Mac { blind: true, ..Mac::new(&running) }, 100_010).is_err());
        // In another session, or not on the list
        assert!(can_be_ended(&Mac::new(&running), 100_020).is_err());
        assert!(can_be_ended(&Mac::new(&[(1, 0), (50, 100_010)]), 100_010).is_err());
        // The end fails on it as well
        let odd = Mac { odd: Some(50), ..Mac::new(&[(50, 0), (400, 100_010)]) };
        assert!(end_it(&odd).is_err());
    }

    #[test]
    fn a_note_counts_only_in_the_start_of_the_mac_it_is_from() {
        let file = Path::new("x");
        let text = note_text(100_010, 90, OPS, SINCE, "A-1");
        assert_eq!(read_note(file, &text, "A-1"), Note::Counts(note("x", 100_010, 90)));
        assert_eq!(read_note(file, &text, "B-2"), Note::Stale);
        // Without knowing the start nothing is ended and nothing forgotten
        assert_eq!(read_note(file, &text, ""), Note::Unknown);
        for bad in ["", "100010 90 A-1", "0 90 502 9 A-1", "-1 90 502 9 A-1", "100010 1 502 9 A-1", "100010 90 -2 9 A-1", "100010 90 502 0 A-1", "100010 90 502 9 A-1 5", "a b c d e"] {
            assert_eq!(read_note(file, bad, "A-1"), Note::Unknown, "{bad:?}");
        }
        assert!(is_name("a1b2c3d4") && !is_name("a1b2") && !is_name("../../etc") && !is_name("a1b2c3d4/"));
    }

    /// The caller was gone before the step wrote its note.
    #[test]
    fn a_session_its_app_gave_up_is_not_opened() {
        let files = [given_up_file("a1b2c3d4"), "zzzzzzzz0".to_owned()];
        assert!(is_given_up("a1b2c3d40", &files) && is_given_up("a1b2c3d412", &files));
        assert!(!is_given_up("zzzzzzzz0", &files) && !is_given_up("a1b2c3", &files));
        assert!(!is_note(&files[0]) && is_note(&files[1]));
        let rest = set_aside_file("zzzzzzzz0").unwrap();
        assert!(is_note(&rest) && set_aside_file(&rest).is_none());
    }
}
