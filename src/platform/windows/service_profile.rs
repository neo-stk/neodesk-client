//! An MSI's actions run as LocalSystem with the environment of the person who
//! started it, and Windows then names that person's folders. What the service
//! keeps is not there, so a command that needs it starts once more with the
//! service's own profile.

use std::{ffi::OsStr, path::Path, process::Command};

use hbb_common::log;

/// The commands of the uninstallers that read what the service keeps
fn needs_service_files(command: Option<&str>) -> bool {
    matches!(
        command,
        Some("--lift-resource-rules") | Some("--remove-fleet-resources")
    )
}

fn is_profile(userprofile: Option<&OsStr>, profile: &Path) -> bool {
    userprofile.map_or(false, |own| {
        own.to_string_lossy()
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(&profile.to_string_lossy())
    })
}

/// Runs this command again with LocalSystem's profile, where that is needed,
/// and waits for it. Whether it ran. Changing the variables here is not
/// enough: Windows has looked at them by now.
pub fn run_with_service_profile() -> bool {
    let command = std::env::args().nth(1);
    if !needs_service_files(command.as_deref()) || !super::is_root() {
        return false;
    }
    let Ok(profile) = super::installer_shell::get_system_executable("config\\systemprofile") else {
        return false;
    };
    if is_profile(std::env::var_os("USERPROFILE").as_deref(), &profile) {
        return false;
    }
    let ran = std::env::current_exe().and_then(|exe| {
        Command::new(exe)
            .args(std::env::args_os().skip(1))
            .env("USERPROFILE", &profile)
            .env("APPDATA", profile.join("AppData\\Roaming"))
            .env("LOCALAPPDATA", profile.join("AppData\\Local"))
            .status()
    });
    if let Err(err) = &ran {
        log::error!("{command:?} did not start with the service's profile: {err}");
    }
    ran.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_persons_profile_is_not_the_services() {
        let system = Path::new(r"C:\Windows\system32\config\systemprofile");
        let is = |own: &str| is_profile(Some(OsStr::new(own)), system);
        assert!(!is(r"C:\Users\admin"));
        assert!(!is_profile(None, system));
        // The one it starts again with, or it would never end
        assert!(is(&system.to_string_lossy()));
        assert!(is(r"C:\WINDOWS\System32\config\systemprofile\"));
    }

    #[test]
    fn only_the_uninstallers_commands_start_again() {
        for command in ["--lift-resource-rules", "--remove-fleet-resources"] {
            assert!(needs_service_files(Some(command)), "{command}");
        }
        for command in [Some("--service"), Some("--server"), Some("--option"), None] {
            assert!(!needs_service_files(command), "{command:?}");
        }
    }
}
