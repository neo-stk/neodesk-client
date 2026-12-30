//! systemd's part in a Headless update: the temporary unit of the watcher
//! and the state of the service it watches.

use super::{
    disk::{self, remove, sync_dir, write_durable},
    judge::Service,
    trial::Place,
};
use hbb_common::{anyhow::Context, bail, log, ResultType};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const SERVICE: &str = "neodesk.service";
pub(crate) const WATCHER: &str = "neodesk-update-verify.service";
/// The argument the watcher's program gets.
pub(crate) const WATCH_ARG: &str = "--update-verify";

fn watcher_unit(place: &Place) -> PathBuf {
    place.units.join(WATCHER)
}

/// What `systemctl enable` makes. Made here, so it is on the disk before the
/// new program is in place.
fn watcher_link(place: &Place) -> PathBuf {
    place.units.join("multi-user.target.wants").join(WATCHER)
}

/// `Restart=always`: whatever ends the watcher, a judge comes back until the
/// verdict. Once that is there its program is gone, and nothing starts any more.
fn watcher_text(place: &Place) -> String {
    format!(
        "# Temporary: watches whether the new version of NeoDesk Headless works, and\n\
         # brings the one before back if not. It removes itself.\n\
         [Unit]\n\
         Description=NeoDesk Headless update check\n\
         ConditionPathExists={0}\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={0} {WATCH_ARG}\n\
         Restart=always\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        place.old_bin().display()
    )
}

pub(crate) fn systemctl(args: &[&str]) -> ResultType<String> {
    let done = Command::new("systemctl")
        .args(args)
        .output()
        .context("systemctl doesn't start")?;
    if !done.status.success() {
        bail!(
            "systemctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&done.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&done.stdout).into_owned())
}

pub(crate) fn reload() -> ResultType<()> {
    systemctl(&["daemon-reload"]).map(|_| ())
}

/// Gives `file` the name of the program. The service goes on with the old one
/// until it is restarted.
pub(crate) fn put_in_place(place: &Place, file: &Path) -> ResultType<()> {
    disk::rename_durable(file, &place.bin)
}

pub(crate) fn restart() -> ResultType<()> {
    systemctl(&["restart", SERVICE]).map(|_| ())
}

pub(crate) fn stop_watcher() {
    let _ = systemctl(&["stop", WATCHER]);
}

/// Installs, enables and starts the watcher, all of it on the disk before
/// this returns.
pub(crate) fn install_watcher(place: &Place) -> ResultType<()> {
    write_durable(&watcher_unit(place), watcher_text(place).as_bytes(), 0o644)?;
    let link = watcher_link(place);
    let wants = place.units.join("multi-user.target.wants");
    fs::create_dir_all(&wants)?;
    remove(&link)?;
    std::os::unix::fs::symlink(watcher_unit(place), &link)?;
    sync_dir(&wants)?;
    sync_dir(&place.units)?;
    reload()?;
    start_watcher()
}

pub(crate) fn start_watcher() -> ResultType<()> {
    systemctl(&["start", WATCHER]).map(|_| ())
}

/// Whether a boot starts the watcher, and its program is there.
pub(crate) fn watcher_installed(place: &Place) -> bool {
    watcher_unit(place).is_file() && watcher_link(place).exists() && place.old_bin().is_file()
}

/// Whether a finished or interrupted update left something.
pub(crate) fn has_leftovers(place: &Place) -> bool {
    [watcher_link(place), watcher_unit(place), place.stage()]
        .iter()
        .any(|path| fs::symlink_metadata(path).is_ok())
}

/// Removes the watcher and the stage with its program, the backup. A running
/// watcher may do that to itself. The link goes first: what is left after a power
/// loss is a unit nothing starts.
pub(crate) fn remove_watcher(place: &Place) -> ResultType<()> {
    let (link, unit) = (watcher_link(place), watcher_unit(place));
    let there = |path: &PathBuf| fs::symlink_metadata(path).is_ok();
    if there(&link) || there(&unit) {
        remove(&link)?;
        remove(&unit)?;
        sync_dir(&place.units)?;
        if let Err(err) = reload() {
            log::warn!("{err}");
        }
    }
    remove(&place.stage())
}

/// The service as systemd sees it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    active: String,
    sub: String,
    pid: u32,
    restarts: u32,
    job: bool,
    result: String,
    /// How the main process ended: 1 by itself, 2 by a signal, 0 when systemd
    /// knows of none
    ended: u32,
    /// Its exit code, or the signal
    status: i32,
    enabled: String,
}

fn parse(shown: &str) -> Seen {
    let mut seen = Seen::default();
    for line in shown.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "ActiveState" => seen.active = value.to_owned(),
            "SubState" => seen.sub = value.to_owned(),
            "MainPID" => seen.pid = value.parse().unwrap_or(0),
            "NRestarts" => seen.restarts = value.parse().unwrap_or(0),
            // Left out while there is none, 0 on some versions
            "Job" => seen.job = !matches!(value, "" | "0"),
            "Result" => seen.result = value.to_owned(),
            "ExecMainCode" => seen.ended = value.parse().unwrap_or(0),
            "ExecMainStatus" => seen.status = value.parse().unwrap_or(0),
            "UnitFileState" => seen.enabled = value.to_owned(),
            _ => {}
        }
    }
    seen
}

