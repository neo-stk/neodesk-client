#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(windows)]
pub use windows::*;

#[cfg(windows)]
pub mod windows;

#[cfg(any(windows, target_os = "macos"))]
pub mod marker_font;

#[cfg(any(windows, target_os = "macos", test))]
pub mod link_handover;

#[cfg(windows)]
pub mod win_device;

#[cfg(any(windows, test))]
mod command_line;
#[cfg(any(windows, test))]
pub mod person_session;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod settings_import;

/// Point this process at the config the root service keeps (root's own home,
/// read from the account database) before anything reads the config. A
/// settings command run as root must read and write the service's own
/// settings, not those of a borrowed home (a `sudo` that keeps the person's
/// `HOME`, or `sudo -E`), whether or not the service is running. Returns
/// whether it found root's home and set it; the caller stops if it did not.
/// Linux and macOS, where the root service keeps the settings.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn use_root_service_config_home() -> bool {
    match root_service_home() {
        Some(home) => {
            std::env::set_var("HOME", home);
            std::env::remove_var("XDG_CONFIG_HOME");
            true
        }
        None => false,
    }
}

/// Root's own home from the account database, not from `$HOME` (which a `sudo`
/// may have left as the person's).
#[cfg(target_os = "linux")]
fn root_service_home() -> Option<std::path::PathBuf> {
    hbb_common::platform::linux::get_home_dir_trusted()
}

#[cfg(target_os = "macos")]
fn root_service_home() -> Option<std::path::PathBuf> {
    macos::root_home_from_account_db()
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod root_home_tests {
    /// With a borrowed `HOME` that holds a settings file of its own, the fix
    /// points at root's own home from the account database: a change now falls
    /// to a file under that home, and the borrowed file stays byte for byte the
    /// same. The config files are guarded and the config-test lock is held, so
    /// a parallel test doesn't see the moved `HOME`. The runner's own write and
    /// read of the account file is left to the lab run (recorded in the PR);
    /// here it is enough that the path moves off the borrowed home and the
    /// borrowed file is untouched. No account home is a failure, not a pass.
    #[test]
    fn a_change_falls_to_roots_own_home_not_a_borrowed_one() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let account = super::root_service_home().expect("the test runner has an account home");

        let before = std::env::var_os("HOME");
        let foreign = std::env::temp_dir().join(format!("foreign-home-{}", std::process::id()));
        std::env::set_var("HOME", &foreign);
        let foreign_file = hbb_common::config::Config2::file();
        std::fs::create_dir_all(foreign_file.parent().unwrap()).unwrap();
        std::fs::write(&foreign_file, b"[options]\nkeep = 'yes'\n").unwrap();
        let foreign_before = std::fs::read(&foreign_file).unwrap();

        assert!(super::use_root_service_config_home(), "root's own home was found");
        assert_ne!(std::env::var_os("HOME").as_deref(), Some(foreign.as_os_str()));
        // A change would now fall to a file under root's own home.
        let after_file = hbb_common::config::Config2::file();
        assert!(after_file.starts_with(&account), "the config file is under root's own home");
        assert!(!after_file.starts_with(&foreign), "no longer under the borrowed home");
        // The borrowed home's file is untouched, byte for byte.
        assert_eq!(std::fs::read(&foreign_file).unwrap(), foreign_before);

        let _ = std::fs::remove_dir_all(&foreign);
        match before {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }
}

// The root service's install-time file and its own key live below
// /etc/neodesk on Linux too (root_channel.rs), with the same owner-and-mode
// check as on a Mac, so the module is shared rather than copied.
#[cfg(target_os = "linux")]
#[path = "macos/managed_file.rs"]
pub mod managed_file;

#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/bundle_layout.rs"]
mod macos_bundle_layout;
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/leftover_mount.rs"]
mod macos_leftover_mount;

#[cfg(target_os = "macos")]
pub mod delegate;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "linux")]
pub mod gtk_sudo;

#[cfg(all(
    not(all(target_os = "windows", not(target_pointer_width = "64"))),
    not(any(target_os = "android", target_os = "ios"))
))]
use hbb_common::sysinfo::System;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::{message_proto::CursorData, sysinfo::Pid, ResultType};
use std::sync::{Arc, Mutex};

