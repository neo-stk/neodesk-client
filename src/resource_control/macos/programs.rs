//! Allowed programs on macOS: a watcher thread of the root service ends a
//! person's app that isn't on the list right after it starts, first with
//! SIGTERM, then with SIGKILL (see resource_control::programs for what
//! stays).

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use hbb_common::libc;

use crate::resource_control::{
    programs::{self, List},
    Outcome, COMPLIANT, PARTIAL,
};

struct Watcher {
    entries: Vec<String>,
    stop: Arc<AtomicBool>,
}

static WATCHER: Mutex<Option<Watcher>> = Mutex::new(None);

pub fn apply(entries: &[String]) -> Outcome {
    let mut watcher = WATCHER.lock().unwrap_or_else(|err| err.into_inner());
    if watcher.as_ref().map(|w| w.entries.as_slice()) == Some(entries) {
        return Outcome::new(PARTIAL, programs::MACOS_DETAIL);
    }
    if let Some(old) = watcher.take() {
        old.stop.store(true, Ordering::Relaxed);
    }
    if entries.is_empty() {
        return Outcome::new(COMPLIANT, "");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let list = List::new(entries, true);
    // Apps running now stay: only those started from here on count
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let flag = stop.clone();
    std::thread::spawn(move || watch(list, since, flag));
    *watcher = Some(Watcher {
        entries: entries.to_vec(),
        stop,
    });
    Outcome::new(PARTIAL, programs::MACOS_DETAIL)
}

fn pids() -> Vec<i32> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return vec![];
    }
    let mut pids = vec![0i32; count as usize + 64];
    let size = (pids.len() * std::mem::size_of::<i32>()) as i32;
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(n.max(0) as usize);
    pids
}

fn path(pid: i32) -> String {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buffer[..n as usize]).into_owned()
}

/// A process's user and start (seconds since 1970).
fn info(pid: i32) -> Option<(u32, u64)> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then_some((info.pbi_uid, info.pbi_start_tvsec))
}

fn watch(list: List, since: u64, stop: Arc<AtomicBool>) {
    let own = crate::get_app_name();
    let mut ended: BTreeMap<(i32, u64), Instant> = BTreeMap::new();
    while !stop.load(Ordering::Relaxed) {
        let installed = crate::platform::macos::app_link::installed_bundles(&own);
        for pid in pids() {
            let Some((uid, start)) = info(pid) else {
                continue;
            };
            if uid < 501 || start < since {
                continue;
            }
            let path = path(pid);
            // NeoDesk itself stays: the app the person runs, and the copy
            // that runs as root
            if crate::platform::macos::service_copy::is_of_installed(std::path::Path::new(&path), &installed) {
                continue;
            }
            let Some(app) = programs::macos_app(&path) else {
                continue;
            };
            if list.allows(&path, &[programs::file_name(&path), app]) {
                continue;
            }
            let signal = match ended.get(&(pid, start)) {
                None => libc::SIGTERM,
                Some(at) if at.elapsed() > Duration::from_secs(3) => libc::SIGKILL,
                Some(_) => continue,
            };
            hbb_common::log::info!(
                "resource control: {path} ({pid}) is not an allowed program, ending it"
            );
            unsafe { libc::kill(pid, signal) };
            ended.entry((pid, start)).or_insert_with(Instant::now);
        }
        ended.retain(|(pid, start), _| info(*pid).map_or(false, |(_, s)| s == *start));
        std::thread::sleep(Duration::from_millis(programs::INTERVAL_MS));
    }
}
