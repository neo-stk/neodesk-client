//! The jobs in the queue of our printer.
//!
//! The printer (setup.rs) prints to `nul:` and keeps its printed jobs, so a
//! finished job stays in the queue of the Windows spooler until somebody
//! reads and removes it here. No file of ours is involved: the spooler keeps
//! the jobs, each with the name of the person who printed it, and lets only
//! that person and administrators open one.

use crate::{
    callers::{Caller, MAX_WAITING},
    setup::common_enum,
    wide,
};
use hbb_common::{bail, ResultType};
use std::{
    io,
    ptr::null_mut,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use winapi::{
    shared::{
        minwindef::{FALSE, FILETIME},
        winerror::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_INVALID_PRINTER_NAME},
    },
    um::{
        handleapi::INVALID_HANDLE_VALUE,
        minwinbase::SYSTEMTIME,
        securitybaseapi::{ImpersonateLoggedOnUser, RevertToSelf},
        synchapi::WaitForSingleObject,
        timezoneapi::SystemTimeToFileTime,
        winnt::HANDLE,
        winspool::{
            ClosePrinter, EnumJobsW, FindClosePrinterChangeNotification,
            FindFirstPrinterChangeNotification, FindNextPrinterChangeNotification, GetPrinterW, OpenPrinterW,
            ReadPrinter, SetJobW, JOB_CONTROL_DELETE, JOB_INFO_2W, JOB_STATUS_DELETED,
            JOB_STATUS_DELETING, JOB_STATUS_PRINTED, JOB_STATUS_SPOOLING,
            PRINTER_ACCESS_ADMINISTER, PRINTER_ACCESS_USE, PRINTER_CHANGE_JOB, PRINTER_DEFAULTSW,
            PRINTER_INFO_6, PRINTER_STATUS_PENDING_DELETION,
        },
    },
};

/// The largest job taken. A page with pictures has a few MB.
pub const MAX_JOB: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub id: u32,
    /// The account name of the person who printed it, without a domain.
    pub user: String,
    /// The name the printing program gave it, mostly the document's.
    pub document: String,
    /// Everything of it is in the queue.
    pub finished: bool,
    pub size: usize,
    /// How long ago it was printed.
    pub age: Duration,
}

/// What to do with a job in the queue of a session's server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Wait,
    /// Hand it to this caller.
    Take(i32),
    /// Remove it unread, for the reason given.
    Drop(Why),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    TooLarge,
    NeverFinished,
    FromBefore,
    NoSession,
    CallerGone,
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "it is too large",
            Self::NeverFinished => "it was never finished",
            Self::FromBefore => "it was printed before the service started",
            Self::NoSession => "its person has no session here",
            Self::CallerGone => "the caller it was printed for can't print it any more",
        })
    }
}

/// A job of somebody in no session, or in one whose server doesn't run, is
/// removed after this long.
const UNCLAIMED: Duration = Duration::from_secs(60);
/// A job that doesn't get finished is removed after this long.
const UNFINISHED: Duration = Duration::from_secs(3600);

/// `mine`: the person of this session printed it. `watched`: for how long
/// this session's server has watched the queue. `caller`: who it was printed
/// for, if still there. Nothing waits for another one.
pub fn next_step(job: &Job, mine: bool, watched: Duration, caller: Option<&Caller>) -> Step {
    if job.finished {
        if job.size > MAX_JOB {
            return Step::Drop(Why::TooLarge);
        }
        if mine && job.age > watched + Duration::from_secs(1) {
            return Step::Drop(Why::FromBefore);
        }
    }
    let Some(caller) = caller else {
        return Step::Drop(Why::CallerGone);
    };
    if !job.finished {
        return if job.age > UNFINISHED { Step::Drop(Why::NeverFinished) } else { Step::Wait };
    }
    if !mine {
        return if job.age > UNCLAIMED { Step::Drop(Why::NoSession) } else { Step::Wait };
    }
    if caller.waiting + job.size > MAX_WAITING {
        return Step::Wait;
    }
    Step::Take(caller.id)
}

/// The queue of our printer, open for reading and removing its jobs.
pub struct Queue {
    printer: HANDLE,
    change: HANDLE,
    name: String,
}

impl Drop for Queue {
    fn drop(&mut self) {
        unsafe {
            if self.change != INVALID_HANDLE_VALUE {
                FindClosePrinterChangeNotification(self.change);
            }
            ClosePrinter(self.printer);
        }
    }
}

