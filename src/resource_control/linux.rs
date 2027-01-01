//! Linux drive controls for the installed root service. Udev blocks USB
//! storage interfaces and removes seat access to optical device nodes.
//! A polkit rule also prevents UDisks from mounting optical media on a
//! desktop user's behalf.

use super::{
    usb_id, Backend, OpticalRule, Outcome, UsbRule, UserLimits, COMPLIANT, NONCOMPLIANT,
    UNSUPPORTED,
};

// The disk and usage rules of neodeskapp/neodesk#708 and #709, one file each
#[cfg(target_os = "linux")]
mod bandwidth;
#[cfg(target_os = "linux")]
mod health;
#[cfg(target_os = "linux")]
mod hidden;
#[cfg(target_os = "linux")]
mod programs;
#[cfg(target_os = "linux")]
mod quota;
#[cfg(target_os = "linux")]
mod readonly;
#[cfg(target_os = "linux")]
mod sys;

pub const RULES_FILE: &str = "/etc/udev/rules.d/72-neodesk-resource-control.rules";
/// Each user's slice (user-1000.slice and so on) takes this drop-in
pub const LIMITS_FILE: &str = "/etc/systemd/system/user-.slice.d/72-neodesk-usage-limits.conf";
const LEGACY_RULES_FILE: &str = "/etc/udev/rules.d/80-neodesk-resource-control.rules";
const POLKIT_FILE: &str = "/etc/polkit-1/rules.d/00-neodesk-optical.rules";
const OPTICAL_POLKIT: &str = r#"
polkit.addRule(function(action, subject) {
    var device = action.lookup("device");
    var media = action.lookup("drive.removable.media");
    if (subject.user !== "root" &&
        action.id.indexOf("org.freedesktop.udisks2.") === 0 &&
        ((device && /^\/dev\/sr[0-9]+$/.test(device)) ||
         (media && /(^|,)optical_/.test(media)))) {
        return polkit.Result.NO;
    }
});
"#;

/// What the backend needs from the computer.
pub trait System {
    fn read(&self, path: &str) -> Result<Option<String>, String>;
    fn write(&mut self, path: &str, text: &str) -> Result<(), String>;
    fn remove(&mut self, path: &str) -> Result<(), String>;
    /// udevadm control --reload, then udevadm trigger --action=change for
    /// the USB interfaces and block devices
    fn reload(&mut self, usb: &UsbRule) -> Result<(), String>;
    /// Authorizes again the USB storage interfaces a block took
    fn reconcile_usb(&mut self, rule: &UsbRule, legacy: bool) -> Result<(), String>;
    fn check_optical(&mut self, blocked: bool) -> Result<(), String>;
    /// Whether a disk the system runs from is a USB drive
    fn system_disk_on_usb(&self) -> Result<bool, String>;
    /// Whether the file systems the system runs from sit on dm-crypt
    fn system_disk_encrypted(&self) -> Result<bool, String>;
    /// Whether systemd runs the system, with cgroup v2 (the unified
    /// hierarchy) that user slice limits need
    fn has_systemd(&self) -> bool;
    /// The number of CPUs, which CPUQuota counts in
    fn cpus(&self) -> usize;
    /// systemctl daemon-reload, which applies a changed drop-in to the
    /// slices that run
    fn systemd_reload(&mut self) -> Result<(), String>;
    /// The disk and usage rules, each in a file of its own; the defaults
    /// are a system without them
    fn readonly_disks(&mut self, on: bool) -> Outcome {
        super::NoBackend.readonly_disks(on)
    }
    fn disk_health(&mut self) -> Option<Result<Vec<super::health::Disk>, String>> {
        None
    }
    fn hidden_partitions(&mut self, entries: &[String]) -> Outcome {
        super::NoBackend.hidden_partitions(entries)
    }
    fn bandwidth(&mut self, bps: Option<u64>) -> Outcome {
        super::NoBackend.bandwidth(bps)
    }
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        super::NoBackend.disk_quota(bytes)
    }
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        super::NoBackend.allowed_programs(allowed)
    }
}

/// The drop-in for each user's slice, None for no limits.
pub fn limits_text(limits: &UserLimits, cpus: usize) -> Option<String> {
    if !limits.limits() {
        return None;
    }
    let mut out = String::from(
        "# NeoDesk resource control: each user's CPU and memory, written by NeoDesk\n# from the server's usage limits, removed when they go.\n[Slice]\n",
    );
    if let Some(percent) = limits.cpu_percent {
        // CPUQuota counts one CPU as 100%
        out.push_str(&format!(
            "CPUQuota={}%\n",
            usize::from(percent) * cpus.max(1)
        ));
    }
    if let Some(percent) = limits.memory_percent {
        out.push_str(&format!("MemoryMax={percent}%\n"));
    }
    Some(out)
}

/// The mount points a USB storage block must not take away.
pub const SYSTEM_MOUNTS: [&str; 6] = ["/", "/usr", "/var", "/home", "/boot", "/boot/efi"];

