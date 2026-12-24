//! The sequence number of the device's sealed requests (L500).
//!
//! The server takes a sealed request only when its number is higher than
//! every number it saw from the device before. The counter lives in a file
//! of its own next to the config, which only the process that seals writes:
//! a process that keeps a copy of the whole local config writes that copy
//! back on every change, and so moved the counter back when it lived there.
//! Each number is taken under an exclusive lock on a lock file, read from
//! the file, raised past the floor the caller gives (the number older
//! versions keep in the local config) and written back through a new file
//! renamed over the old one. So no two processes or threads take the same
//! number, and a restart of any of them continues above the last one.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/hbbs_http/seal_sequence.rs`.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Takes the next number from the counter in `file`: one above the higher
/// of the number stored there and `floor`.
pub fn next(file: &Path, floor: u64) -> io::Result<u64> {
    next_below(file, floor, u64::MAX)
}

/// [`next`] for numbers that follow a clock, `now`: one the clock can't have
/// got to by itself, more than `ahead` before it, comes from a time when it was
/// wrong. The server takes none of those, so the count starts at `now` again.
pub fn next_by_clock(file: &Path, now: u64, ahead: u64) -> io::Result<u64> {
    next_below(file, now, now.saturating_add(ahead))
}

fn next_below(file: &Path, floor: u64, limit: u64) -> io::Result<u64> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let _lock = Lock::take(&with_suffix(file, ".lock"))?;
    let stored = Some(read(file)).filter(|stored| *stored <= limit).unwrap_or(0);
    let next = stored
        .max(floor)
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "sequence counter exhausted"))?;
    let fresh = with_suffix(file, ".new");
    {
        let mut out = open_private(&fresh, true)?;
        out.write_all(next.to_string().as_bytes())?;
        out.sync_all()?;
    }
    fs::rename(&fresh, file)?;
    Ok(next)
}

/// Raises the counter in `file` to at least `at_least`, under the same lock
/// as [`next`], and returns the number it holds then. A counter above it
/// stays as it is.
pub fn raise(file: &Path, at_least: u64) -> io::Result<u64> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let _lock = Lock::take(&with_suffix(file, ".lock"))?;
    let stored = read(file);
    if stored >= at_least {
        return Ok(stored);
    }
    let fresh = with_suffix(file, ".new");
    {
        let mut out = open_private(&fresh, true)?;
        out.write_all(at_least.to_string().as_bytes())?;
        out.sync_all()?;
    }
    fs::rename(&fresh, file)?;
    Ok(at_least)
}

/// `--import-config`: the service takes the key pair of the profile whose
/// config is `profile_config` (the person's, which a run before the
/// install used), and with it the profile's numbers. The service's counter
/// `counter` goes up to the last number the profile took, so the server,
/// which took that number with this key, doesn't read the service's next
/// sealed requests as replays. Returns the counter's number.
pub fn carry(profile_config: &Path, counter: &Path, app: &str, option: &str) -> io::Result<u64> {
    let last = profile_config
        .parent()
        .map_or(0, |dir| last_in_folder(dir, app, option));
    raise(counter, last)
}

/// The last number a config folder's app took: the higher of its counter
/// file `<app>_sequence` and the copy in its local config `<app>_local.toml`
/// (option `option`), where older versions counted. 0 when neither has one.
pub fn last_in_folder(dir: &Path, app: &str, option: &str) -> u64 {
    let local = fs::read_to_string(dir.join(format!("{app}_local.toml"))).unwrap_or_default();
    read(&dir.join(format!("{app}_sequence"))).max(option_number(&local, option))
}