pub(crate) fn open(name: &str, access: u32) -> io::Result<HANDLE> {
    let mut wanted = PRINTER_DEFAULTSW {
        pDataType: null_mut(),
        pDevMode: null_mut(),
        DesiredAccess: access,
    };
    // 0: as much as this person may, which is what a job takes
    let wanted = if access == 0 { null_mut() } else { &mut wanted as *mut _ };
    let mut handle: HANDLE = null_mut();
    if unsafe { OpenPrinterW(wide(name).as_ptr() as _, &mut handle, wanted) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

/// Acts as somebody else until it goes away.
struct AsUser;

impl AsUser {
    fn new(token: HANDLE) -> io::Result<Self> {
        if unsafe { ImpersonateLoggedOnUser(token) } == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self)
    }
}

impl Drop for AsUser {
    fn drop(&mut self) {
        if unsafe { RevertToSelf() } == FALSE {
            // This thread would go on as that person
            std::process::abort();
        }
    }
}

impl Queue {
    /// The queue of `app_name`'s printer; None when there is no such printer.
    pub fn open(app_name: &str) -> ResultType<Option<Self>> {
        let name = crate::printer_name(app_name);
        let printer = match open(&name, PRINTER_ACCESS_ADMINISTER | PRINTER_ACCESS_USE) {
            Ok(printer) => printer,
            Err(err) if err.raw_os_error() == Some(ERROR_INVALID_PRINTER_NAME as _) => return Ok(None),
            Err(err) => bail!("{name} can't be opened: {err}"),
        };
        let change = unsafe { FindFirstPrinterChangeNotification(printer, PRINTER_CHANGE_JOB, 0, null_mut()) };
        Ok(Some(Self { printer, change, name }))
    }

    /// Waits until something changes in the queue, at most `limit`.
    pub fn wait(&self, limit: Duration) {
        if self.change == INVALID_HANDLE_VALUE {
            std::thread::sleep(limit.min(Duration::from_secs(1)));
            return;
        }
        unsafe {
            WaitForSingleObject(self.change, limit.as_millis() as u32);
            FindNextPrinterChangeNotification(self.change, null_mut(), null_mut(), null_mut());
        }
    }

    /// The jobs in it; an error once the printer is deleted, also when a new
    /// one has its name: this queue is still the old one's.
    pub fn jobs(&self) -> ResultType<Vec<Job>> {
        // Windows asks for more room than a PRINTER_INFO_6 takes
        let mut buffer = [0u64; 32];
        let mut needed = 0;
        let size = std::mem::size_of_val(&buffer) as u32;
        if unsafe { GetPrinterW(self.printer, 6, buffer.as_mut_ptr() as _, size, &mut needed) } == FALSE {
            bail!("the printer is gone: {}", io::Error::last_os_error());
        }
        let info = unsafe { &*(buffer.as_ptr() as *const PRINTER_INFO_6) };
        if info.dwStatus & PRINTER_STATUS_PENDING_DELETION != 0 {
            bail!("the printer was deleted");
        }
        let mut jobs = Vec::new();
        let printer = self.printer;
        common_enum(
            "EnumJobsW",
            |level, buffer, size, needed, count| unsafe {
                EnumJobsW(printer, 0, 1000, level, buffer, size, needed, count)
            },
            2,
            |info: &JOB_INFO_2W| {
                if info.Status & (JOB_STATUS_DELETING | JOB_STATUS_DELETED) == 0 {
                    jobs.push(Job {
                        id: info.JobId,
                        user: text(info.pUserName),
                        document: text(info.pDocument),
                        finished: info.Status & JOB_STATUS_SPOOLING == 0
                            && info.Status & JOB_STATUS_PRINTED != 0,
                        size: info.Size as usize,
                        age: age(&info.Submitted),
                    });
                }
                None::<()>
            },
            || None,
        )?;
        Ok(jobs)
    }

    /// Reads a job as the person of `token`. None: the spooler refuses it, as
    /// it isn't theirs.
    pub fn read(&self, id: u32, token: HANDLE) -> ResultType<Option<Vec<u8>>> {
        let job = {
            let _as_user = AsUser::new(token)?;
            open(&format!("{}, Job {id}", self.name), 0)
        };
        let job = match job {
            Ok(job) => job,
            Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED as _) => return Ok(None),
            Err(err) => bail!("print job {id} can't be opened: {err}"),
        };
        let mut data = Vec::new();
        let mut buffer = vec![0u8; 256 * 1024];
        let result = loop {
            let mut read = 0;
            if unsafe { ReadPrinter(job, buffer.as_mut_ptr() as _, buffer.len() as u32, &mut read) } == FALSE {
                break Err(io::Error::last_os_error());
            }
            if read == 0 {
                break Ok(());
            }
            if data.len() + read as usize > MAX_JOB {
                break Err(io::Error::new(io::ErrorKind::Other, "too large"));
            }
            data.extend_from_slice(&buffer[..read as usize]);
        };
        unsafe { ClosePrinter(job) };
        match result {
            Ok(()) => Ok(Some(data)),
            Err(err) => bail!("print job {id} can't be read: {err}"),
        }
    }

    /// Removes every job, as far as it goes; the first error is returned.
    pub fn clear(&self) -> ResultType<()> {
        let mut result = Ok(());
        for job in self.jobs()? {
            result = result.and(self.remove(job.id).map(|_| ()));
        }
        result
    }

    /// Removes a job. False: it was gone already.
    pub fn remove(&self, id: u32) -> ResultType<bool> {
        if unsafe { SetJobW(self.printer, id, 0, null_mut(), JOB_CONTROL_DELETE) } == FALSE {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INVALID_PARAMETER as _) {
                bail!("print job {id} can't be removed: {err}");
            }
            return Ok(false);
        }
        Ok(true)
    }
}