/// The system's mounts in /proc/self/mountinfo, each as its mount point,
/// major:minor and mount source.
pub fn system_mounts(mountinfo: &str) -> Vec<(String, String, String)> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, source) = line.split_once(" - ")?;
            let fields: Vec<_> = mount.split(' ').collect();
            let (dev, point) = (fields.get(2)?, fields.get(4)?.replace("\\040", " "));
            let source = source.split(' ').nth(1)?;
            SYSTEM_MOUNTS
                .contains(&point.as_str())
                .then(|| (point.clone(), dev.to_string(), source.to_owned()))
        })
        .collect()
}

/// Whether the block device `dev` (major:minor) sits on a USB interface,
/// looked up in the sysfs tree at `sys`. A partition counts as its disk
/// and a mapped device (LVM, dm-crypt, RAID) as the devices under it. A
/// device sysfs doesn't know (a file system without one, such as btrfs
/// subvolumes or tmpfs) is no USB drive.
pub fn on_usb(sys: &std::path::Path, dev: &str) -> Result<bool, String> {
    let path = sys.join("dev/block").join(dev);
    match std::fs::canonicalize(&path) {
        Ok(path) => block_dir_on_usb(&path, 0),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

/// Whether the block device `dev` (major:minor) is a dm-crypt mapping
/// (LUKS) or sits on one, as LVM on LUKS does.
pub fn encrypted(sys: &std::path::Path, dev: &str) -> Result<bool, String> {
    let path = sys.join("dev/block").join(dev);
    let path = std::fs::canonicalize(&path).map_err(|err| format!("{}: {err}", path.display()))?;
    block_dir_encrypted(&path, 0)
}

fn block_dir_encrypted(dir: &std::path::Path, depth: u8) -> Result<bool, String> {
    if depth > 8 {
        return Err("The block devices nest too deep".to_owned());
    }
    if std::fs::read_to_string(dir.join("dm/uuid")).map_or(false, |uuid| uuid.starts_with("CRYPT-"))
    {
        return Ok(true);
    }
    let Ok(slaves) = std::fs::read_dir(dir.join("slaves")) else {
        return Ok(false);
    };
    let mut any = false;
    for slave in slaves {
        let slave = slave.map_err(|err| err.to_string())?;
        let slave = std::fs::canonicalize(slave.path()).map_err(|err| err.to_string())?;
        // Every device under a mapping must be encrypted (RAID, LVM over two disks)
        if !block_dir_encrypted(&slave, depth + 1)? {
            return Ok(false);
        }
        any = true;
    }
    Ok(any)
}

fn block_dir_on_usb(dir: &std::path::Path, depth: u8) -> Result<bool, String> {
    if depth > 8 {
        return Err("The block devices nest too deep".to_owned());
    }
    // A partition's directory sits in its disk's
    let disk = if dir.join("partition").exists() {
        dir.parent().unwrap_or(dir)
    } else {
        dir
    };
    if let Ok(slaves) = std::fs::read_dir(disk.join("slaves")) {
        let mut any = false;
        for slave in slaves {
            let slave = slave.map_err(|err| err.to_string())?;
            let slave = std::fs::canonicalize(slave.path()).map_err(|err| err.to_string())?;
            any = true;
            if block_dir_on_usb(&slave, depth + 1)? {
                return Ok(true);
            }
        }
        if any {
            return Ok(false);
        }
    }
    Ok(disk
        .ancestors()
        .any(|dir| dir.join("bInterfaceClass").is_file()))
}

/// The two rules the file holds. The backend gets them one at a time.
pub struct UdevBackend<S: System> {
    pub system: S,
    pub usb: Option<UsbRule>,
    pub optical: Option<OpticalRule>,
    reload_needed: bool,
    legacy: bool,
}

impl<S: System> UdevBackend<S> {
    pub fn new(system: S) -> Self {
        Self {
            system,
            usb: None,
            optical: None,
            reload_needed: false,
            legacy: false,
        }
    }

    /// The rules file for the rules this backend was given.
    pub fn rules_text(&self) -> Option<String> {
        let usb = self.usb.as_ref().filter(|r| r.limits());
        let optical = self.optical.as_ref().filter(|r| r.limits());
        if usb.is_none() && optical.is_none() {
            return None;
        }
        let mut out = String::from(
            "# NeoDesk resource control: written by NeoDesk from the server's rules,\n# removed when they go. Changes here are overwritten.\n",
        );
        if usb.is_some() {
            // The unbind uevent caused by deauthorization must carry the
            // marker too. The udev database otherwise drops the property.
            out.push_str("SUBSYSTEM==\"usb\", ENV{DEVTYPE}==\"usb_interface\", IMPORT{db}=\"NEODESK_USB_BLOCKED\"\n");
        }
        out.push_str("ACTION!=\"add|change\", GOTO=\"neodesk_end\"\n");
        if let Some(rule) = usb {
            out.push_str("SUBSYSTEM!=\"usb\", GOTO=\"neodesk_usb_end\"\nENV{DEVTYPE}!=\"usb_interface\", GOTO=\"neodesk_usb_end\"\nATTR{bInterfaceClass}!=\"08\", GOTO=\"neodesk_usb_end\"\n");
            if rule.storage_policy == "whitelist" {
                for entry in &rule.whitelist {
                    if let Some((vendor, product)) = usb_id(entry) {
                        out.push_str(&format!(
                            "ATTRS{{idVendor}}==\"{vendor:04x}\", ATTRS{{idProduct}}==\"{product:04x}\", ENV{{NEODESK_USB_BLOCKED}}=\"\", GOTO=\"neodesk_usb_end\"\n"
                        ));
                    }
                }
            }
            out.push_str("ATTR{authorized}==\"1\", ENV{NEODESK_USB_BLOCKED}=\"1\", ATTR{authorized}=\"0\"\nLABEL=\"neodesk_usb_end\"\n");
        }
        if optical.is_some() {
            out.push_str("SUBSYSTEM==\"block\", KERNEL==\"sr[0-9]*\", MODE:=\"0000\", TAG-=\"uaccess\", ENV{UDISKS_IGNORE}=\"1\"\n");
            out.push_str("SUBSYSTEM==\"scsi_generic\", ATTRS{type}==\"5\", MODE:=\"0000\", TAG-=\"uaccess\"\n");
        }
        out.push_str("LABEL=\"neodesk_end\"\n");
        Some(out)
    }

    fn set_file(&mut self, path: &str, want: Option<&str>) -> Result<bool, String> {
        if self.system.read(path)?.as_deref() == want {
            return Ok(false);
        }
        match want {
            Some(text) => self.system.write(path, text)?,
            None => self.system.remove(path)?,
        }
        Ok(true)
    }
}

impl<S: System> Backend for UdevBackend<S> {
    // apply() calls usb before optical: the file is written once both are
    // known, on the optical call
    fn usb(&mut self, rule: &UsbRule) -> Outcome {
        self.usb = Some(rule.clone());
        Outcome::new(COMPLIANT, "")
    }

    fn optical(&mut self, rule: &OpticalRule) -> Outcome {
        self.optical = Some(rule.clone());
        Outcome::new(COMPLIANT, "")
    }

    fn system_disk_on_usb(&mut self) -> Result<bool, String> {
        self.system.system_disk_on_usb()
    }

    fn system_disk_encrypted(&mut self) -> Option<Result<bool, String>> {
        Some(self.system.system_disk_encrypted())
    }

    fn user_limits(&mut self, limits: &UserLimits) -> Outcome {
        let text = limits_text(limits, self.system.cpus());
        if text.is_some() && !self.system.has_systemd() {
            return Outcome::new(
                UNSUPPORTED,
                "Usage limits need systemd with cgroup v2 on Linux",
            );
        }
        let result = self
            .set_file(LIMITS_FILE, text.as_deref())
            .and_then(|changed| {
                if changed {
                    self.system.systemd_reload()
                } else {
                    Ok(())
                }
            });
        match result {
            Err(err) => failed(limits.limits(), &err),
            Ok(()) if limits.limits() => {
                Outcome::new(COMPLIANT, "CPU and memory limited for each user by systemd")
            }
            Ok(()) => Outcome::new(COMPLIANT, ""),
        }
    }

    fn readonly_disks(&mut self, on: bool) -> Outcome {
        self.system.readonly_disks(on)
    }
    fn disk_health(&mut self) -> Option<Result<Vec<super::health::Disk>, String>> {
        self.system.disk_health()
    }
    fn hidden_partitions(&mut self, entries: &[String]) -> Outcome {
        self.system.hidden_partitions(entries)
    }
    fn bandwidth(&mut self, bps: Option<u64>) -> Outcome {
        self.system.bandwidth(bps)
    }
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        self.system.disk_quota(bytes)
    }
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        self.system.allowed_programs(allowed)
    }
}

