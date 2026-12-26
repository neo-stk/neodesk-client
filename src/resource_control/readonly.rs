//! The disk rule's **Make disks read-only**, for removable and external
//! disks: USB drives, SD cards and disks that say they are removable. The
//! disks the system runs from always stay writable, and so do internal
//! disks: a read-only system or home disk makes the computer unusable.
//!
//! Linux: a udev rule sets each such disk and its partitions read-only in
//! the kernel as it appears (`blockdev --setro`), the service does the same
//! for the disks there already and remounts their file systems read-only.
//! A file system that is busy writing stays as it is until it is plugged
//! in again, and the report says so. Windows: the Removable Disks policy
//! "Deny write access".
//!
//! Standard library only, so `rustc --test` runs this file on its own.

pub const UDEV_FILE: &str = "/etc/udev/rules.d/72-neodesk-readonly-disks.rules";
/// The disks NeoDesk set read-only and the mounts it made read-only, one
/// per line (`dev <name>` and `mount <point>`); in /run, as the kernel
/// forgets both at a restart too.
pub const STATE_FILE: &str = "/run/neodesk-readonly-disks";

/// The udev property that marks a disk NeoDesk made read-only.
pub const MARK: &str = "NEODESK_READONLY";

/// The udev rule that sets removable and external disks read-only as they
/// appear, with `blockdev` at the path this system has it. One that is
/// read-only already gets no mark, so it stays that way without the rule.
pub fn udev_rule(blockdev: &str) -> String {
    format!(
        "# NeoDesk resource control: removable and external disks read-only, written\n\
# by NeoDesk from the server's disk rule, removed when it goes.\n\
ACTION!=\"add|change\", GOTO=\"neodesk_ro_end\"\n\
SUBSYSTEM!=\"block\", GOTO=\"neodesk_ro_end\"\n\
ENV{{DEVTYPE}}!=\"disk|partition\", GOTO=\"neodesk_ro_end\"\n\
KERNEL==\"loop*|ram*|zram*|dm-*|md*|sr*|nbd*\", GOTO=\"neodesk_ro_end\"\n\
ATTRS{{removable}}==\"1\", GOTO=\"neodesk_ro_set\"\n\
ENV{{ID_BUS}}==\"usb\", GOTO=\"neodesk_ro_set\"\n\
SUBSYSTEMS==\"usb\", GOTO=\"neodesk_ro_set\"\n\
SUBSYSTEMS==\"mmc\", ATTRS{{type}}==\"SD\", GOTO=\"neodesk_ro_set\"\n\
GOTO=\"neodesk_ro_end\"\n\
LABEL=\"neodesk_ro_set\"\n\
IMPORT{{db}}=\"{MARK}\"\n\
ENV{{{MARK}}}!=\"1\", ATTR{{ro}}==\"1\", GOTO=\"neodesk_ro_end\"\n\
ENV{{{MARK}}}=\"1\", RUN+=\"{blockdev} --setro $devnode\"\n\
LABEL=\"neodesk_ro_end\"\n"
    )
}

/// Whether a disk is removable or external, from what sysfs says about it:
/// its `removable` flag, whether it sits on a USB interface, and whether
/// it is an SD card (an MMC device of type SD; eMMC is internal).
pub fn external(removable: bool, on_usb: bool, sd_card: bool) -> bool {
    removable || on_usb || sd_card
}

/// A mount of /proc/self/mountinfo: its point, major:minor, file system
/// type, and whether it is mounted read-write.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub point: String,
    pub dev: String,
    pub fs_type: String,
    pub rw: bool,
}

pub fn mounts(mountinfo: &str) -> Vec<Mount> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, source) = line.split_once(" - ")?;
            let fields: Vec<_> = mount.split(' ').collect();
            let point = fields.get(4)?.replace("\\040", " ");
            let options = fields.get(5)?;
            Some(Mount {
                point,
                dev: fields.get(2)?.to_string(),
                fs_type: source.split(' ').next()?.to_owned(),
                rw: options.split(',').any(|option| option == "rw"),
            })
        })
        .collect()
}