fn text(pointer: *const u16) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let length = (0..).take_while(|i| unsafe { *pointer.add(*i) } != 0).count();
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(pointer, length) })
}

/// The time since `at`, a time in UTC.
fn age(at: &SYSTEMTIME) -> Duration {
    let mut file_time = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    if unsafe { SystemTimeToFileTime(at, &mut file_time) } == FALSE {
        return Duration::ZERO;
    }
    // In steps of 100 ns since 1601
    let steps = (file_time.dwHighDateTime as u64) << 32 | file_time.dwLowDateTime as u64;
    let since_1970 = Duration::from_nanos(steps.saturating_sub(116_444_736_000_000_000).saturating_mul(100));
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(since_1970)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(finished: bool, size: usize, age: u64) -> Job {
        Job { id: 1, user: "anna".to_owned(), document: String::new(), finished, size, age: Duration::from_secs(age) }
    }

    #[test]
    fn a_job_goes_only_to_the_session_of_its_person_and_waits_for_nobody() {
        let long = Duration::from_secs(9999);
        let caller = Caller { id: 3, last_input: 0, waiting: 0 };
        let step = |job: &Job, mine, watched| next_step(job, mine, watched, Some(&caller));
        assert_eq!(step(&job(true, 10, 0), true, long), Step::Take(3));
        assert_eq!(step(&job(false, 10, 0), true, long), Step::Wait);
        // Somebody else's: their own server takes it, or it goes unread
        assert_eq!(step(&job(true, 10, 5), false, long), Step::Wait);
        assert_eq!(step(&job(true, 10, 61), false, long), Step::Drop(Why::NoSession));
        assert_eq!(step(&job(true, 10, 30), true, Duration::from_secs(5)), Step::Drop(Why::FromBefore));
        assert_eq!(step(&job(true, MAX_JOB + 1, 0), true, long), Step::Drop(Why::TooLarge));
        assert_eq!(step(&job(false, 10, 3601), true, long), Step::Drop(Why::NeverFinished));
        // Its caller left: also one in a paused queue goes
        for finished in [true, false] {
            assert_eq!(next_step(&job(finished, 10, 0), true, long, None), Step::Drop(Why::CallerGone));
        }
    }

    #[test]
    fn a_job_stays_in_the_queue_while_too_much_waits_at_its_caller() {
        let step = |waiting| {
            next_step(&job(true, MAX_JOB, 0), true, Duration::MAX / 2, Some(&Caller { id: 3, last_input: 0, waiting }))
        };
        assert_eq!(step(MAX_WAITING - MAX_JOB), Step::Take(3));
        assert_eq!(step(MAX_WAITING - MAX_JOB + 1), Step::Wait);
    }

    #[test]
    fn the_age_of_a_job_counts_from_its_time_in_utc() {
        let long_ago = SYSTEMTIME {
            wYear: 2020, wMonth: 1, wDayOfWeek: 0, wDay: 1, wHour: 0, wMinute: 0, wSecond: 0, wMilliseconds: 0,
        };
        let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert!((age(&long_ago).as_secs() as i64 - (since_1970 as i64 - 1_577_836_800)).abs() < 5);
    }
}