impl<S: System> UdevBackend<S> {
    pub fn prepare(&mut self) -> Result<(), String> {
        let optical = self.optical.as_ref().map_or(false, |rule| rule.limits());
        let rules = self.rules_text();
        let old_rules = self.system.read(LEGACY_RULES_FILE)?;
        let legacy = old_rules.is_some();
        self.legacy |= old_rules
            .as_deref()
            .map_or(false, |rules| rules.contains("ATTR{authorized}=\"0\""));
        self.set_file(POLKIT_FILE, optical.then_some(OPTICAL_POLKIT))?;
        self.reload_needed |= self.set_file(RULES_FILE, rules.as_deref())? | legacy;
        if self.reload_needed {
            if legacy {
                self.system.remove(LEGACY_RULES_FILE)?;
            }
            let usb = self.usb.clone().unwrap_or_default();
            self.system.reload(&usb)?;
            self.reload_needed = false;
        }
        Ok(())
    }

    pub fn check_usb(&mut self) -> Result<(), String> {
        let rule = self.usb.clone().unwrap_or_default();
        let result = self.system.reconcile_usb(&rule, self.legacy);
        self.legacy &= result.is_err();
        self.reload_needed |= result.is_err();
        result
    }

    pub fn check_optical(&mut self) -> Result<(), String> {
        let blocked = self.optical.as_ref().map_or(false, |rule| rule.limits());
        let result = self.system.check_optical(blocked);
        self.reload_needed |= result.is_err();
        result
    }
}

