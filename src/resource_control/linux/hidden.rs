//! Hidden partitions on Linux: a udev rule marks the file system mounted
//! at each listed mount point (by its UUID) with UDISKS_IGNORE, which
//! file managers that use UDisks (GNOME Files, Dolphin) follow. Programs
//! and the terminal can still open the path. The file names the mount point
//! of each file system, so one that is unmounted stays hidden.

use std::{fs, path::Path};

use super::sys;
use crate::resource_control::{
    hidden, readonly, Outcome, COMPLIANT, NONCOMPLIANT, PARTIAL, UNSUPPORTED,
};

pub const RULES_FILE: &str = "/etc/udev/rules.d/72-neodesk-hidden-partitions.rules";

/// The file system hidden for a mount point of the list.
#[derive(Clone, Debug, PartialEq)]
pub struct Hidden {
    point: String,
    uuid: String,
}

/// The line that names a mount point. A path may hold any character, so all
/// but the plain ones are written as %XX.
fn point_line(point: &str) -> String {
    let mut line = String::from("# ");
    for byte in point.bytes() {
        if byte.is_ascii_alphanumeric() || b"/._-".contains(&byte) {
            line.push(byte.into());
        } else {
            line.push_str(&format!("%{byte:02X}"));
        }
    }
    line
}

/// The rules file for these file systems, None for none.
pub fn rules_text(file_systems: &[Hidden]) -> Option<String> {
    if file_systems.is_empty() {
        return None;
    }
    let mut out = String::from(
        "# NeoDesk resource control: partitions hidden from file managers, written\n# by NeoDesk from the server's disk rule, removed when it goes.\n",
    );
    for Hidden { point, uuid } in file_systems {
        out.push_str(&format!(
            "{}\nSUBSYSTEM==\"block\", ENV{{ID_FS_UUID}}==\"{uuid}\", ENV{{UDISKS_IGNORE}}=\"1\"\n",
            point_line(point)
        ));
    }
    Some(out)
}

/// The UUIDs a rules file names.
fn uuids_of(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.split("ENV{ID_FS_UUID}==\"").nth(1))
        .filter_map(|rest| rest.split('"').next())
        .map(str::to_owned)
        .collect()
}

/// The UUID a rules file names for `point`.
fn uuid_for(text: &str, point: &str) -> Option<String> {
    let line = point_line(point);
    let rule = text.lines().skip_while(|l| *l != line).nth(1)?;
    uuids_of(rule).pop().filter(|uuid| valid_uuid(uuid))
}

/// The file systems to hide at `points`. The UUID saved for a point stays
/// while nothing is mounted there, and while udev doesn't name the disk that
/// is. A mounted share has no disk and goes in the list of unknowns.
fn file_systems(
    points: &[String],
    before: &str,
    mounts: &[readonly::Mount],
    mounted: impl Fn(&str) -> Option<String>,
) -> (Vec<Hidden>, Vec<String>) {
    let mut hide = Vec::new();
    let mut unknown = Vec::new();
    for point in points {
        let uuid = mounted(point).or_else(|| {
            if has_share(mounts, point) {
                None
            } else {
                uuid_for(before, point)
            }
        });
        match uuid {
            Some(uuid) => hide.push(Hidden {
                point: point.clone(),
                uuid,
            }),
            None => unknown.push(point.clone()),
        }
    }
    (hide, unknown)
}

/// Whether something is mounted at `point`. A mount that waits for its
/// first use (autofs) is not there yet.
fn is_mounted(mounts: &[readonly::Mount], point: &str) -> bool {
    mounts
        .iter()
        .any(|m| m.point == point && m.fs_type != "autofs")
}

/// Whether what is mounted at `point` has no block device, as a network share
/// (major number 0).
fn has_share(mounts: &[readonly::Mount], point: &str) -> bool {
    mounts
        .iter()
        .rev()
        .find(|m| m.point == point && m.fs_type != "autofs")
        .is_some_and(|m| m.dev.starts_with("0:"))
}