// Restrict names because installers interpolate them into privileged scripts and paths.
// Windows checks its install name in windows/install_commands.rs.
#[cfg(target_os = "macos")]
fn validate_install_app_name(app_name: &str) -> ResultType<()> {
    let mut bytes = app_name.bytes();
    let Some(first) = bytes.next() else {
        hbb_common::bail!("Application name must not be empty.");
    };
    // Keep leading hyphens valid on Windows for existing custom clients. macOS
    // rejects them because pgrep interprets a leading hyphen as an option.
    let valid_first =
        first.is_ascii_alphanumeric() || first == b'_' || (cfg!(windows) && first == b'-');
    // Single spaces between words, as in NeoDesk Desktop: the update
    // scripts quote the name and the paths made from it.
    let spaced_well = !app_name.ends_with(' ') && !app_name.contains("  ");
    if !valid_first
        || !spaced_well
        || !bytes.all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte == b' '
        })
    {
        let valid_prefix = if cfg!(windows) {
            "a letter, number, underscore, or hyphen"
        } else {
            "a letter, number, or underscore"
        };
        hbb_common::bail!(
            "Application name must start with {valid_prefix} and contain only letters, numbers, hyphens, underscores, and single spaces."
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "android", target_os = "ios")))]
pub const SERVICE_INTERVAL: u64 = 300;

lazy_static::lazy_static! {
    static ref INSTALLING_SERVICE: Arc<Mutex<bool>>= Default::default();
}

pub fn installing_service() -> bool {
    INSTALLING_SERVICE.lock().unwrap().clone()
}

// Names of the processes and temp files this client makes on Windows. They
// carry the client's own name, so a stock RustDesk on the same computer keeps
// its processes and files.
pub const RUNTIME_BROKER_EXE: &str = "RuntimeBroker_neodesk.exe";
pub const VERIFIED_UPDATE_FILE_PREFIX: &str = "neodesk-verified-";
pub const INSTALL_SCRIPT_PREFIX: &str = "neodesk_install_";

/// True for an installer, a verified update copy, an install script or a
/// partial download (.neodesk-<version>-....msi.<pid>.<n>.download, left by
/// an updater that was ended mid-download) this client left in the temp
/// folder.
pub fn is_own_temp_update_file(name: &str) -> bool {
    let installer = format!("{}-", hbb_common::config::EXE_NAME);
    let partial = format!(".{installer}");
    (name.starts_with(&installer) && (name.ends_with(".msi") || name.ends_with(".exe")))
        || (name.starts_with(INSTALL_SCRIPT_PREFIX) && name.ends_with(".bat"))
        || (name.starts_with(&partial) && name.ends_with(".download"))
}

/// True when the open `command` of a link scheme starts `exe`, so the
/// uninstaller of `exe` may remove the scheme. A stock RustDesk's rustdesk://
/// entry starts its own exe and stays.
pub fn scheme_command_runs(command: &str, exe: &str) -> bool {
    let command = command.trim_start();
    let program = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(""),
        None => command.split_whitespace().next().unwrap_or(""),
    };
    let normal = |path: &str| path.trim().replace('/', "\\").to_lowercase();
    !normal(exe).is_empty() && normal(program) == normal(exe)
}

pub fn is_xfce() -> bool {
    #[cfg(target_os = "linux")]
    {
        return std::env::var_os("XDG_CURRENT_DESKTOP") == Some(std::ffi::OsString::from("XFCE"));
    }
    #[cfg(not(target_os = "linux"))]
    {
        return false;
    }
}