pub fn failed(limits: bool, err: &str) -> Outcome {
    let action = if limits { "enforce" } else { "lift" };
    Outcome::new(
        NONCOMPLIANT,
        format!("Could not {action} the Linux policy: {err}"),
    )
}

/// This computer.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub struct Local {
    // When the rules are removed, the next synthetic uevent can erase
    // NeoDesk's udev properties. Record them before triggering that event.
    blocked: std::collections::BTreeSet<std::ffi::OsString>,
}

#[cfg(target_os = "linux")]
fn usb_interfaces() -> Result<Vec<std::fs::DirEntry>, String> {
    match std::fs::read_dir("/sys/bus/usb/devices") {
        Ok(entries) => Ok(entries
            .flatten()
            .filter(|entry| {
                std::fs::read_to_string(entry.path().join("bInterfaceClass"))
                    .map_or(false, |class| class.trim() == "08")
            })
            .collect()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.to_string()),
    }
}

/// The system's mounts with a block device sysfs knows, as mount point
/// and major:minor.
#[cfg(target_os = "linux")]
fn system_devices() -> Result<Vec<(String, String)>, String> {
    use std::os::unix::fs::MetadataExt;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|err| format!("/proc/self/mountinfo: {err}"))?;
    let known = |dev: &str| std::path::Path::new("/sys/dev/block").join(dev).exists();
    let mut out = Vec::new();
    for (point, dev, source) in system_mounts(&mountinfo) {
        if known(&dev) {
            out.push((point, dev));
            continue;
        }
        // btrfs and others show a device number of their own; the source
        // names the disk then
        if !source.starts_with("/dev/") {
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&source) {
            let rdev = meta.rdev();
            let dev = format!("{}:{}", hbb_common::libc::major(rdev), hbb_common::libc::minor(rdev));
            if known(&dev) {
                out.push((point, dev));
            }
        }
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
fn optical_devices() -> Result<Vec<(std::path::PathBuf, bool)>, String> {
    use std::{fs, io};
    let mut devices = Vec::new();
    for (class, raw) in [
        ("/sys/class/block", false),
        ("/sys/class/scsi_generic", true),
    ] {
        let entries = match fs::read_dir(class) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("{class}: {err}")),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let optical = if raw {
                fs::read_to_string(path.join("device/type"))
                    .map_or(false, |kind| kind.trim() == "5")
            } else {
                entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_prefix("sr"))
                    .map_or(false, |minor| {
                        !minor.is_empty() && minor.bytes().all(|byte| byte.is_ascii_digit())
                    })
            };
            if optical {
                devices.push((path, raw));
            }
        }
    }
    Ok(devices)
}

#[cfg(target_os = "linux")]
fn forbids_usb(rule: &UsbRule, path: &std::path::Path) -> bool {
    use std::fs;
    if !rule.limits() {
        return false;
    }
    if rule.storage_policy != "whitelist" {
        return true;
    }
    let ids = (|| {
        let path = fs::canonicalize(path).ok()?;
        let device = path.parent()?;
        let vendor = fs::read_to_string(device.join("idVendor")).ok()?;
        let product = fs::read_to_string(device.join("idProduct")).ok()?;
        usb_id(&format!("{}:{}", vendor.trim(), product.trim()))
    })();
    !rule
        .whitelist
        .iter()
        .filter_map(|entry| usb_id(entry))
        .any(|entry| Some(entry) == ids)
}

#[cfg(target_os = "linux")]
fn neodesk_blocked(path: &std::path::Path) -> bool {
    std::process::Command::new("/usr/bin/udevadm")
        .args(["info", "--query=property", "--path"])
        .arg(path)
        .output()
        .map_or(false, |info| {
            info.status.success()
                && String::from_utf8_lossy(&info.stdout)
                    .lines()
                    .any(|line| line == "NEODESK_USB_BLOCKED=1")
        })
}

