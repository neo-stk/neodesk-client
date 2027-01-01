//! The disk rule's **Hidden partitions**: which entries of the list each
//! system can hide. Windows takes drive letters and hides them in File
//! Explorer; Linux takes mount points and hides their devices from file
//! managers that use UDisks; macOS takes the mount points of volumes
//! (/Volumes/<name>) and mounts them with nobrowse, which keeps them out of
//! Finder. Neither stops a program that opens the path,
//! and the report says so. The drives the system runs from are never
//! hidden.
//!
//! Standard library only, so `rustc --test` runs this file on its own.

/// An entry of the rule's list as the admin typed it.
#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    /// A drive letter, upper case: `D:`, `d`, `D:\`
    Letter(char),
    /// An absolute path without a trailing slash: `/mnt/data`
    Path(String),
    /// Anything else
    Other(String),
}

pub fn parse(entry: &str) -> Entry {
    let entry = entry.trim();
    let mut chars = entry.chars();
    if let Some(letter) = chars.next().filter(char::is_ascii_alphabetic) {
        let rest = chars.as_str();
        if rest.is_empty() || rest == ":" || rest == ":\\" || rest == ":/" {
            return Entry::Letter(letter.to_ascii_uppercase());
        }
    }
    if entry.starts_with('/') && !entry.split('/').any(|part| part == "..") {
        let trimmed = entry.trim_end_matches('/');
        return Entry::Path(if trimmed.is_empty() { "/" } else { trimmed }.to_owned());
    }
    Entry::Other(entry.to_owned())
}

/// What a system does with the list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan<T> {
    /// What gets hidden
    pub hide: Vec<T>,
    /// Entries this system can't take (a mount point on Windows)
    pub ignored: Vec<String>,
    /// Entries of drives the system runs from, which stay visible
    pub refused: Vec<String>,
}

/// Windows: the drive letters to hide.
pub fn windows(entries: &[String], system_drive: char) -> Plan<char> {
    let mut plan = Plan::default();
    let system_drive = system_drive.to_ascii_uppercase();
    for entry in entries {
        match parse(entry) {
            Entry::Letter(letter) if letter == system_drive => {
                plan.refused.push(format!("{letter}:"))
            }
            Entry::Letter(letter) => {
                if !plan.hide.contains(&letter) {
                    plan.hide.push(letter)
                }
            }
            Entry::Path(_) | Entry::Other(_) => plan.ignored.push(entry.trim().to_owned()),
        }
    }
    plan.hide.sort();
    plan
}

/// The letters as NoDrives' bit mask (A is bit 0).
pub fn no_drives_mask(letters: &[char]) -> u32 {
    letters
        .iter()
        .filter(|l| l.is_ascii_uppercase())
        .fold(0, |mask, l| mask | 1 << (*l as u32 - 'A' as u32))
}

/// Linux: the mount points to hide. `system` are the mount points the
/// system runs from.
pub fn linux(entries: &[String], system: &[&str]) -> Plan<String> {
    let mut plan = Plan::default();
    for entry in entries {
        match parse(entry) {
            Entry::Path(path) if system.contains(&path.as_str()) => plan.refused.push(path),
            Entry::Path(path) => {
                if !plan.hide.contains(&path) {
                    plan.hide.push(path)
                }
            }
            Entry::Letter(_) | Entry::Other(_) => plan.ignored.push(entry.trim().to_owned()),
        }
    }
    plan
}

/// macOS: the volumes' mount points to hide. Volumes mount under
/// /Volumes; the system's own volumes (/ and those under /System) stay.
pub fn macos(entries: &[String]) -> Plan<String> {
    let mut plan = Plan::default();
    for entry in entries {
        match parse(entry) {
            Entry::Path(path) if path == "/" || path == "/System" || path.starts_with("/System/") => {
                plan.refused.push(path)
            }
            Entry::Path(path)
                if path.starts_with("/Volumes/") && path["/Volumes/".len()..].split('/').count() == 1 =>
            {
                if !plan.hide.contains(&path) {
                    plan.hide.push(path)
                }
            }
            _ => plan.ignored.push(entry.trim().to_owned()),
        }
    }
    plan
}

/// The report's reason for what a plan left out, "" when it left nothing.
pub fn left_out<T>(plan: &Plan<T>, ignored_why: &str) -> String {
    let mut parts = Vec::new();
    if !plan.refused.is_empty() {
        parts.push(format!(
            "{} stay{} visible (the system runs from {})",
            plan.refused.join(", "),
            if plan.refused.len() == 1 { "s" } else { "" },
            if plan.refused.len() == 1 {
                "it"
            } else {
                "them"
            }
        ));
    }
    if !plan.ignored.is_empty() {
        parts.push(format!("{}: {ignored_why}", plan.ignored.join(", ")));
    }
    parts.join(". ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn entries_are_read_as_letters_paths_or_neither() {
        for (entry, want) in [
            ("D:", Entry::Letter('D')),
            (" e ", Entry::Letter('E')),
            ("f:\\", Entry::Letter('F')),
            ("/mnt/data/", Entry::Path("/mnt/data".into())),
            ("/", Entry::Path("/".into())),
            ("/mnt/../etc", Entry::Other("/mnt/../etc".into())),
            ("DD:", Entry::Other("DD:".into())),
            ("data", Entry::Other("data".into())),
        ] {
            assert_eq!(parse(entry), want, "{entry}");
        }
    }

    #[test]
    fn windows_hides_letters_but_never_the_windows_drive() {
        let plan = windows(&list(&["E:", "d", "c:", "/mnt/data", "D:\\"]), 'C');
        assert_eq!(plan.hide, vec!['D', 'E']);
        assert_eq!(plan.refused, vec!["C:"]);
        assert_eq!(plan.ignored, vec!["/mnt/data"]);
        assert_eq!(no_drives_mask(&plan.hide), 0b11000);
        assert_eq!(no_drives_mask(&['A', 'Z']), 1 | 1 << 25);
        assert_eq!(
            left_out(&plan, "not a drive letter"),
            "C: stays visible (the system runs from it). /mnt/data: not a drive letter"
        );
    }

    #[test]
    fn linux_hides_mount_points_but_never_the_systems() {
        let plan = linux(
            &list(&["/mnt/data/", "/", "/home", "D:", "/mnt/data"]),
            &["/", "/home", "/usr"],
        );
        assert_eq!(plan.hide, vec!["/mnt/data"]);
        assert_eq!(plan.refused, vec!["/", "/home"]);
        assert_eq!(plan.ignored, vec!["D:"]);
        assert_eq!(left_out(&Plan::<String>::default(), "x"), "");
    }

    /// neodesk#831: macOS hides volumes by their mount point under /Volumes
    #[test]
    fn macos_hides_volumes_and_keeps_the_systems() {
        let plan = macos(&list(&[
            "/Volumes/Data",
            "/Volumes/Data/",
            "/Volumes/USB STICK",
            "/",
            "/System/Volumes/Data",
            "D:",
            "/mnt/data",
            "/Volumes/Data/sub",
            "/Volumes/../etc",
        ]));
        assert_eq!(plan.hide, list(&["/Volumes/Data", "/Volumes/USB STICK"]));
        assert_eq!(plan.refused, list(&["/", "/System/Volumes/Data"]));
        assert_eq!(plan.ignored, list(&["D:", "/mnt/data", "/Volumes/Data/sub", "/Volumes/../etc"]));
    }
}
