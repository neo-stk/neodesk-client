//! Sessions a managed Mac opens while nobody is signed in (signed_out.rs)
//! run as another account, and everything they started ends with them. macOS
//! has no container for that, so each session gets an audit session of its
//! own: every program inherits its number, and only root can change it. What
//! somebody starts with sudo can take another number, and launchd starts its
//! jobs in its own.
//!
//! A session notes its number in a folder that only root can open, before it
//! gives root's rights up. So root's service can end it too when the app at
//! the login window is gone already.
//!
//! Std only, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/macos/session_mark.rs`.

use std::path::{Path, PathBuf};

/// Emptied when the Mac starts, as the numbers are.
pub const FOLDER: &str = "/var/run/neodesk-signed-out";

/// A program that runs, and the audit session it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Running {
    pub pid: i32,
    pub session: i32,
}

/// What a session noted: its number, and the process that opened it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Noted {
    pub file: PathBuf,
    pub session: i32,
    pub opener: i32,
}

/// The programs of this Mac, as the end of a session sees them.
pub trait Programs {
    /// Err when they can't be read: nothing may count as ended then
    fn list(&self) -> std::io::Result<Vec<Running>>;
    fn kill(&self, pid: i32);
}

/// How often [`end`] looks for programs that were started meanwhile.
const ROUNDS: usize = 200;

/// Ends everything in the audit session `session`. Ok once nothing of it runs
/// any more. A program can start another one while it is being ended, so it
/// looks again until none is left.
pub fn end(programs: &impl Programs, session: i32, pause: impl Fn()) -> Result<(), String> {
    if session <= 0 {
        // Root's own programs from the start of the Mac are in none
        return Err(format!("{session} is no session of ours"));
    }
    let own = std::process::id() as i32;
    for _ in 0..ROUNDS {
        let found = programs.list().map_err(|err| format!("the programs can't be listed: {err}"))?;
        if found.iter().any(|one| one.pid == own && one.session == session) {
            return Err("this program is in it itself".to_owned());
        }
        let left: Vec<i32> = found.iter().filter(|one| one.session == session && one.pid > 1).map(|one| one.pid).collect();
        if left.is_empty() {
            return Ok(());
        }
        left.into_iter().for_each(|pid| programs.kill(pid));
        pause();
    }
    Err(format!("some programs of the session {session} go on"))
}

/// Ends the noted sessions that are over: all of them once somebody is signed
/// in, and otherwise those whose app doesn't run any more. A note goes only
/// when its session ended, so it is tried again. Returns what went wrong.
pub fn end_those_over(
    programs: &impl Programs,
    notes: Vec<Noted>,
    somebody_signed_in: bool,
    pause: impl Fn(),
    forget: impl Fn(&Path),
) -> Vec<String> {
    if notes.is_empty() {
        return Vec::new();
    }
    let running = match programs.list() {
        Ok(running) => running,
        Err(err) => return vec![format!("the programs can't be listed: {err}")],
    };
    let mut wrong = Vec::new();
    for note in notes {
        if !somebody_signed_in && running.iter().any(|one| one.pid == note.opener) {
            continue;
        }
        match end(programs, note.session, &pause) {
            Ok(()) => forget(&note.file),
            Err(why) => wrong.push(why),
        }
    }
    wrong
}

/// The text of a note, and what it says.
pub fn note_text(session: i32, opener: i32) -> String {
    format!("{session} {opener}\n")
}

pub fn read_note(file: &Path, text: &str) -> Option<Noted> {
    let mut words = text.split_whitespace().map(|word| word.parse::<i32>().ok());
    let (session, opener) = (words.next()??, words.next()??);
    (session > 0 && opener > 1 && words.next().is_none()).then(|| Noted { file: file.to_owned(), session, opener })
}