#[cfg(target_os = "linux")]
impl System for Local {
    fn read(&self, path: &str) -> Result<Option<String>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(format!("{path}: {err}")),
        }
    }
    fn write(&mut self, path: &str, text: &str) -> Result<(), String> {
        let path = std::path::Path::new(path);
        let temp = path.with_extension("tmp");
        std::fs::create_dir_all(path.parent().expect("system policy directory"))
            .and_then(|_| std::fs::write(&temp, text))
            .and_then(|_| std::fs::rename(temp, path))
            .map_err(|err| err.to_string())
    }
    fn remove(&mut self, path: &str) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
            _ => {
                // The drop-in directory NeoDesk made goes when it's empty
                if path == LIMITS_FILE {
                    let _ = std::fs::remove_dir(std::path::Path::new(path).parent().unwrap());
                }
                Ok(())
            }
        }
    }
    fn reload(&mut self, usb: &UsbRule) -> Result<(), String> {
        for entry in usb_interfaces()? {
            let path = entry.path();
            let about_to_block = forbids_usb(usb, &path)
                && std::fs::read_to_string(path.join("authorized"))
                    .map_or(false, |value| value.trim() == "1");
            if about_to_block || neodesk_blocked(&path) {
                self.blocked.insert(entry.file_name());
            }
        }
        let udev = |args: &[&str], path: Option<&std::path::Path>| {
            let status = std::process::Command::new("/usr/bin/udevadm")
                .args(args)
                .args(path)
                .status()
                .map_err(|err| format!("udevadm: {err}"))?;
            if !status.success() {
                return Err(format!("udevadm {} ended with {status}", args.join(" ")));
            }
            Ok(())
        };
        udev(&["control", "--reload"], None)?;
        udev(
            &[
                "trigger",
                "--settle",
                "--action=change",
                "--subsystem-match=usb",
            ],
            None,
        )?;
        for (path, _) in optical_devices()? {
            // An add event reapplies the driver's default mode when our
            // MODE rule goes. Change events can leave the node at mode 0000.
            udev(&["trigger", "--settle", "--action=add"], Some(&path))?;
        }
        Ok(())
    }
    fn reconcile_usb(&mut self, rule: &UsbRule, legacy: bool) -> Result<(), String> {
        use std::fs;
        let entries = usb_interfaces()?;
        self.blocked
            .retain(|name| entries.iter().any(|entry| entry.file_name() == *name));
        for entry in entries {
            let path = entry.path();
            let read = |file| fs::read_to_string(path.join(file)).unwrap_or_default();
            let block = forbids_usb(rule, &path);
            match (block, read("authorized").trim()) {
                (true, "1") => {
                    // Udev events can race enumeration. Truthfully report
                    // a failed denial and retry through the same file.
                    return Err("A disallowed USB storage interface is still authorized".to_owned());
                }
                (false, "0") => {
                    let name = entry.file_name();
                    if legacy || self.blocked.contains(&name) || neodesk_blocked(&path) {
                        fs::write(path.join("authorized"), "1")
                            .and_then(|_| {
                                fs::write("/sys/bus/usb/drivers_probe", name.as_encoded_bytes())
                            })
                            .map_err(|err| {
                                format!("Could not restore a USB storage interface: {err}")
                            })?;
                        self.blocked.remove(&name);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn has_systemd(&self) -> bool {
        std::path::Path::new("/run/systemd/system").is_dir()
            && std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").is_file()
    }

    fn cpus(&self) -> usize {
        std::thread::available_parallelism().map_or(1, |n| n.get())
    }

    fn readonly_disks(&mut self, on: bool) -> Outcome {
        readonly::apply(on)
    }
    fn disk_health(&mut self) -> Option<Result<Vec<super::health::Disk>, String>> {
        health::disks()
    }
    fn hidden_partitions(&mut self, entries: &[String]) -> Outcome {
        hidden::apply(entries)
    }
    fn bandwidth(&mut self, bps: Option<u64>) -> Outcome {
        bandwidth::apply(bps)
    }
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        quota::apply(bytes)
    }
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        programs::apply(allowed)
    }

    fn systemd_reload(&mut self) -> Result<(), String> {
        let status = std::process::Command::new("systemctl")
            .arg("daemon-reload")
            .status()
            .map_err(|err| format!("systemctl: {err}"))?;
        if !status.success() {
            return Err(format!("systemctl daemon-reload ended with {status}"));
        }
        Ok(())
    }

    fn system_disk_on_usb(&self) -> Result<bool, String> {
        for (_, dev) in system_devices()? {
            if on_usb(std::path::Path::new("/sys"), &dev)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn system_disk_encrypted(&self) -> Result<bool, String> {
        let mut any = false;
        for (point, dev) in system_devices()? {
            if point.starts_with("/boot") {
                continue;
            }
            any = true;
            if !encrypted(std::path::Path::new("/sys"), &dev)? {
                return Ok(false);
            }
        }
        if !any {
            return Err("The disk of / is not known".to_owned());
        }
        Ok(true)
    }

    fn check_optical(&mut self, blocked: bool) -> Result<(), String> {
        if !blocked {
            return Ok(());
        }
        use std::{fs, os::unix::fs::MetadataExt};
        let mountinfo =
            fs::read_to_string("/proc/self/mountinfo").map_err(|err| err.to_string())?;
        for (device, raw) in optical_devices()? {
            let name = device.file_name().expect("sysfs device name");
            let path = std::path::Path::new("/dev").join(name);
            let meta = match fs::metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.to_string()),
            };
            if meta.mode() & 0o777 != 0 {
                return Err("A desktop user still has optical device access".to_owned());
            }
            if raw {
                continue;
            }
            let devnum = fs::read_to_string(
                std::path::Path::new("/sys/class/block")
                    .join(name)
                    .join("dev"),
            )
            .map_err(|err| err.to_string())?;
            if mountinfo
                .lines()
                .any(|line| line.split_whitespace().nth(2) == Some(devnum.trim()))
            {
                let result = std::process::Command::new("umount")
                    .arg("--all-targets")
                    .arg(&path)
                    .status()
                    .map_err(|err| err.to_string())?;
                if !result.success() {
                    return Err("An optical volume could not be unmounted".to_owned());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, String>,
        calls: Vec<&'static str>,
        no_systemd: bool,
    }

    impl System for Fake {
        fn read(&self, path: &str) -> Result<Option<String>, String> {
            Ok(self.files.get(path).cloned())
        }
        fn write(&mut self, path: &str, text: &str) -> Result<(), String> {
            self.calls.push("write");
            self.files.insert(path.to_owned(), text.to_owned());
            Ok(())
        }
        fn remove(&mut self, path: &str) -> Result<(), String> {
            self.calls.push("remove");
            self.files.remove(path);
            Ok(())
        }
        fn reload(&mut self, _: &UsbRule) -> Result<(), String> {
            self.calls.push("reload");
            Ok(())
        }
        fn reconcile_usb(&mut self, _: &UsbRule, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn check_optical(&mut self, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn system_disk_on_usb(&self) -> Result<bool, String> {
            Ok(false)
        }
        fn system_disk_encrypted(&self) -> Result<bool, String> {
            Ok(false)
        }
        fn has_systemd(&self) -> bool {
            !self.no_systemd
        }
        fn cpus(&self) -> usize {
            4
        }
        fn systemd_reload(&mut self) -> Result<(), String> {
            self.calls.push("daemon-reload");
            Ok(())
        }
    }

    /// A sysfs tree in a temporary directory, removed when dropped. It
    /// links devices as sysfs does, so it and its tests need Unix (this
    /// file also builds for NeoDesk Headless on Windows).
    #[cfg(unix)]
    struct Sysfs(std::path::PathBuf);

    #[cfg(unix)]
    impl Sysfs {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("neodesk-sysfs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        /// A block device at `path` under devices/, with major:minor `dev`
        fn block(&self, path: &str, dev: &str) -> std::path::PathBuf {
            let dir = self.0.join("devices").join(path);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::create_dir_all(self.0.join("dev/block")).unwrap();
            std::os::unix::fs::symlink(&dir, self.0.join("dev/block").join(dev)).unwrap();
            dir
        }
        fn file(&self, path: &str, text: &str) {
            let path = self.0.join("devices").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    #[cfg(unix)]
    impl Drop for Sysfs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn usage_limits_go_into_each_users_slice_and_out_again() {
        let mut b = UdevBackend::new(Fake::default());
        let limits = UserLimits {
            cpu_percent: Some(50),
            memory_percent: Some(60),
        };
        let out = b.user_limits(&limits);
        assert_eq!(out.state, COMPLIANT, "{out:?}");
        let text = &b.system.files[LIMITS_FILE];
        // Half of four CPUs
        assert!(
            text.contains("[Slice]\nCPUQuota=200%\nMemoryMax=60%\n"),
            "{text}"
        );
        assert_eq!(b.system.calls, vec!["write", "daemon-reload"]);
        // The same limits again change nothing
        b.user_limits(&limits);
        assert_eq!(b.system.calls.len(), 2);
        let memory_only = UserLimits {
            cpu_percent: None,
            memory_percent: Some(30),
        };
        b.user_limits(&memory_only);
        let text = &b.system.files[LIMITS_FILE];
        assert!(
            !text.contains("CPUQuota") && text.contains("MemoryMax=30%"),
            "{text}"
        );
        // No limits: the drop-in goes and systemd reloads
        let out = b.user_limits(&UserLimits::default());
        assert_eq!((out.state, out.detail.as_str()), (COMPLIANT, ""));
        assert!(!b.system.files.contains_key(LIMITS_FILE));
        assert!(b.system.calls.ends_with(&["remove", "daemon-reload"]));
        // Nothing to undo: nothing happens
        b.user_limits(&UserLimits::default());
        assert!(b.system.calls.ends_with(&["remove", "daemon-reload"]));

        let mut b = UdevBackend::new(Fake {
            no_systemd: true,
            ..Fake::default()
        });
        assert_eq!(b.user_limits(&limits).state, UNSUPPORTED);
        assert!(b.system.files.is_empty());
        assert_eq!(b.user_limits(&UserLimits::default()).state, COMPLIANT);
    }

    #[test]
    fn the_system_mounts_are_read_from_mountinfo() {
        let mountinfo = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
23 22 0:5 / /dev rw shared:2 - devtmpfs udev rw
24 22 8:17 / /media/stick rw - vfat /dev/sdb1 rw
25 22 0:33 /@home /home rw - btrfs /dev/sda3 rw
26 22 8:1 / /boot/efi rw - vfat /dev/sda1 rw
";
        assert_eq!(
            system_mounts(mountinfo),
            [
                ("/", "259:2", "/dev/nvme0n1p2"),
                ("/home", "0:33", "/dev/sda3"),
                ("/boot/efi", "8:1", "/dev/sda1"),
            ]
            .map(|(a, b, c)| (a.to_owned(), b.to_owned(), c.to_owned()))
            .to_vec()
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_disk_on_a_usb_interface_is_found_through_partitions_and_mapped_devices() {
        let sys = Sysfs::new("usb");
        // An internal NVMe disk with a partition
        let nvme = sys.block("pci0000:00/0000:00:1d.0/nvme/nvme0/nvme0n1", "259:0");
        std::fs::create_dir_all(nvme.join("nvme0n1p2")).unwrap();
        std::fs::write(nvme.join("nvme0n1p2/partition"), "2").unwrap();
        std::os::unix::fs::symlink(nvme.join("nvme0n1p2"), sys.0.join("dev/block/259:2")).unwrap();
        // A disk behind a USB storage interface
        let usb_if = "pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0";
        sys.file(&format!("{usb_if}/bInterfaceClass"), "08\n");
        let sda = sys.block(
            &format!("{usb_if}/host0/target0:0:0/0:0:0:0/block/sda"),
            "8:0",
        );
        std::fs::create_dir_all(sda.join("sda2")).unwrap();
        std::fs::write(sda.join("sda2/partition"), "2").unwrap();
        std::os::unix::fs::symlink(sda.join("sda2"), sys.0.join("dev/block/8:2")).unwrap();
        // dm-crypt on the USB partition, and LVM on the NVMe one
        let crypt = sys.block("virtual/block/dm-0", "253:0");
        std::fs::create_dir_all(crypt.join("slaves")).unwrap();
        std::os::unix::fs::symlink(sda.join("sda2"), crypt.join("slaves/sda2")).unwrap();
        let lvm = sys.block("virtual/block/dm-1", "253:1");
        std::fs::create_dir_all(lvm.join("slaves")).unwrap();
        std::os::unix::fs::symlink(nvme.join("nvme0n1p2"), lvm.join("slaves/nvme0n1p2")).unwrap();

        for (dev, usb) in [
            ("259:0", false),
            ("259:2", false),
            ("253:1", false),
            ("8:0", true),
            ("8:2", true),
            ("253:0", true),
            // btrfs and tmpfs device numbers sysfs doesn't know
            ("0:33", false),
        ] {
            assert_eq!(on_usb(&sys.0, dev), Ok(usb), "{dev}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn luks_is_found_under_lvm_and_every_device_of_a_mapping_must_have_it() {
        let sys = Sysfs::new("crypt");
        let mapping = |name: &str, dev: &str, uuid: &str, slaves: &[&std::path::Path]| {
            let dir = sys.block(&format!("virtual/block/{name}"), dev);
            std::fs::create_dir_all(dir.join("dm")).unwrap();
            std::fs::write(dir.join("dm/uuid"), uuid).unwrap();
            std::fs::create_dir_all(dir.join("slaves")).unwrap();
            for slave in slaves {
                let name = slave.file_name().unwrap();
                std::os::unix::fs::symlink(slave, dir.join("slaves").join(name)).unwrap();
            }
            dir
        };
        let sda = sys.block("pci0000:00/ata1/block/sda", "8:0");
        let sdb = sys.block("pci0000:00/ata2/block/sdb", "8:16");
        let luks = mapping("dm-0", "253:0", "CRYPT-LUKS2-0f1e-luks", &[&sda]);
        // LVM on LUKS, as Ubuntu's installer sets up
        mapping("dm-1", "253:1", "LVM-abc", &[&luks]);
        // A volume group over the LUKS disk and a plain one
        mapping("dm-2", "253:2", "LVM-def", &[&luks, &sdb]);
        mapping("dm-3", "253:3", "LVM-ghi", &[&sdb]);
        for (dev, on) in [
            ("253:0", true),
            ("253:1", true),
            ("253:2", false),
            ("253:3", false),
            ("8:0", false),
        ] {
            assert_eq!(encrypted(&sys.0, dev), Ok(on), "{dev}");
        }
        assert!(
            encrypted(&sys.0, "0:33").is_err(),
            "a device sysfs doesn't know"
        );
    }
    fn rules(backend: &mut UdevBackend<Fake>, usb: &str, list: &[&str], optical: &str) {
        backend.usb(&UsbRule {
            storage_policy: usb.to_owned(),
            whitelist: list.iter().map(|s| s.to_string()).collect(),
        });
        backend.optical(&OpticalRule {
            policy: optical.to_owned(),
        });
        backend.prepare().unwrap();
        backend.check_usb().unwrap();
        backend.check_optical().unwrap();
    }

    /// Runs on a disposable Linux host with udev. If invoked via sudo
    /// and the host has readable optical media, it also checks user access.
    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "changes the udev and polkit rules of the system it runs on"]
    fn real_linux_enforces_and_lifts_drive_rules() {
        for file in [RULES_FILE, LEGACY_RULES_FILE, POLKIT_FILE] {
            assert!(
                !std::path::Path::new(file).exists(),
                "existing NeoDesk policy at {file}"
            );
        }

        let can_read = |user: &str, path: &str| {
            std::process::Command::new("/usr/bin/sudo")
                .args(["-n", "-u", user, "--", "/usr/bin/test", "-r", path])
                .status()
                .unwrap()
                .success()
        };
        let user = std::env::var("SUDO_USER")
            .ok()
            .filter(|user| user != "root");
        let optical: Vec<_> = ["/dev/sr0", "/dev/sg1"]
            .into_iter()
            .filter(|path| user.as_deref().map_or(false, |user| can_read(user, path)))
            .collect();

        struct Lift;
        impl Drop for Lift {
            fn drop(&mut self) {
                crate::resource_control::lift();
            }
        }
        let cleanup = Lift;
        let policy = crate::resource_control::Policy::from_answer(&serde_json::json!({
            "policy": {
                "usb": {"storage_policy": "whitelist", "whitelist": ["0781:5583"]},
                "optical": {"policy": "blocked"},
            },
            "updated_at": "test-version"
        }))
        .unwrap();
        let report = crate::resource_control::run(&policy);
        let verify = std::process::Command::new("/usr/bin/udevadm")
            .args(["verify", RULES_FILE])
            .output()
            .unwrap();
        assert!(
            verify.status.success(),
            "{}",
            String::from_utf8_lossy(&verify.stderr)
        );
        assert_eq!(report["kinds"]["usb"]["state"], COMPLIANT, "{report}");
        assert_eq!(report["kinds"]["optical"]["state"], COMPLIANT, "{report}");
        assert_eq!(report["updated_at"], "test-version");

        for path in &optical {
            assert!(
                !can_read(user.as_deref().unwrap(), path),
                "user can still read {path}"
            );
        }
        drop(cleanup);
        assert!(!std::path::Path::new(RULES_FILE).exists());
        assert!(!std::path::Path::new(POLKIT_FILE).exists());
        for path in &optical {
            assert!(
                can_read(user.as_deref().unwrap(), path),
                "access to {path} was not restored"
            );
        }
        eprintln!("Verified user optical permissions for {optical:?}");
    }

    #[test]
    fn a_usb_block_takes_the_storage_interfaces_and_lists_the_allowed_devices() {
        let mut b = UdevBackend::new(Fake::default());
        rules(
            &mut b,
            "whitelist",
            &["0781:5583", "bad", "046D:C52B"],
            "allowed",
        );
        let text = b.system.files[RULES_FILE].clone();
        assert!(
            text.contains("ATTR{bInterfaceClass}!=\"08\", GOTO=\"neodesk_usb_end\""),
            "{text}"
        );
        assert!(text.contains("ATTRS{idVendor}==\"0781\", ATTRS{idProduct}==\"5583\", ENV{NEODESK_USB_BLOCKED}=\"\", GOTO=\"neodesk_usb_end\""), "{text}");
        assert!(
            text.contains("ATTRS{idVendor}==\"046d\", ATTRS{idProduct}==\"c52b\""),
            "{text}"
        );
        assert!(!text.contains("bad"));
        assert!(text.contains("ATTR{authorized}=\"0\""));
        assert!(!text.contains("sr[0-9]*"));
        assert_eq!(b.system.calls, vec!["write", "reload"]);
    }

    #[test]
    fn the_same_rules_again_change_nothing() {
        let mut b = UdevBackend::new(Fake::default());
        rules(&mut b, "blocked", &[], "blocked");
        let mut again = UdevBackend::new(b.system);
        rules(&mut again, "blocked", &[], "blocked");
        assert_eq!(again.system.calls, vec!["write", "write", "reload"]);
    }

    #[test]
    fn without_a_usb_block_the_interfaces_are_authorized_again_and_the_file_goes() {
        let mut b = UdevBackend::new(Fake::default());
        rules(&mut b, "blocked", &[], "blocked");
        let mut next = UdevBackend::new(b.system);
        rules(&mut next, "allowed", &[], "blocked");
        let text = next.system.files[RULES_FILE].clone();
        assert!(
            !text.contains("authorized") && text.contains("MODE:=\"0000\""),
            "{text}"
        );
        assert_eq!(
            next.system.calls,
            vec!["write", "write", "reload", "write", "reload"]
        );
        let mut last = UdevBackend::new(next.system);
        rules(&mut last, "allowed", &[], "allowed");
        assert!(!last.system.files.contains_key(RULES_FILE));
        assert_eq!(last.system.calls.last(), Some(&"reload"));
        assert!(last.system.calls.ends_with(&["remove", "reload"]));
    }
}
