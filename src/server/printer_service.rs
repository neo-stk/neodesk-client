//! Hands what somebody prints on "<app> Printer" on this computer to the
//! caller of their session, whose app prints it.
//!
//! The person can print on it only while such a caller is connected
//! (remote_printer::access), so jobs seldom wait and never pile up.

use hbb_common::{bail, log, ResultType};
use remote_printer::{
    access::let_print,
    jobs::{next_step, Job, Queue, Step, Why},
};
use std::{
    sync::Once,
    thread,
    time::{Duration, Instant},
};
use winapi::um::{handleapi::CloseHandle, winnt::HANDLE};

/// How often to look whether the printer has been set up since.
const SET_UP_CHECK: Duration = Duration::from_secs(10);
/// The longest wait for a change in the queue: how soon a caller who came or
/// went shows on the printer.
const LOOK: Duration = Duration::from_secs(1);

/// Watches the queue from now on, in the server that the service of the
/// installed app runs in each session. A portable app has no printer.
pub fn start() {
    static ONCE: Once = Once::new();
    if !crate::platform::is_installed() || !crate::platform::is_root() {
        return;
    }
    ONCE.call_once(|| {
        thread::spawn(|| {
            let begin = Instant::now();
            loop {
                // Windows restarts its spooler, and an update sets the
                // printer up anew: then the queue has to be opened again
                match Queue::open(&crate::get_app_name()) {
                    Ok(Some(queue)) => {
                        if let Err(err) = watch(&queue, begin) {
                            log::warn!("The print queue: {err}");
                        }
                    }
                    Ok(None) => {}
                    Err(err) => log::debug!("{err}"),
                }
                thread::sleep(SET_UP_CHECK);
            }
        });
    });
}

fn watch(queue: &Queue, begin: Instant) -> ResultType<()> {
    log::info!("Watching the print queue");
    let_print(&crate::get_app_name(), None)?;
    let mut may_print = None;
    loop {
        let person = if crate::server::takes_print_jobs() { person_here() } else { None };
        if person != may_print {
            let_print(&crate::get_app_name(), person.as_deref())?;
            log::info!("The printer is {}", if person.is_some() { "open: a caller can print" } else { "closed" });
            may_print = person;
        }
        for job in queue.jobs()? {
            // Asked each time: somebody signs in while this runs
            let mine = is_of_this_session(&job.user);
            match next_step(&job, mine, begin.elapsed()) {
                Step::Wait => {}
                Step::Take => take(queue, &job)?,
                Step::Drop(why) => {
                    queue.remove(job.id)?;
                    log::warn!("Print job {} was dropped: {why}", job.id);
                    if mine && why == Why::TooLarge {
                        tell_person("nd-print-too-large", &job.document);
                    }
                }
            }
        }
        queue.wait(LOOK);
    }
}

fn is_of_this_session(user: &str) -> bool {
    let here = crate::platform::windows::get_current_session_username().unwrap_or_default();
    !user.is_empty() && here.to_lowercase() == user.to_lowercase()
}

/// Reads a job of this session's person and hands it over. It leaves the
/// queue in any case, so it can't go to a later caller.
fn take(queue: &Queue, job: &Job) -> ResultType<()> {
    let data = if crate::server::takes_print_jobs() {
        Some(read_as_person(queue, job.id))
    } else {
        None
    };
    queue.remove(job.id)?;
    match data {
        None => {
            log::warn!("Print job {} was dropped: no caller who can print is connected", job.id);
            tell_person("nd-print-nobody", &job.document);
        }
        Some(Err(err)) => log::error!("{err}"),
        Some(Ok(data)) => {
            log::info!("Print job {}, {} bytes, goes to the caller", job.id, data.len());
            crate::server::on_printer_data(data);
        }
    }
    Ok(())
}

/// The service stops, and with it the server that takes the jobs: nobody can
/// print any more, and what is in the queue goes.
pub fn close() {
    let app_name = crate::get_app_name();
    let closed = Queue::open(&app_name).and_then(|queue| match queue {
        Some(queue) => {
            let_print(&app_name, None)?;
            queue.clear()
        }
        None => Ok(()),
    });
    if let Err(err) = closed {
        log::warn!("The printer stays open: {err}");
    }
}

/// The account of the person signed in to this session, as its SID.
fn person_here() -> Option<String> {
    with_persons_token(|token| {
        crate::platform::windows::token_user_sid_string(windows::Win32::Foundation::HANDLE(token as _), "the signed-in person")
    })
    .map_err(|err| log::debug!("{err}"))
    .ok()
}

/// Tells the person why a document didn't come out, in a box of Windows.
fn tell_person(text: &str, document: &str) {
    const MB_ICONWARNING: u32 = 0x30;
    const MB_SETFOREGROUND: u32 = 0x10000;
    let Some(session) = crate::platform::windows::get_current_process_session_id() else {
        return;
    };
    let text = crate::lang::translate_with(text, &[document]);
    if let Err(err) =
        crate::platform::windows::show_box(session, &crate::get_app_name(), &text, MB_ICONWARNING | MB_SETFOREGROUND, 0, false)
    {
        log::warn!("The person could not be told: {err}");
    }
}

/// As the signed-in person: Windows checks that the job is theirs, also when
/// a local account and one of a domain have the same name.
fn read_as_person(queue: &Queue, id: u32) -> ResultType<Vec<u8>> {
    with_persons_token(|token| queue.read(id, token))
}

fn with_persons_token<T>(work: impl FnOnce(HANDLE) -> ResultType<T>) -> ResultType<T> {
    let Some(session) = crate::platform::windows::get_current_process_session_id() else {
        bail!("this process has no session");
    };
    let token = crate::platform::windows::get_user_token(session, true);
    if token.is_null() {
        bail!("nobody is signed in to session {session}");
    }
    let result = work(token);
    unsafe { CloseHandle(token) };
    result
}