/// What the service keeps in STATE_FILE.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub devs: Vec<String>,
    pub mounts: Vec<String>,
}

impl State {
    pub fn parse(text: &str) -> Self {
        let mut state = Self::default();
        for line in text.lines() {
            match line.split_once(' ') {
                Some(("dev", name)) => state.devs.push(name.to_owned()),
                Some(("mount", point)) => state.mounts.push(point.to_owned()),
                _ => {}
            }
        }
        state
    }

    pub fn text(&self) -> String {
        let mut out = String::new();
        for dev in &self.devs {
            out.push_str(&format!("dev {dev}\n"));
        }
        for point in &self.mounts {
            out.push_str(&format!("mount {point}\n"));
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.devs.is_empty() && self.mounts.is_empty()
    }
}

pub const LINUX_DETAIL: &str = "Removable disks are read-only, internal ones stay writable";
pub const MACOS_DETAIL: &str =
    "Volumes of removable and external disks are mounted read-only, internal ones stay writable";
pub const WINDOWS_DETAIL: &str = "Removable disks are read-only, internal ones stay writable";
pub const SYSTEM_DISK_EXTERNAL: &str = "The system runs from a USB or removable disk, which must stay writable, so disks stay writable";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_udev_rule_marks_and_sets_removable_disks_read_only() {
        let rule = udev_rule("/usr/sbin/blockdev");
        assert!(
            rule.contains(
                "ENV{NEODESK_READONLY}=\"1\", RUN+=\"/usr/sbin/blockdev --setro $devnode\""
            ),
            "{rule}"
        );
        assert!(rule.contains("ATTRS{removable}==\"1\", GOTO=\"neodesk_ro_set\""));
        assert!(rule.contains("SUBSYSTEMS==\"mmc\", ATTRS{type}==\"SD\""));
        // Mapped, loop and optical devices are left out, and every path
        // that isn't removable or external jumps past the setting line
        assert!(rule
            .contains("KERNEL==\"loop*|ram*|zram*|dm-*|md*|sr*|nbd*\", GOTO=\"neodesk_ro_end\""));
        let set_at = rule.find("LABEL=\"neodesk_ro_set\"").unwrap();
        assert!(
            rule[..set_at]
                .trim_end()
                .ends_with("GOTO=\"neodesk_ro_end\""),
            "{rule}"
        );
        assert_eq!(rule.matches("LABEL=").count(), 2);
    }

    #[test]
    fn only_removable_and_external_disks_count() {
        assert!(external(true, false, false));
        assert!(external(false, true, false));
        assert!(external(false, false, true));
        assert!(!external(false, false, false));
    }

    #[test]
    fn mounts_say_whether_they_are_writable() {
        let mountinfo = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
24 22 8:17 / /media/user/MY\\040STICK rw,nosuid - vfat /dev/sdb1 rw
25 22 8:18 / /mnt/ro ro,relatime - ext4 /dev/sdb2 ro
";
        assert_eq!(
            mounts(mountinfo),
            vec![
                Mount {
                    point: "/".into(),
                    dev: "259:2".into(),
                    fs_type: "ext4".into(),
                    rw: true
                },
                Mount {
                    point: "/media/user/MY STICK".into(),
                    dev: "8:17".into(),
                    fs_type: "vfat".into(),
                    rw: true
                },
                Mount {
                    point: "/mnt/ro".into(),
                    dev: "8:18".into(),
                    fs_type: "ext4".into(),
                    rw: false
                },
            ]
        );
    }

    #[test]
    fn the_state_survives_a_round_trip() {
        let state = State {
            devs: vec!["sdb".into(), "sdb1".into()],
            mounts: vec!["/media/user/MY STICK".into()],
        };
        assert_eq!(State::parse(&state.text()), state);
        assert!(State::parse("").is_empty());
        assert_eq!(State::parse("junk\ndev sdc\n").devs, vec!["sdc"]);
    }
}