pub fn breakdown_callback() {
    #[cfg(target_os = "linux")]
    crate::input_service::clear_remapped_keycode();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    crate::input_service::release_device_modifiers();
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn change_resolution(name: &str, width: usize, height: usize) -> ResultType<()> {
    let cur_resolution = current_resolution(name)?;
    // For MacOS
    // to-do: Make sure the following comparison works.
    // For Linux
    // Just run "xrandr", dpi may not be taken into consideration.
    // For Windows
    // dmPelsWidth and dmPelsHeight is the same to width and height
    // Because this process is running in dpi awareness mode.
    if cur_resolution.width as usize == width && cur_resolution.height as usize == height {
        return Ok(());
    }
    hbb_common::log::warn!("Change resolution of '{}' to ({},{})", name, width, height);
    change_resolution_directly(name, width, height)
}

// Android
#[cfg(target_os = "android")]
pub fn get_active_username() -> String {
    // TODO
    "android".into()
}

#[cfg(target_os = "android")]
pub const PA_SAMPLE_RATE: u32 = 48000;

#[cfg(target_os = "android")]
#[derive(Default)]
pub struct WakeLock(Option<android_wakelock::WakeLock>);

#[cfg(target_os = "android")]
impl WakeLock {
    pub fn new(tag: &str) -> Self {
        let tag = format!("{}:{tag}", crate::get_app_name());
        match android_wakelock::partial(tag) {
            Ok(lock) => Self(Some(lock)),
            Err(e) => {
                hbb_common::log::error!("Failed to get wakelock: {e:?}");
                Self::default()
            }
        }
    }
}

#[cfg(not(target_os = "ios"))]
pub fn get_wakelock(_display: bool) -> WakeLock {
    hbb_common::log::info!("new wakelock, require display on: {_display}");
    #[cfg(target_os = "android")]
    return crate::platform::WakeLock::new("server");
    // display: keep screen on
    // idle: keep cpu on
    // sleep: prevent system from sleeping, even manually
    #[cfg(not(target_os = "android"))]
    return crate::platform::WakeLock::new(_display, true, false);
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub(crate) struct InstallingService;

#[cfg(any(target_os = "windows", target_os = "linux"))]
impl InstallingService {
    #[cfg(target_os = "linux")]
    pub fn new() -> Self {
        *INSTALLING_SERVICE.lock().unwrap() = true;
        Self
    }

    #[cfg(windows)]
    pub fn try_new() -> Option<Self> {
        let mut installing = INSTALLING_SERVICE.lock().unwrap();
        if *installing {
            return None;
        }
        *installing = true;
        Some(Self)
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
impl Drop for InstallingService {
    fn drop(&mut self) {
        *INSTALLING_SERVICE.lock().unwrap() = false;
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
#[inline]
pub fn is_prelogin() -> bool {
    false
}

// Note: This method is inefficient on Windows. It will get all the processes.
// It should only be called when performance is not critical.
// If we wanted to get the command line ourselves, there would be a lot of new code.
#[allow(dead_code)]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn get_pids_of_process_with_args<S1: AsRef<str>, S2: AsRef<str>>(
    name: S1,
    args: &[S2],
) -> Vec<Pid> {
    // This function does not work when the process is 32-bit and the OS is 64-bit Windows,
    // `process.cmd()` always returns [] in this case.
    // So we use `windows::get_pids_with_args_by_wmic()` instead.
    #[cfg(all(target_os = "windows", not(target_pointer_width = "64")))]
    {
        return windows::get_pids_with_args_by_wmic(name, args);
    }
    #[cfg(not(all(target_os = "windows", not(target_pointer_width = "64"))))]
    {
        let name = name.as_ref().to_lowercase();
        let system = System::new_all();
        system
            .processes()
            .iter()
            .filter(|(_, process)| {
                process.name().to_lowercase() == name
                    && process.cmd().len() == args.len() + 1
                    && args.iter().enumerate().all(|(i, arg)| {
                        process.cmd()[i + 1].to_lowercase() == arg.as_ref().to_lowercase()
                    })
            })
            .map(|(&pid, _)| pid)
            .collect()
    }
}

// Note: This method is inefficient on Windows. It will get all the processes.
// It should only be called when performance is not critical.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_pids_of_process_with_first_arg<S1: AsRef<str>, S2: AsRef<str>>(
    name: S1,
    arg: S2,
) -> Vec<Pid> {
    // This function does not work when the process is 32-bit and the OS is 64-bit Windows,
    // `process.cmd()` always returns [] in this case.
    // So we use `windows::get_pids_with_first_arg_by_wmic()` instead.
    #[cfg(all(target_os = "windows", not(target_pointer_width = "64")))]
    {
        return windows::get_pids_with_first_arg_by_wmic(name, arg);
    }
    #[cfg(not(all(target_os = "windows", not(target_pointer_width = "64"))))]
    {
        let name = name.as_ref().to_lowercase();
        let system = System::new_all();
        system
            .processes()
            .iter()
            .filter(|(_, process)| {
                process.name().to_lowercase() == name
                    && process.cmd().len() >= 2
                    && process.cmd()[1].to_lowercase() == arg.as_ref().to_lowercase()
            })
            .map(|(&pid, _)| pid)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn install_app_names_enforce_ascii_command_safety() {
        for app_name in [
            "RustDesk",
            "RustDesk-2",
            "A",
            "A-0",
            "1RustDesk",
            "_RustDesk",
            "Rust_Desk",
            "Rust Desk",
            "NeoDesk Desktop",
            "NeoDesk Companion",
        ] {
            assert!(validate_install_app_name(app_name).is_ok(), "{app_name}");
        }
        for app_name in [
            "",
            "Rust.Desk",
            "RüstDesk",
            "RustDesk;touch",
            " RustDesk",
            "RustDesk ",
            "Rust  Desk",
            "Rust\tDesk",
            "Rust Desk\"; touch x",
        ] {
            assert!(validate_install_app_name(app_name).is_err(), "{app_name}");
        }

        #[cfg(windows)]
        assert!(validate_install_app_name("-RustDesk").is_ok());
        #[cfg(target_os = "macos")]
        assert!(validate_install_app_name("-RustDesk").is_err());
    }

    #[test]
    fn processes_and_temp_files_carry_this_clients_name() {
        let name = hbb_common::config::EXE_NAME;
        assert_eq!(RUNTIME_BROKER_EXE, format!("RuntimeBroker_{name}.exe"));
        assert!(VERIFIED_UPDATE_FILE_PREFIX.starts_with(&format!("{name}-")));
        assert!(INSTALL_SCRIPT_PREFIX.starts_with(&format!("{name}_")));
        for own in [
            format!("{VERIFIED_UPDATE_FILE_PREFIX}1234-5678.exe"),
            format!("{VERIFIED_UPDATE_FILE_PREFIX}1234-5678.msi"),
            format!("{INSTALL_SCRIPT_PREFIX}0a1b2c.bat"),
            format!("{name}-1.5.0-x86_64.exe"),
            format!(".{name}-1.6.0-rc.1-windows-x86_64.msi.4321.987654321.download"),
        ] {
            assert!(is_own_temp_update_file(&own), "{own}");
        }
        for stock in [
            "rustdesk-1.4.6-x86_64.exe",
            "rustdesk-1.4.6-x86_64.msi",
            "rustdesk-verified-1234-5678.exe",
            "rustdesk_install_0a1b2c.bat",
            "neodesk-notes.txt",
            ".rustdesk-1.4.6-x86_64.exe.4321.1.download",
            ".neodesk-notes.txt",
        ] {
            assert!(!is_own_temp_update_file(stock), "{stock}");
        }
    }

    #[test]
    fn only_a_link_entry_that_starts_this_client_is_its_own() {
        let exe = r"C:\Program Files\NeoDesk\neodesk.exe";
        assert!(scheme_command_runs(
            r#""C:\Program Files\NeoDesk\neodesk.exe" "%1""#,
            exe
        ));
        assert!(scheme_command_runs(
            r#" "c:/program files/neodesk/NeoDesk.exe" "%1""#,
            exe
        ));
        assert!(scheme_command_runs(r"C:\ND\neodesk.exe %1", r"C:\ND\neodesk.exe"));
        assert!(!scheme_command_runs(
            r#""C:\Program Files\RustDesk\rustdesk.exe" "%1""#,
            exe
        ));
        assert!(!scheme_command_runs(
            r#""C:\Program Files\NeoDesk\neodesk.exe.old" "%1""#,
            exe
        ));
        assert!(!scheme_command_runs("", exe));
        assert!(!scheme_command_runs(r#""" "%1""#, ""));
    }

    #[test]
    fn test_cursor_data() {
        for _ in 0..30 {
            if let Some(hc) = get_cursor().unwrap() {
                let cd = get_cursor_data(hc).unwrap();
                repng::encode(
                    std::fs::File::create("cursor.png").unwrap(),
                    cd.width as _,
                    cd.height as _,
                    &cd.colors[..],
                )
                .unwrap();
            }
            #[cfg(target_os = "macos")]
            macos::is_process_trusted(false);
        }
    }
    #[test]
    fn test_get_cursor_pos() {
        for _ in 0..30 {
            assert!(!get_cursor_pos().is_none());
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn test_resolution() {
        let name = r"\\.\DISPLAY1";
        println!("current:{:?}", current_resolution(name));
        println!("change:{:?}", change_resolution(name, 2880, 1800));
        println!("resolutions:{:?}", resolutions(name));
    }
}