/// A session's name for its note: letters and digits, so it is no path.
pub fn is_name(name: &str) -> bool {
    (8..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A Mac on which `restless` programs start another one of their session
    /// when they are ended.
    struct Mac {
        running: RefCell<Vec<Running>>,
        restless: RefCell<i32>,
        blind: bool,
    }

    impl Mac {
        fn new(running: &[(i32, i32)], restless: i32) -> Self {
            let running = running.iter().map(|&(pid, session)| Running { pid, session }).collect();
            Self { running: RefCell::new(running), restless: RefCell::new(restless), blind: false }
        }

        fn pids(&self) -> Vec<i32> {
            self.running.borrow().iter().map(|one| one.pid).collect()
        }
    }

    impl Programs for Mac {
        fn list(&self) -> std::io::Result<Vec<Running>> {
            if self.blind {
                return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
            }
            Ok(self.running.borrow().clone())
        }

        fn kill(&self, pid: i32) {
            let mut running = self.running.borrow_mut();
            let Some(at) = running.iter().position(|one| one.pid == pid) else { return };
            let gone = running.remove(at);
            let mut restless = self.restless.borrow_mut();
            if *restless > 0 {
                *restless -= 1;
                running.push(Running { pid: pid + 1000, ..gone });
            }
        }
    }

    fn note(name: &str, session: i32, opener: i32) -> Noted {
        Noted { file: name.into(), session, opener }
    }

    /// Somebody signs in: every program of the session ends, those it left in
    /// the background and those that start while it ends too. Nothing else
    /// does.
    #[test]
    fn a_session_ends_with_everything_it_started_when_somebody_signs_in() {
        let mac = Mac::new(&[(1, 0), (90, 0), (400, 100_010), (401, 100_010), (402, 100_010), (500, 100_020)], 5);
        let forgotten = RefCell::new(Vec::new());
        let forget = |file: &Path| forgotten.borrow_mut().push(file.to_owned());
        let notes = || vec![note("a", 100_010, 90)];

        // Nobody signed in, and its app runs: it goes on
        assert!(end_those_over(&mac, notes(), false, || (), forget).is_empty());
        assert_eq!(mac.pids().len(), 6);

        assert!(end_those_over(&mac, notes(), true, || (), forget).is_empty());
        assert_eq!(mac.pids(), [1, 90, 500]);
        assert_eq!(forgotten.borrow().as_slice(), [PathBuf::from("a")]);
    }

    /// The app at the login window is gone, as when macOS ends it at a sign-in.
    #[test]
    fn a_session_whose_app_is_gone_ends_too() {
        let mac = Mac::new(&[(1, 0), (400, 100_010), (500, 100_020), (91, 0)], 0);
        let notes = vec![note("a", 100_010, 90), note("b", 100_020, 91)];
        assert!(end_those_over(&mac, notes, false, || (), |_| ()).is_empty());
        assert_eq!(mac.pids(), [1, 500, 91]);
    }

    #[test]
    fn a_session_that_cannot_be_ended_keeps_its_note() {
        let forgotten = RefCell::new(0);
        let forget = |_: &Path| *forgotten.borrow_mut() += 1;
        let endless = Mac::new(&[(400, 100_010)], i32::MAX);
        assert_eq!(end_those_over(&endless, vec![note("a", 100_010, 90)], true, || (), forget).len(), 1);
        let blind = Mac { blind: true, ..Mac::new(&[(400, 100_010)], 0) };
        assert_eq!(end_those_over(&blind, vec![note("a", 100_010, 90)], true, || (), forget).len(), 1);
        assert_eq!(*forgotten.borrow(), 0);
        // Never the programs that are in no session, nor this one's
        let own = std::process::id() as i32;
        let mac = Mac::new(&[(1, 0), (50, 0), (own, 7)], 0);
        assert!(end(&mac, 0, || ()).is_err() && end(&mac, -1, || ()).is_err() && end(&mac, 7, || ()).is_err());
        assert_eq!(mac.pids(), [1, 50, own]);
    }

    #[test]
    fn a_note_says_what_was_written_and_nothing_else_counts() {
        let file = Path::new("x");
        assert_eq!(read_note(file, &note_text(100_010, 90)), Some(note("x", 100_010, 90)));
        for bad in ["", "100010", "0 90", "-1 90", "100010 1", "100010 90 5", "a b"] {
            assert_eq!(read_note(file, bad), None, "{bad:?}");
        }
        assert!(is_name("a1b2c3d4") && !is_name("a1b2") && !is_name("../../etc") && !is_name("a1b2c3d4/"));
    }
}
