//! Hands what somebody prints on "<app> Printer" on this computer to the
//! caller of their session, whose app prints it.

use hbb_common::{bail, log, ResultType};
use remote_printer::jobs::{next_step, Job, Queue, Step};
use std::{
    sync::Once,
    thread,
    time::{Duration, Instant},
};
use winapi::um::handleapi::CloseHandle;

/// How often to look whether the printer has been set up since.
const SET_UP_CHECK: Duration = Duration::from_secs(10);
/// The longest wait for a change in the queue: jobs that nobody takes are
/// removed when it is over.
const LOOK: Duration = Duration::from_secs(20);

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
    loop {
        for job in queue.jobs()? {
            // Asked each time: somebody signs in while this runs
            let mine = is_of_this_session(&job.user);
            match next_step(&job, mine, begin.elapsed()) {
                Step::Wait => {}
                Step::Take => take(queue, &job)?,
                Step::Drop(why) => {
                    queue.remove(job.id)?;
                    log::warn!("Print job {} was dropped: {why}", job.id);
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
        None => log::warn!("Print job {} was dropped: no caller with a printer is connected", job.id),
        Some(Err(err)) => log::error!("{err}"),
        Some(Ok(data)) => {
            log::info!("Print job {}, {} bytes, goes to the caller", job.id, data.len());
            crate::server::on_printer_data(data);
        }
    }
    Ok(())
}

/// As the signed-in person: Windows checks that the job is theirs, also when
/// a local account and one of a domain have the same name.
fn read_as_person(queue: &Queue, id: u32) -> ResultType<Vec<u8>> {
    let Some(session) = crate::platform::windows::get_current_process_session_id() else {
        bail!("Print job {id}: this process has no session");
    };
    let token = crate::platform::windows::get_user_token(session, true);
    if token.is_null() {
        bail!("Print job {id}: nobody is signed in to session {session}");
    }
    let data = queue.read(id, token);
    unsafe { CloseHandle(token) };
    data
}
