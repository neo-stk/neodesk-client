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

/// What a session noted: its number, and the process that opened it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Noted {
    pub file: PathBuf,
    pub session: i32,
    pub opener: i32,
}

/// The programs of this Mac, as the end of a session sees them.
pub trait Programs {
    /// Every program that runs. Err when they can't be read: nothing may
    /// count as ended then
    fn pids(&self) -> std::io::Result<Vec<i32>>;
    /// The audit session of a program, None when it just ended
    fn session_of(&self, pid: i32) -> std::io::Result<Option<i32>>;
    /// A stopped program starts no other one
    fn stop(&self, pid: i32);
    fn kill(&self, pid: i32);
    /// How long [`end`] goes on before it gives up for now
    fn patience(&self) -> Duration {
        Duration::from_secs(10)
    }
}

/// Ends everything in the audit session `session`. Ok once nothing of it runs
/// any more. A program can start another one meanwhile, or do that all the
/// time and end itself, to be gone when its turn comes. So each is stopped the
/// moment it is found, all are looked through until no new one appears, and
/// only then they are killed. One that ended between the list and the question
/// may have left another one that isn't on the list: that look says nothing,
/// and the next one follows at once.
pub fn end(programs: &impl Programs, session: i32, pause: impl Fn()) -> Result<(), String> {
    if session <= 0 {
        // Root's own programs from the start of the Mac are in none
        return Err(format!("{session} is no session of ours"));
    }
    if programs.session_of(own()).map_err(cannot_tell)? == Some(session) {
        return Err("this program is in it itself".to_owned());
    }
    let (mut stopped, mut ended) = (BTreeSet::new(), BTreeSet::new());
    let began = Instant::now();
    while began.elapsed() < programs.patience() {
        let (mut there, mut gone, mut new) = (BTreeSet::new(), BTreeSet::new(), false);
        look(programs, |pid, of| match of {
            Some(of) if of == session => {
                there.insert(pid);
                if !stopped.contains(&pid) {
                    programs.stop(pid);
                    new = true;
                }
            }
            Some(_) => {}
            None => {
                gone.insert(pid);
                // One that had ended at the last look too starts nothing: it
                // stays on the list until its parent asks for it
                new |= !ended.contains(&pid);
            }
        })?;
        if there.is_empty() && !new {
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
    Err(format!("some programs of the session {session} go on"))
}

fn cannot_tell(err: std::io::Error) -> String {
    format!("the programs can't be told apart: {err}")
}

/// Asks every program for its session. One that can't be asked fails the look.
fn look(programs: &impl Programs, mut each: impl FnMut(i32, Option<i32>)) -> Result<(), String> {
    for pid in programs.pids().map_err(cannot_tell)?.into_iter().filter(|pid| *pid > 1) {
        each(pid, programs.session_of(pid).map_err(cannot_tell)?);
    }
    Ok(())
}

/// Whether [`end`] could end the session `session` that this program is in:
/// the same look over all programs works, and finds this one. To be asked
/// before the session opens.
pub fn can_be_ended(programs: &impl Programs, session: i32) -> Result<(), String> {
    let mut found = false;
    look(programs, |pid, of| found |= pid == own() && of == Some(session))?;
    if session <= 0 || !found {
        return Err("this session can't be found again".to_owned());
    }
    Ok(())
}

fn own() -> i32 {
    std::process::id() as i32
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
    let running = match programs.pids() {
        Ok(running) => running,
        Err(err) => return vec![format!("the programs can't be listed: {err}")],
    };
    let mut wrong = Vec::new();
    for note in notes {
        if !somebody_signed_in && running.contains(&note.opener) {
            continue;
        }
        match end(programs, note.session, &pause) {
            Ok(()) => forget(&note.file),
            Err(why) => wrong.push(why),
        }
    }
    wrong
}

/// The text of a note. `start` names this start of the Mac.
pub fn note_text(session: i32, opener: i32, start: &str) -> String {
    format!("{session} {opener} {start}\n")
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
    let [session, opener, from] = words.as_slice() else { return Note::Unknown };
    let (Ok(session), Ok(opener)) = (session.parse::<i32>(), opener.parse::<i32>()) else { return Note::Unknown };
    if session <= 0 || opener <= 1 || start.is_empty() {
        return Note::Unknown;
    }
    if *from != start {
        return Note::Stale;
    }
    Note::Counts(Noted { file: file.to_owned(), session, opener })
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

/// Whether a file in the folder is a note, and not that a session is given up.
pub fn is_note(file: &str) -> bool {
    is_name(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct One {
        pid: i32,
        session: i32,
        stopped: bool,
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
    }

    impl Mac {
        fn new(running: &[(i32, i32)]) -> Self {
            let running = running.iter().map(|&(pid, session)| One { pid, session, stopped: false }).collect();
            Self { running: RefCell::new(running), ..Default::default() }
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

        fn session_of(&self, pid: i32) -> std::io::Result<Option<i32>> {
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
            Ok(Some(one.session))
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
        Noted { file: name.into(), session, opener }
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
        assert!(end_those_over(&mac, notes(), false, || (), forget).is_empty());
        assert_eq!(mac.alive().len(), 6);

        assert!(end_those_over(&mac, notes(), true, || (), forget).is_empty());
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
        assert_eq!(end(&mac, 100_010, || *pauses.borrow_mut() += 1), Ok(()));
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
        assert_eq!(end(&mac, 100_010, || ()), Ok(()));
        assert_eq!(mac.alive(), [1, 500]);
    }

    /// The app at the login window is gone, as when macOS ends it at a sign-in.
    #[test]
    fn a_session_whose_app_is_gone_ends_too() {
        let mac = Mac::new(&[(1, 0), (400, 100_010), (500, 100_020), (91, 0)]);
        let notes = vec![note("a", 100_010, 90), note("b", 100_020, 91)];
        assert!(end_those_over(&mac, notes, false, || (), |_| ()).is_empty());
        assert_eq!(mac.alive(), [1, 500, 91]);
    }

    #[test]
    fn a_session_that_cannot_be_ended_keeps_its_note() {
        let forgotten = RefCell::new(0);
        let forget = |_: &Path| *forgotten.borrow_mut() += 1;
        let endless = Mac { hurried: true, ..Mac::new(&[(400, 100_010)]) };
        *endless.slips.borrow_mut() = i32::MAX;
        assert_eq!(end_those_over(&endless, vec![note("a", 100_010, 90)], true, || (), forget).len(), 1);
        let blind = Mac { blind: true, ..Mac::new(&[(400, 100_010)]) };
        assert_eq!(end_those_over(&blind, vec![note("a", 100_010, 90)], true, || (), forget).len(), 1);
        assert_eq!(*forgotten.borrow(), 0);
        // Never the programs that are in no session, nor this one's
        let mac = Mac::new(&[(1, 0), (50, 0), (own(), 7)]);
        assert!(end(&mac, 0, || ()).is_err() && end(&mac, -1, || ()).is_err() && end(&mac, 7, || ()).is_err());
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
        assert!(end(&odd, 100_010, || ()).is_err());
    }

    #[test]
    fn a_note_counts_only_in_the_start_of_the_mac_it_is_from() {
        let file = Path::new("x");
        let text = note_text(100_010, 90, "A-1");
        assert_eq!(read_note(file, &text, "A-1"), Note::Counts(note("x", 100_010, 90)));
        assert_eq!(read_note(file, &text, "B-2"), Note::Stale);
        // Without knowing the start nothing is ended and nothing forgotten
        assert_eq!(read_note(file, &text, ""), Note::Unknown);
        for bad in ["", "100010 90", "0 90 A-1", "-1 90 A-1", "100010 1 A-1", "100010 90 A-1 5", "a b c"] {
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
    }
}