/// The number of `option` in the text of a local config (TOML, the options
/// as `name = "value"` lines), 0 when it has none.
fn option_number(toml: &str, option: &str) -> u64 {
    toml.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(name, _)| name.trim().trim_matches(|c| c == '"' || c == '\'') == option)
        .and_then(|(_, value)| {
            value
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

/// The number stored in `file`, 0 when there is none.
pub fn read(file: &Path) -> u64 {
    fs::read_to_string(file)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn open_private(path: &Path, truncate: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(truncate);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// An exclusive lock on a file, held until it is dropped. The system lets
/// it go when the process ends, so a crash leaves no stale lock.
struct Lock(#[allow(dead_code)] File);

impl Lock {
    fn take(path: &Path) -> io::Result<Self> {
        let file = open_private(path, false)?;
        lock_exclusive(&file)?;
        Ok(Lock(file))
    }
}

#[cfg(unix)]
fn lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    const LOCK_EX: i32 = 2;
    loop {
        // SAFETY: the descriptor belongs to `file`, which outlives the call
        if unsafe { flock(file.as_raw_fd(), LOCK_EX) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(windows)]
fn lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut std::ffi::c_void,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            file: *mut std::ffi::c_void,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    // SAFETY: the handle belongs to `file`, which outlives the call, and the
    // handle is synchronous, so the call returns once the lock is held
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle() as *mut std::ffi::c_void,
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if locked == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn lock_exclusive(_file: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::HashSet,
        process::{Command, Stdio},
        sync::Arc,
        thread,
    };

    fn temp_counter(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "neodesk-seq-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join("NeoDesk Desktop_sequence")
    }

    #[test]
    fn a_number_from_a_clock_that_was_ahead_is_forgotten() {
        let dir = std::env::temp_dir().join(format!("nd-sequence-clock-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        let file = dir.join("counter");
        const DAY: u64 = 86_400_000;
        assert_eq!(next_by_clock(&file, 1_000, DAY).unwrap(), 1_001);
        // Two requests in the same moment, and a clock that went back a little
        assert_eq!(next_by_clock(&file, 1_000, DAY).unwrap(), 1_002);
        assert_eq!(next_by_clock(&file, 500, DAY).unwrap(), 1_003);
        // A week ahead, then right again
        assert_eq!(next_by_clock(&file, 1_000 + 7 * DAY, DAY).unwrap(), 1_001 + 7 * DAY);
        assert_eq!(next_by_clock(&file, 2_000, DAY).unwrap(), 2_001);
        assert_eq!(next_by_clock(&file, 2_000, DAY).unwrap(), 2_002);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn counts_up_from_nothing() {
        let file = temp_counter("fresh");
        assert_eq!(next(&file, 0).unwrap(), 1);
        assert_eq!(next(&file, 0).unwrap(), 2);
        assert_eq!(read(&file), 2);
    }

    /// The lab's numbers: the counter stood at 1714 and the window's stale
    /// copy said 1711. A stale floor never moves the counter back.
    #[test]
    fn a_stale_floor_never_moves_it_back() {
        let file = temp_counter("stale");
        fs::write(&file, "1714").unwrap();
        assert_eq!(next(&file, 1711).unwrap(), 1715);
        assert_eq!(next(&file, 0).unwrap(), 1716);
    }

    /// An older version kept counting in the local config: the first number
    /// after the update is above it.
    #[test]
    fn continues_above_a_higher_floor() {
        let file = temp_counter("floor");
        fs::write(&file, "12").unwrap();
        assert_eq!(next(&file, 1674).unwrap(), 1675);
        assert_eq!(read(&file), 1675);
    }

    #[test]
    fn a_restart_continues_above_the_last_number() {
        let file = temp_counter("restart");
        for _ in 0..5 {
            next(&file, 0).unwrap();
        }
        // A new process knows only the file
        assert_eq!(read(&file), 5);
        assert_eq!(next(&file, 3).unwrap(), 6);
    }

    #[test]
    fn a_damaged_file_falls_back_to_the_floor() {
        let file = temp_counter("damaged");
        fs::write(&file, "not a number").unwrap();
        assert_eq!(next(&file, 40).unwrap(), 41);
    }

    /// Many users of one file at once, each with a handle of its own as a
    /// separate process has: every number is taken once and each user's
    /// numbers only go up.
    #[test]
    fn two_users_of_the_file_never_share_a_number() {
        let file = Arc::new(temp_counter("threads"));
        let users = (0..8)
            .map(|_| {
                let file = file.clone();
                thread::spawn(move || (0..50).map(|_| next(&file, 0).unwrap()).collect::<Vec<_>>())
            })
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        for user in users {
            let numbers = user.join().unwrap();
            assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");
            for n in numbers {
                assert!(seen.insert(n), "{n} taken twice");
            }
        }
        assert_eq!(seen.len(), 400);
        assert_eq!(read(&file), 400);
    }

    /// The Companion ran from the download first: as the person, with its
    /// config in the person's profile, it sealed heartbeats up to 57. The
    /// install hands its key to the service, which counts in its own
    /// folder. Carried over, the service's first number is above 57, so the
    /// server doesn't read its heartbeats as replays.
    #[test]
    fn the_service_continues_above_the_portable_run() {
        let profile = temp_counter("profile");
        fs::write(&profile, "57").unwrap();
        let config = profile.with_file_name("NeoDesk Desktop.toml");
        let service = temp_counter("service");
        let option = "neodesk-telemetry-sequence";
        assert_eq!(
            carry(&config, &service, "NeoDesk Desktop", option).unwrap(),
            57
        );
        assert_eq!(next(&service, 0).unwrap(), 58);
        // A profile without numbers leaves the service's counter alone
        let empty = temp_counter("empty").with_file_name("NeoDesk Desktop.toml");
        assert_eq!(
            carry(&empty, &service, "NeoDesk Desktop", option).unwrap(),
            58
        );
    }

    /// An older version counted in the local config only.
    #[test]
    fn the_local_config_of_an_older_version_counts_too() {
        let profile = temp_counter("older");
        let dir = profile.parent().unwrap();
        fs::write(
            dir.join("NeoDesk Desktop_local.toml"),
            "remote_id = \"\"\n\n[options]\nneodesk-telemetry-sequence = \"1674\"\nother = \"9999\"\n",
        )
        .unwrap();
        fs::write(&profile, "12").unwrap();
        assert_eq!(
            last_in_folder(dir, "NeoDesk Desktop", "neodesk-telemetry-sequence"),
            1674
        );
        assert_eq!(
            last_in_folder(dir, "NeoDesk Companion", "neodesk-telemetry-sequence"),
            0
        );
    }

    /// A service that counted further already keeps its number.
    #[test]
    fn raising_never_moves_the_counter_back() {
        let service = temp_counter("ahead");
        fs::write(&service, "900").unwrap();
        assert_eq!(raise(&service, 57).unwrap(), 900);
        assert_eq!(read(&service), 900);
        assert_eq!(raise(&service, 0).unwrap(), 900);
    }

    const CHILD_FILE: &str = "NEODESK_SEQ_TEST_FILE";

    /// Runs in the child processes of
    /// [`two_processes_never_share_a_number`] only.
    #[test]
    fn child_process_takes_numbers() {
        let Ok(file) = std::env::var(CHILD_FILE) else {
            return;
        };
        let numbers = (0..100)
            .map(|_| next(Path::new(&file), 0).unwrap().to_string())
            .collect::<Vec<_>>();
        println!("NUMBERS {}", numbers.join(","));
    }

    #[test]
    fn two_processes_never_share_a_number() {
        let file = temp_counter("processes");
        let exe = std::env::current_exe().unwrap();
        let children = (0..2)
            .map(|_| {
                Command::new(&exe)
                    .args(["--exact", "--nocapture", "--test-threads=1"])
                    .arg(test_name("child_process_takes_numbers"))
                    .env(CHILD_FILE, &file)
                    .output()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        // Run them at the same time, too
        let parallel = (0..2)
            .map(|_| {
                Command::new(&exe)
                    .args(["--exact", "--nocapture", "--test-threads=1"])
                    .arg(test_name("child_process_takes_numbers"))
                    .env(CHILD_FILE, &file)
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let mut outputs = children;
        for child in parallel {
            outputs.push(child.wait_with_output().unwrap());
        }
        let mut seen = HashSet::new();
        for output in outputs {
            assert!(output.status.success());
            let text = String::from_utf8_lossy(&output.stdout);
            // libtest prints the test's name on the same line before it
            let line = text
                .split("NUMBERS ")
                .nth(1)
                .and_then(|rest| rest.lines().next())
                .unwrap_or_else(|| panic!("no numbers from the child: {text}"));
            let numbers = line
                .split(',')
                .map(|n| n.parse::<u64>().unwrap())
                .collect::<Vec<_>>();
            assert!(numbers.windows(2).all(|w| w[0] < w[1]));
            for n in numbers {
                assert!(seen.insert(n), "{n} taken by two processes");
            }
        }
        assert_eq!(seen.len(), 400);
        assert_eq!(read(&file), 400);
    }

    /// The child's test name: its module path inside the crate, which
    /// differs between `rustc --test` of this file and the client's tests.
    fn test_name(name: &str) -> String {
        let module = module_path!();
        match module.split_once("::") {
            Some((_, rest)) => format!("{rest}::{name}"),
            None => format!("tests::{name}"),
        }
    }
}