fn valid_uuid(uuid: &str) -> bool {
    !uuid.is_empty()
        && uuid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn trigger(uuid: &str) {
    let _ = sys::udevadm(&[
        "trigger",
        "--settle",
        "--action=change",
        "--subsystem-match=block",
        &format!("--property-match=ID_FS_UUID={uuid}"),
    ]);
}

pub fn apply(entries: &[String]) -> Outcome {
    let mut system: Vec<&str> = super::SYSTEM_MOUNTS.to_vec();
    system.push("/");
    let plan = hidden::linux(entries, &system);
    let before = fs::read_to_string(RULES_FILE).unwrap_or_default();
    let mounts = readonly::mounts(&fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
    let (hide, unknown) = file_systems(&plan.hide, &before, &mounts, |point| {
        let mount = mounts.iter().rev().find(|m| m.point == point)?;
        sys::udev_properties(&format!("/sys/dev/block/{}", mount.dev))
            .into_iter()
            .find(|(key, _)| key == "ID_FS_UUID")
            .map(|(_, value)| value)
            .filter(|uuid| valid_uuid(uuid))
    });
    let (without_id, not_mounted): (Vec<String>, Vec<String>) = unknown
        .into_iter()
        .partition(|point| is_mounted(&mounts, point));
    let hidden_points: Vec<&str> = hide.iter().map(|h| h.point.as_str()).collect();
    let want = rules_text(&hide);
    if want.as_deref().unwrap_or_default() != before {
        let result = match &want {
            Some(text) => fs::write(RULES_FILE, text),
            None if Path::new(RULES_FILE).exists() => fs::remove_file(RULES_FILE),
            None => Ok(()),
        }
        .map_err(|err| format!("{RULES_FILE}: {err}"))
        .and_then(|_| sys::udevadm(&["control", "--reload"]));
        if let Err(err) = result {
            return Outcome::new(
                NONCOMPLIANT,
                format!("Could not hide the partitions: {err}"),
            );
        }
        // Old and new devices take the change at once
        let mut changed = uuids_of(&before);
        changed.extend(hide.iter().map(|h| h.uuid.clone()));
        changed.sort();
        changed.dedup();
        for uuid in changed {
            trigger(&uuid);
        }
    }
    let mut detail = Vec::new();
    if !hidden_points.is_empty() {
        detail.push(format!(
            "{} hidden from file managers",
            hidden_points.join(", ")
        ));
    }
    if !not_mounted.is_empty() {
        detail.push(format!(
            "{} not mounted now, hidden once mounted",
            not_mounted.join(", ")
        ));
    }
    if !without_id.is_empty() {
        detail.push(format!(
            "{} can't be hidden, NeoDesk finds no disk ID for it (network and virtual file systems have none)",
            without_id.join(", ")
        ));
    }
    let left_out = hidden::left_out(&plan, "not a mount point");
    if !left_out.is_empty() {
        detail.push(left_out);
    }
    let state = if plan.hide.is_empty() && plan.refused.is_empty() && plan.ignored.is_empty() {
        COMPLIANT
    } else if hidden_points.is_empty() && not_mounted.is_empty() {
        UNSUPPORTED
    } else if plan.refused.is_empty()
        && plan.ignored.is_empty()
        && not_mounted.is_empty()
        && without_id.is_empty()
    {
        COMPLIANT
    } else {
        PARTIAL
    };
    Outcome::new(state, detail.join(". "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rules_name_each_file_system_and_can_be_read_back() {
        let at = |point: &str, uuid: &str| Hidden {
            point: point.into(),
            uuid: uuid.into(),
        };
        let hide = [
            at("/mnt/data", "0f1e-2d3c"),
            at("/mnt/a b", "a1b2c3d4-0000-1111-2222-333344445555"),
        ];
        let text = rules_text(&hide).unwrap();
        assert!(text.contains(
            "SUBSYSTEM==\"block\", ENV{ID_FS_UUID}==\"0f1e-2d3c\", ENV{UDISKS_IGNORE}=\"1\"\n"
        ));
        assert_eq!(
            uuids_of(&text),
            ["0f1e-2d3c", "a1b2c3d4-0000-1111-2222-333344445555"]
        );
        assert_eq!(rules_text(&[]), None);
        assert!(valid_uuid("0F1E-2D3C"));
        assert!(!valid_uuid("x\", RUN+=\"/bin/sh"));
        // A mount point stays on its comment line
        let odd = rules_text(&[at("/mnt/x\nRUN+=\"y\"\\", "0f1e-2d3c")]).unwrap();
        assert_eq!(odd.lines().filter(|l| !l.starts_with('#')).count(), 1);
        assert!(odd.contains("# /mnt/x%0ARUN%2B%3D%22y%22%5C\n"));
    }

    #[test]
    fn a_file_system_stays_hidden_while_it_is_unmounted() {
        let points = ["/mnt/data".to_owned(), "/mnt/a b".to_owned()];
        let mounted =
            |point: &str| Some(if point == "/mnt/data" { "aaaa" } else { "bbbb" }.to_owned());
        let before = rules_text(&file_systems(&points, "", &[], mounted).0).unwrap();

        let (hide, unknown) = file_systems(&points, &before, &[], |_| None);
        assert_eq!(rules_text(&hide).unwrap(), before);
        assert!(unknown.is_empty());
        // Another file system mounted there takes its place
        let (hide, _) = file_systems(&points[..1], &before, &[], |_| Some("cccc".to_owned()));
        assert_eq!(uuids_of(&rules_text(&hide).unwrap()), ["cccc"]);
        // A point that left the rule is shown again, a new one waits
        let (hide, unknown) = file_systems(&["/mnt/new".to_owned()], &before, &[], |_| None);
        assert!(hide.is_empty());
        assert_eq!(unknown, ["/mnt/new"]);
    }

    #[test]
    fn a_network_drive_counts_as_mounted_and_one_that_waits_does_not() {
        let mounts = readonly::mounts(
            "\
60 22 0:51 / /mnt/nas rw,relatime - nfs4 nas:/export rw
61 22 0:52 / /mnt/later rw,relatime - autofs systemd-1 rw,fd=60
62 22 0:53 / /mnt/used rw,relatime - autofs systemd-1 rw,fd=61
63 62 0:54 / /mnt/used rw,relatime - nfs4 nas:/used rw
",
        );
        assert!(is_mounted(&mounts, "/mnt/nas"));
        assert!(!is_mounted(&mounts, "/mnt/later"));
        assert!(is_mounted(&mounts, "/mnt/used"));
        assert!(!is_mounted(&mounts, "/mnt/other"));

        let points = ["/mnt/nas".to_owned(), "/mnt/later".to_owned()];
        let before = rules_text(&[
            Hidden { point: points[0].clone(), uuid: "aaaa".into() },
            Hidden { point: points[1].clone(), uuid: "bbbb".into() },
        ])
        .unwrap();
        let (hide, unknown) = file_systems(&points, &before, &mounts, |_| None);
        assert_eq!(uuids_of(&rules_text(&hide).unwrap()), ["bbbb"]);
        assert_eq!(unknown, ["/mnt/nas"]);
    }

    #[test]
    fn a_disk_stays_hidden_while_udev_does_not_name_it() {
        let points = ["/mnt/data".to_owned()];
        let before = rules_text(&[Hidden { point: points[0].clone(), uuid: "aaaa".into() }]).unwrap();
        let mounts = readonly::mounts("60 22 8:17 / /mnt/data rw,relatime - ext4 /dev/sdb1 rw\n");
        let (hide, unknown) = file_systems(&points, &before, &mounts, |_| None);
        assert_eq!(uuids_of(&rules_text(&hide).unwrap()), ["aaaa"]);
        assert!(unknown.is_empty());
    }
}
