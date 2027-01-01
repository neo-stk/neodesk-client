//! Disk health (S.M.A.R.T.) for the disk rule's **Watch disk health**:
//! what each system says about its disks, read into one list, and the
//! report an admin reads. NeoDesk only watches: a failing disk makes the
//! rule "not followed" with the disk's name, so the console's summary
//! shows the device as needing attention.
//!
//! Standard library only, so `rustc --test` runs this file on its own.

/// One disk's health as the system reports it.
#[derive(Clone, Debug, PartialEq)]
pub enum Health {
    Good,
    /// The disk predicts or reports a failure; the text says what
    Failing(String),
    /// The disk doesn't report its health (virtual disks, USB adapters)
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Disk {
    pub name: String,
    pub health: Health,
}

/// The report's state and reason for the disks: (failing, detail).
/// `None` for failing means no disk reports its health at all.
pub fn summary(disks: &[Disk]) -> (Option<bool>, String) {
    let failing: Vec<_> = disks
        .iter()
        .filter_map(|disk| match &disk.health {
            Health::Failing(why) if why.is_empty() => Some(disk.name.clone()),
            Health::Failing(why) => Some(format!("{} ({why})", disk.name)),
            _ => None,
        })
        .collect();
    let good = disks.iter().filter(|d| d.health == Health::Good).count();
    let unknown = disks.iter().filter(|d| d.health == Health::Unknown).count();
    if !failing.is_empty() {
        let mut detail = format!(
            "{} {} failing: {}",
            if failing.len() == 1 {
                "A disk"
            } else {
                "Disks"
            },
            if failing.len() == 1 { "is" } else { "are" },
            failing.join(", ")
        );
        if good > 0 {
            detail.push_str(&format!(". {} healthy", disks_word(good)));
        }
        return (Some(true), detail);
    }
    if good == 0 {
        return (
            None,
            if disks.is_empty() {
                "The system lists no disks to check".to_owned()
            } else {
                format!(
                    "{} no health (S.M.A.R.T.), as virtual disks and many USB adapters don't",
                    if unknown == 1 {
                        "The disk here reports".to_owned()
                    } else {
                        format!("The {unknown} disks here report")
                    }
                )
            },
        );
    }
    let mut detail = format!("{} healthy", disks_word(good));
    if unknown > 0 {
        detail.push_str(&format!(", {unknown} more without health data"));
    }
    (Some(false), detail)
}

fn disks_word(n: usize) -> String {
    if n == 1 {
        "1 disk".to_owned()
    } else {
        format!("{n} disks")
    }
}

/// Linux: the answer of `smartctl --json -H <device>`. smartctl sets bit 3
/// of its exit status for a failing disk and answers `smart_status.passed`;
/// a disk without S.M.A.R.T. has no `smart_status`.
pub fn smartctl(name: &str, json: &str) -> Disk {
    // A small search instead of a JSON parser keeps this file std-only:
    // the fields are unique in smartctl's answer.
    let passed = json
        .find("\"smart_status\"")
        .and_then(|at| json[at..].find("\"passed\"").map(|p| at + p))
        .map(|at| {
            json[at + "\"passed\"".len()..]
                .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
                .starts_with("true")
        });
    Disk {
        name: name.to_owned(),
        health: match passed {
            Some(true) => Health::Good,
            Some(false) => Health::Failing("S.M.A.R.T. overall health test failed".to_owned()),
            None => Health::Unknown,
        },
    }
}

/// macOS: `diskutil info -plist <disk>`, whose SMARTStatus is Verified,
/// Failing or Not Supported.
pub fn diskutil(name: &str, plist: &str) -> Disk {
    let status = plist_string(plist, "SMARTStatus").unwrap_or_default();
    Disk {
        name: name.to_owned(),
        health: match status.as_str() {
            "Verified" => Health::Good,
            "Failing" => Health::Failing("S.M.A.R.T. status Failing".to_owned()),
            _ => Health::Unknown,
        },
    }
}

/// The string value of `key` in a plist, as diskutil writes them.
pub fn plist_string(plist: &str, key: &str) -> Option<String> {
    let at = plist.find(&format!("<key>{key}</key>"))?;
    let rest = &plist[at..];
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")?;
    // The next value must be this key's: no other key in between
    if rest[..start].matches("<key>").count() != 1 {
        return None;
    }
    Some(rest[start..start + end].to_owned())
}

/// The whole disks of `diskutil list -plist physical`.
pub fn diskutil_whole_disks(plist: &str) -> Vec<String> {
    let Some(at) = plist.find("<key>WholeDisks</key>") else {
        return vec![];
    };
    let rest = &plist[at..];
    let Some(end) = rest.find("</array>") else {
        return vec![];
    };
    rest[..end]
        .split("<string>")
        .skip(1)
        .filter_map(|part| part.split("</string>").next())
        .map(str::to_owned)
        .collect()
}

/// Windows: lines of `HealthStatus<TAB>FriendlyName` from the storage
/// module's MSFT_PhysicalDisk, whose HealthStatus is 0 healthy, 1 warning,
/// 2 unhealthy and 5 unknown. Windows folds a disk's S.M.A.R.T. failure
/// prediction into it.
pub fn windows_disks(text: &str) -> Vec<Disk> {
    text.lines()
        .filter_map(|line| {
            let (status, name) = line.trim_end_matches('\r').split_once('\t')?;
            let name = if name.trim().is_empty() {
                "Unnamed disk"
            } else {
                name.trim()
            };
            Some(Disk {
                name: name.to_owned(),
                health: match status.trim() {
                    "0" => Health::Good,
                    "1" => Health::Failing("Windows reports a warning".to_owned()),
                    "2" => Health::Failing("Windows reports it unhealthy".to_owned()),
                    _ => Health::Unknown,
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(name: &str, health: Health) -> Disk {
        Disk {
            name: name.to_owned(),
            health,
        }
    }

    #[test]
    fn a_failing_disk_is_named_and_breaks_the_rule() {
        let (failing, detail) = summary(&[
            disk("Samsung SSD", Health::Good),
            disk(
                "WDC HDD",
                Health::Failing("S.M.A.R.T. status Failing".into()),
            ),
        ]);
        assert_eq!(failing, Some(true));
        assert_eq!(
            detail,
            "A disk is failing: WDC HDD (S.M.A.R.T. status Failing). 1 disk healthy"
        );
        let (failing, detail) = summary(&[
            disk("a", Health::Failing(String::new())),
            disk("b", Health::Failing(String::new())),
        ]);
        assert_eq!(
            (failing, detail.as_str()),
            (Some(true), "Disks are failing: a, b")
        );
    }

    #[test]
    fn healthy_disks_follow_the_rule_and_disks_without_data_are_counted() {
        assert_eq!(
            summary(&[disk("a", Health::Good), disk("b", Health::Good)]),
            (Some(false), "2 disks healthy".to_owned())
        );
        assert_eq!(
            summary(&[disk("a", Health::Good), disk("v", Health::Unknown)]),
            (
                Some(false),
                "1 disk healthy, 1 more without health data".to_owned()
            )
        );
    }

    #[test]
    fn without_any_health_data_the_rule_cannot_be_followed() {
        let (failing, detail) = summary(&[disk("Msft Virtual Disk", Health::Unknown)]);
        assert_eq!(failing, None);
        assert!(
            detail.starts_with("The disk here reports no health"),
            "{detail}"
        );
        assert_eq!(summary(&[]).0, None);
    }

    #[test]
    fn smartctl_answers_are_read() {
        let ok = r#"{"device":{"name":"/dev/sda"},"smart_status":{"passed":true},"temperature":{"current":30}}"#;
        assert_eq!(smartctl("/dev/sda", ok).health, Health::Good);
        let bad = r#"{"smart_status": {"passed": false}}"#;
        assert!(matches!(
            smartctl("/dev/sda", bad).health,
            Health::Failing(_)
        ));
        // A virtual disk: smartctl answers without smart_status
        let none = r#"{"device":{"name":"/dev/sda"},"smartctl":{"exit_status":4}}"#;
        assert_eq!(smartctl("/dev/sda", none).health, Health::Unknown);
        // "passed" elsewhere doesn't count
        let other = r#"{"self_test":{"passed":true}}"#;
        assert_eq!(smartctl("/dev/sda", other).health, Health::Unknown);
    }

    #[test]
    fn diskutil_answers_are_read() {
        let plist = "<dict>\n\t<key>DeviceNode</key>\n\t<string>/dev/disk0</string>\n\t<key>SMARTStatus</key>\n\t<string>Verified</string>\n</dict>";
        assert_eq!(diskutil("disk0", plist).health, Health::Good);
        assert!(matches!(
            diskutil("disk0", &plist.replace("Verified", "Failing")).health,
            Health::Failing(_)
        ));
        assert_eq!(
            diskutil("disk0", &plist.replace("Verified", "Not Supported")).health,
            Health::Unknown
        );
        // A key without a string value doesn't take the next key's
        let odd = "<key>SMARTStatus</key><true/><key>Other</key><string>Verified</string>";
        assert_eq!(diskutil("disk0", odd).health, Health::Unknown);
        let list = "<dict><key>AllDisks</key><array><string>disk0</string><string>disk0s1</string></array><key>WholeDisks</key>\n<array>\n<string>disk0</string>\n<string>disk2</string>\n</array></dict>";
        assert_eq!(diskutil_whole_disks(list), vec!["disk0", "disk2"]);
        assert!(diskutil_whole_disks("<dict/>").is_empty());
    }

    #[test]
    fn windows_health_lines_are_read() {
        let disks = windows_disks(
            "0\tSamsung SSD 980\r\n2\tST1000DM003\n5\tMsft Virtual Disk\nbad line\n1\t \n",
        );
        assert_eq!(
            disks,
            vec![
                disk("Samsung SSD 980", Health::Good),
                disk(
                    "ST1000DM003",
                    Health::Failing("Windows reports it unhealthy".into())
                ),
                disk("Msft Virtual Disk", Health::Unknown),
                disk(
                    "Unnamed disk",
                    Health::Failing("Windows reports a warning".into())
                ),
            ]
        );
    }
}