/// Whether process `pid` runs the file that is at `BIN` now. A program that
/// was replaced goes on under its old file.
pub(crate) fn runs_bin(place: &Place, pid: u32) -> bool {
    let live = disk::id(&place.bin);
    pid > 0 && live.is_some() && live == disk::id(Path::new(&format!("/proc/{pid}/exe")))
}

/// The service, how often systemd restarted it, and whether it still runs
/// another program than `BIN`.
pub(crate) fn service(place: &Place) -> ResultType<(Service, u32, bool)> {
    let seen = parse(&systemctl(&[
        "show",
        SERVICE,
        "--property=ActiveState,SubState,MainPID,NRestarts,Job,Result,ExecMainCode,ExecMainStatus,UnitFileState",
    ])?);
    let outdated = seen.active == "active" && seen.pid > 0 && !runs_bin(place, seen.pid);
    Ok((stands(&seen, outdated), seen.restarts, outdated))
}

fn stands(seen: &Seen, outdated: bool) -> Service {
    match seen.active.as_str() {
        "active" if outdated => Service::Starting,
        "active" => Service::Up,
        // Between two starts of a service that ended
        "activating" if seen.sub == "auto-restart" => Service::Down,
        "activating" | "reloading" => Service::Starting,
        _ if seen.job => Service::Starting,
        _ if was_stopped(seen) => Service::Stopped,
        _ => Service::Down,
    }
}

/// Whether an administrator stopped the service. A new version that ends by
/// itself with status 0 is `inactive` as well, and that one has to go back, so
/// only a sure sign counts.
fn was_stopped(seen: &Seen) -> bool {
    // It didn't end in time after a stop, so systemd killed it. Nothing else
    // has a time limit in this unit
    if seen.active == "failed" && seen.result == "timeout" {
        return true;
    }
    if seen.active != "inactive" || seen.sub != "dead" {
        return false;
    }
    // The service ends by SIGTERM only when it is told to
    // (device_audit::stop_on_sigterm)
    let told = seen.ended == 2 && seen.status == hbb_common::libc::SIGTERM;
    // After a crash systemd starts it again, or it is `failed`: here somebody
    // stopped it in between
    let between_starts = matches!(
        seen.result.as_str(),
        "exit-code" | "signal" | "core-dump" | "timeout" | "watchdog"
    );
    // systemd forgets how a disabled service ended, and no boot starts it
    let disabled = seen.enabled == "disabled" && seen.ended == 0;
    told || between_starts || disabled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watcher_that_ends_before_the_verdict_comes_back() {
        let unit = watcher_text(&Place::system());
        for line in [
            "Restart=always",
            "StartLimitIntervalSec=0",
            "ExecStart=/usr/bin/.neodesk-update/old/neodesk --update-verify",
            "ConditionPathExists=/usr/bin/.neodesk-update/old/neodesk",
        ] {
            assert!(unit.lines().any(|found| found == line), "{line}\n{unit}");
        }
    }

    #[test]
    fn a_crash_loop_is_down_and_a_queued_start_is_not() {
        let of = |shown: &str| stands(&parse(shown), false);
        assert_eq!(of("ActiveState=active\nSubState=running\nMainPID=7\nNRestarts=0\n"), Service::Up);
        assert_eq!(of("ActiveState=activating\nSubState=auto-restart\nNRestarts=2\n"), Service::Down);
        assert_eq!(of("ActiveState=inactive\nSubState=dead\nJob=412\n"), Service::Starting);
        assert_eq!(of("ActiveState=inactive\nSubState=dead\nJob=\n"), Service::Down);
        assert_eq!(of("ActiveState=failed\nSubState=failed\n"), Service::Down);
        assert_eq!(parse("NRestarts=2\nMainPID=31\n").restarts, 2);
    }

    /// What systemd 255 shows in each case.
    #[test]
    fn a_stop_is_told_from_a_service_that_ended_by_itself() {
        let of = |active: &str, result: &str, code: u32, status: i32, enabled: &str| {
            stands(
                &parse(&format!(
                    "Result={result}\nExecMainCode={code}\nExecMainStatus={status}\n{active}\nUnitFileState={enabled}\nJob=\n"
                )),
                false,
            )
        };
        let dead = "ActiveState=inactive\nSubState=dead";
        assert_eq!(of(dead, "success", 2, 15, "enabled"), Service::Stopped, "systemctl stop");
        assert_eq!(of(dead, "exit-code", 1, 3, "enabled"), Service::Stopped, "between two starts");
        assert_eq!(of(dead, "success", 0, 0, "disabled"), Service::Stopped, "disable --now");
        assert_eq!(of(dead, "success", 1, 0, "enabled"), Service::Down, "ended by itself");
        assert_eq!(of(dead, "success", 0, 0, "enabled"), Service::Down, "never started");
        let failed = "ActiveState=failed\nSubState=failed";
        assert_eq!(of(failed, "exit-code", 1, 3, "enabled"), Service::Down);
        assert_eq!(of(failed, "timeout", 2, 9, "enabled"), Service::Stopped, "a stop it hung in");
        let again = "ActiveState=activating\nSubState=auto-restart";
        assert_eq!(of(again, "signal", 2, 9, "enabled"), Service::Down);
    }
}
