//! The parts of an app bundle an update reads or starts must be in the bundle
//! itself. A symlink in a mounted image can point anywhere on this Mac, and
//! Desktop and the Companion share a bundle identifier, so the executable
//! tells them apart.
//!
//! This file uses nothing but std, so its tests also run on Linux.

use std::path::Path;

/// Checks that `app` is a directory with its own `Contents/Info.plist` and
/// `Contents/MacOS/<executable>`, none of them a symlink. The `service`
/// binary, which the launch daemon runs, must be a file when it is there.
pub fn check(app: &Path, executable: &str) -> Result<(), String> {
    let contents = app.join("Contents");
    let macos = contents.join("MacOS");
    for dir in [app, &contents, &macos] {
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return Err(format!("not a directory of the app: {}", dir.display()));
        }
    }
    let service = macos.join("service");
    let has_service = std::fs::symlink_metadata(&service).is_ok();
    let files = [contents.join("Info.plist"), macos.join(executable)];
    for file in files.iter().chain(has_service.then_some(&service)) {
        if !std::fs::symlink_metadata(file).is_ok_and(|m| m.is_file()) {
            return Err(format!("not a file of the app: {}", file.display()));
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::check;
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    const NAME: &str = "NeoDesk Desktop";

    fn bundle(case: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("nd-layout-{case}-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        let app = root.join(format!("{NAME}.app"));
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        for file in ["Contents/Info.plist", "Contents/MacOS/service", "Contents/MacOS/NeoDesk Desktop"] {
            fs::write(app.join(file), b"x").unwrap();
        }
        (root, app)
    }

    #[test]
    fn a_bundle_with_its_own_files_passes() {
        let (root, app) = bundle("own");
        assert_eq!(check(&app, NAME), Ok(()));
        assert!(check(&app, "NeoDesk Companion").is_err(), "the other product");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_part_of_the_bundle_may_be_a_symlink() {
        for part in [
            "",
            "Contents",
            "Contents/MacOS",
            "Contents/Info.plist",
            "Contents/MacOS/service",
            "Contents/MacOS/NeoDesk Desktop",
        ] {
            let (root, app) = bundle("link");
            let path = if part.is_empty() { app.clone() } else { app.join(part) };
            let outside = root.join("outside");
            fs::rename(&path, &outside).unwrap();
            symlink(&outside, &path).unwrap();
            assert!(check(&app, NAME).is_err(), "{part:?}");
            fs::remove_dir_all(root).unwrap();
        }
    }
}
