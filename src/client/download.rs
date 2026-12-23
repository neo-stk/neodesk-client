//! What the app takes from the other computer about files to download.

use hbb_common::{
    bail,
    message_proto::{FileEntry, FileType},
    ResultType,
};

/// Checks the list of a folder on the other computer: each entry is the name
/// of something in that folder. The names become part of the path a download
/// is written to, so a name that is a path would leave the folder the person
/// chose. `windows` says whether the list comes from a Windows computer; a
/// backslash is part of a name elsewhere.
pub fn check_listing(entries: &[FileEntry], windows: bool) -> ResultType<()> {
    for entry in entries {
        let name = entry.name.as_str();
        // The list of a Windows computer's drives: "C:"
        if entry.entry_type.enum_value() == Ok(FileType::DirDrive)
            && matches!(name.as_bytes(), [drive, b':'] if drive.is_ascii_alphabetic())
        {
            continue;
        }
        let drive = matches!(name.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic());
        if matches!(name, "" | "." | "..")
            || name.contains(['\0', '/'])
            || (windows && (name.contains('\\') || drive))
        {
            bail!("invalid file name in the folder's list: {name:?}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: FileType) -> FileEntry {
        FileEntry {
            name: name.to_owned(),
            entry_type: kind.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_listed_name_never_leads_out_of_its_folder() {
        for windows in [false, true] {
            for name in ["", ".", "..", "../x", "/etc/x", "a/../../x", "a\0b"] {
                let list = [entry("ok.txt", FileType::File), entry(name, FileType::File)];
                assert!(check_listing(&list, windows).is_err(), "{name:?}");
            }
        }
        for name in ["..\\x", "a\\b", "C:\\x", "C:x", "D:"] {
            assert!(check_listing(&[entry(name, FileType::File)], true).is_err(), "{name:?}");
        }
    }

    #[test]
    fn ordinary_names_and_drives_stay_listed() {
        let names = ["a.txt", ".bashrc", "..a", "a..b", "ä ö", "x "];
        let list: Vec<_> = names.iter().map(|n| entry(n, FileType::File)).collect();
        assert!(check_listing(&list, true).is_ok());
        assert!(check_listing(&list, false).is_ok());
        assert!(check_listing(&[entry("C:", FileType::DirDrive)], true).is_ok());
        // Names other systems allow
        for name in ["a\\b", "C:x"] {
            assert!(check_listing(&[entry(name, FileType::File)], false).is_ok(), "{name:?}");
        }
    }
}
