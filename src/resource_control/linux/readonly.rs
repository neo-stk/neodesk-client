//! Read-only removable and external disks on Linux (see
//! resource_control::readonly for what counts and why).

use std::{fs, path::Path};

use super::sys;
use crate::resource_control::{
    readonly::{self as plan, State},
    Outcome, COMPLIANT, NONCOMPLIANT, PARTIAL, UNSUPPORTED,
};

/// BLKROSET, _IO(0x12, 93)
const BLKROSET: u64 = 0x125d;

/// A disk of /sys/block and its partitions, as name and major:minor.
struct Disk {
    devices: Vec<(String, String)>,
    external: bool,
}

fn read(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

fn disks() -> Result<Vec<Disk>, String> {
    let entries = fs::read_dir("/sys/block").map_err(|err| format!("/sys/block: {err}"))?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ["loop", "ram", "zram", "dm-", "md", "sr", "nbd"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let dir = entry.path();
        let dev = read(&dir.join("dev"));
        let removable = read(&dir.join("removable")) == "1";
        // An MMC device of type SD is a card; eMMC is internal
        let sd_card = read(&dir.join("device/type")) == "SD";
        let on_usb = super::on_usb(Path::new("/sys"), &dev).unwrap_or(false);
        let mut devices = vec![(name.clone(), dev)];
        if let Ok(parts) = fs::read_dir(&dir) {
            for part in parts.flatten() {
                if part.path().join("partition").is_file() {
                    devices.push((
                        part.file_name().to_string_lossy().into_owned(),
                        read(&part.path().join("dev")),
                    ));
                }
            }
        }
        out.push(Disk {
            devices,
            external: removable || on_usb || sd_card,
        });
    }
    Ok(out)
}

fn set_ro(name: &str, ro: bool) -> Result<(), String> {
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
    let path = Path::new("/dev").join(name);
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(hbb_common::libc::O_NONBLOCK)
        .open(&path)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    let flag: hbb_common::libc::c_int = ro.into();
    let result = unsafe { hbb_common::libc::ioctl(file.as_raw_fd(), BLKROSET as _, &flag) };
    if result != 0 {
        return Err(format!(
            "{}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn is_ro(name: &str) -> bool {
    read(&Path::new("/sys/class/block").join(name).join("ro")) == "1"
}

fn load() -> State {
    State::parse(&fs::read_to_string(plan::STATE_FILE).unwrap_or_default())
}

fn save(state: &State) -> Result<(), String> {
    if state.is_empty() {
        return match fs::remove_file(plan::STATE_FILE) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
            _ => Ok(()),
        };
    }
    fs::write(plan::STATE_FILE, state.text()).map_err(|err| err.to_string())
}

fn mounts() -> Vec<plan::Mount> {
    plan::mounts(&fs::read_to_string("/proc/self/mountinfo").unwrap_or_default())
}

fn remount(point: &str, mode: &str) -> Result<(), String> {
    sys::run(
        sys::find(&["/usr/bin/mount", "/bin/mount"]).unwrap_or("mount"),
        &["-o", &format!("remount,{mode}"), point],
        None,
        std::time::Duration::from_secs(60),
    )
    .map(|_| ())
}

/// Whether a disk the system runs from is removable or external.
fn system_disk_external(disks: &[Disk]) -> Result<bool, String> {
    for (_, dev) in super::system_devices()? {
        if super::on_usb(Path::new("/sys"), &dev)? {
            return Ok(true);
        }
        if disks
            .iter()
            .any(|disk| disk.external && disk.devices.iter().any(|(_, d)| *d == dev))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn apply(on: bool) -> Outcome {
    let result = if on {
        enforce()
    } else {
        lift().map(|_| Outcome::new(COMPLIANT, ""))
    };
    result.unwrap_or_else(|err| {
        Outcome::new(
            NONCOMPLIANT,
            format!(
                "Could not {} read-only disks: {err}",
                if on { "enforce" } else { "lift" }
            ),
        )
    })
}

fn enforce() -> Result<Outcome, String> {
    let disks = disks()?;
    if system_disk_external(&disks)? {
        lift()?;
        return Ok(Outcome::new(UNSUPPORTED, plan::SYSTEM_DISK_EXTERNAL));
    }
    let Some(blockdev) = sys::find(&[
        "/usr/sbin/blockdev",
        "/sbin/blockdev",
        "/usr/bin/blockdev",
        "/bin/blockdev",
    ]) else {
        return Ok(Outcome::new(
            UNSUPPORTED,
            "Read-only disks need blockdev (util-linux)",
        ));
    };
    let rule = plan::udev_rule(blockdev);
    if fs::read_to_string(plan::UDEV_FILE).ok().as_deref() != Some(rule.as_str()) {
        fs::write(plan::UDEV_FILE, &rule).map_err(|err| format!("{}: {err}", plan::UDEV_FILE))?;
        sys::udevadm(&["control", "--reload"])?;
    }
    let mut state = load();
    // A disk that is gone or writable again isn't one NeoDesk set
    state.devs.retain(|name| is_ro(name));
    let mut external = Vec::new();
    for disk in disks.iter().filter(|disk| disk.external) {
        for (name, dev) in &disk.devices {
            external.push(dev.clone());
            if !is_ro(name) {
                // Saved first: later it looks like one that was read-only
                // before the rule
                state.devs.push(name.clone());
                save(&state)?;
                set_ro(name, true)?;
            }
        }
    }
    // File systems mounted read-write before: read-only now, unless busy
    let mut busy = 0;
    for mount in mounts() {
        if !mount.rw || !external.contains(&mount.dev) {
            continue;
        }
        match remount(&mount.point, "ro") {
            Ok(()) => {
                if !state.mounts.contains(&mount.point) {
                    state.mounts.push(mount.point)
                }
            }
            Err(err) => {
                hbb_common::log::warn!("resource control: {} stays writable: {err}", mount.point);
                busy += 1;
            }
        }
    }
    save(&state)?;
    Ok(if busy > 0 {
        Outcome::new(
            PARTIAL,
            format!(
                "Removable disks are read-only, but {} in use {} writable until {} plugged in again",
                if busy == 1 { "1 drive".to_owned() } else { format!("{busy} drives") },
                if busy == 1 { "stays" } else { "stay" },
                if busy == 1 { "it is" } else { "they are" },
            ),
        )
    } else {
        Outcome::new(COMPLIANT, plan::LINUX_DETAIL)
    })
}

fn lift() -> Result<(), String> {
    let had_rule = Path::new(plan::UDEV_FILE).exists();
    let state = load();
    if !had_rule && state.is_empty() {
        return Ok(());
    }
    if had_rule {
        fs::remove_file(plan::UDEV_FILE).map_err(|err| format!("{}: {err}", plan::UDEV_FILE))?;
        sys::udevadm(&["control", "--reload"])?;
    }
    let mut released = Vec::new();
    for disk in disks()? {
        let mut disk_released = false;
        for (name, dev) in &disk.devices {
            let sys_path = format!("/sys/class/block/{name}");
            let marked = sys::udev_properties(&sys_path)
                .iter()
                .any(|(key, value)| key == plan::MARK && value == "1");
            if !(state.devs.contains(name) || marked) {
                // A partition was read-only only with its disk, which comes first
                if disk_released && !is_ro(name) {
                    released.push(dev.clone());
                }
                continue;
            }
            disk_released = true;
            if is_ro(name) {
                set_ro(name, false)?;
            }
            released.push(dev.clone());
            if marked {
                // Without the rule the event drops the mark
                let _ = sys::udevadm(&["trigger", "--action=change", &sys_path]);
            }
        }
    }
    for mount in mounts() {
        let ours = state.mounts.contains(&mount.point)
            || (released.contains(&mount.dev)
                && (mount.point.starts_with("/media/") || mount.point.starts_with("/run/media/")));
        if ours && !mount.rw {
            if let Err(err) = remount(&mount.point, "rw") {
                hbb_common::log::warn!("resource control: {} stays read-only: {err}", mount.point);
            }
        }
    }
    save(&State::default())
}
