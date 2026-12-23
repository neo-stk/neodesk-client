#![windows_subsystem = "windows"]

#[cfg(any(windows, test))]
#[path = "../../../src/platform/windows/firewall_rules_option.rs"]
mod firewall_rules_option;

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use bin_reader::{normalize_path, BinaryReader};

pub mod bin_reader;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
const APP_METADATA: &[u8] = include_bytes!("../app_metadata.toml");
#[cfg(not(windows))]
const APP_METADATA: &[u8] = &[];
const APP_METADATA_CONFIG: &str = "meta.toml";
const META_LINE_PREFIX_TIMESTAMP: &str = "timestamp = ";
const META_LINE_PREFIX_FILE: &str = "file = ";
const APP_PREFIX: &str = "rustdesk";
#[cfg(windows)]
const VERIFIED_UPDATE_FILE_PREFIX: &str = "neodesk-verified-";
const APPNAME_RUNTIME_ENV_KEY: &str = "RUSTDESK_APPNAME";
/// The launcher's process ID, for the app it starts: an install spares the
/// launcher that waits for it when it ends the app's processes
/// (PORTABLE_LAUNCHER_PID_ENV_KEY in src/common.rs).
const LAUNCHER_PID_ENV_KEY: &str = "NEODESK_PORTABLE_LAUNCHER_PID";
/// How long the launcher waits for a silent install before it tells its
/// caller the install failed; the app gives its elevated install ten
/// minutes (ELEVATED_SILENT_INSTALL_LIMIT in src/platform/windows.rs).
const SILENT_INSTALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);
#[cfg(windows)]
const SET_FOREGROUND_WINDOW_ENV_KEY: &str = "SET_FOREGROUND_WINDOW";

// The extraction directory follows whatever executable the payload asks for, so a
// custom client gets its own directory instead of sharing RustDesk's. Falls back to
// APP_PREFIX when no package is injected, which keeps stock builds unchanged.
fn app_dir_name(exe: &str) -> String {
    Path::new(&exe.replace('\\', "/"))
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| stem.trim().to_lowercase())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| APP_PREFIX.to_owned())
}

// The privacy mode broker: RuntimeBroker.exe copied under the client's own
// name, so stock RustDesk's RuntimeBroker_rustdesk.exe is never touched.
#[cfg_attr(not(windows), allow(dead_code))]
fn runtime_broker_exe(exe: &str) -> String {
    format!("RuntimeBroker_{}.exe", app_dir_name(exe))
}

fn is_timestamp_matches(dir: &Path, ts: &mut u64) -> bool {
    let Ok(app_metadata) = std::str::from_utf8(APP_METADATA) else {
        return true;
    };
    for line in app_metadata.lines() {
        if line.starts_with(META_LINE_PREFIX_TIMESTAMP) {
            if let Ok(stored_ts) = line.replace(META_LINE_PREFIX_TIMESTAMP, "").parse::<u64>() {
                *ts = stored_ts;
                break;
            }
        }
    }
    if *ts == 0 {
        return true;
    }

    if let Ok(content) = std::fs::read_to_string(dir.join(APP_METADATA_CONFIG)) {
        for line in content.lines() {
            if line.starts_with(META_LINE_PREFIX_TIMESTAMP) {
                if let Ok(stored_ts) = line.replace(META_LINE_PREFIX_TIMESTAMP, "").parse::<u64>() {
                    return *ts == stored_ts;
                }
            }
        }
    }
    false
}

fn write_meta(dir: &Path, ts: u64, package_paths: &[String]) {
    let meta_file = dir.join(APP_METADATA_CONFIG);
    let mut content = format!("{}{}\n", META_LINE_PREFIX_TIMESTAMP, ts);
    for path in package_paths {
        content.push_str(&format!("{}{}\n", META_LINE_PREFIX_FILE, path));
    }
    // Ignore is ok here
    let _ = std::fs::write(meta_file, content);
}

fn previous_package_files(dir: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(dir.join(APP_METADATA_CONFIG)) else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|line| line.strip_prefix(META_LINE_PREFIX_FILE))
        .map(|path| path.trim().to_owned())
        .collect()
}

// meta.toml is plain text in a user-writable directory, and it now drives deletion,
// so the path is rebuilt from plain components rather than joined as written. A
// prefix, root or parent component would otherwise escape the extraction directory:
// Path::join replaces the base entirely when given an absolute path.
fn resolve_within(dir: &Path, relative: &str) -> Option<PathBuf> {
    use std::path::Component;
    let mut path = dir.to_path_buf();
    let mut any = false;
    for component in Path::new(&relative.replace('\\', "/")).components() {
        match component {
            Component::Normal(part) => {
                // A drive-relative name like "C:x" parses as Normal, and only a
                // Windows host would classify "C:/..." as a Prefix, so the colon is
                // rejected outright rather than relying on the host's parser.
                if part.to_string_lossy().contains(':') {
                    return None;
                }
                path.push(part);
                any = true;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    if any {
        Some(path)
    } else {
        None
    }
}

// A customer who drops a branding asset gets a package without it, and the file
// would otherwise linger in an existing extraction and keep being used. The wipe
// cannot cover this: it is keyed on the packer's build timestamp, which is now the
// same for every customer of a release.
fn remove_dropped_package_files_with<F>(
    dir: &Path,
    current: &[String],
    mut remove_file: F,
) -> Vec<String>
where
    F: FnMut(&Path) -> std::io::Result<()>,
{
    let keep: std::collections::HashSet<String> =
        current.iter().map(|p| normalize_path(p)).collect();
    let mut failed = Vec::new();
    for previous in previous_package_files(dir) {
        if keep.contains(&normalize_path(&previous)) {
            continue;
        }
        let Some(path) = resolve_within(dir, &previous) else {
            continue;
        };
        if path.is_file() {
            println!("removing dropped {}", previous);
            if let Err(error) = remove_file(&path) {
                eprintln!("failed to remove dropped {}: {}", previous, error);
                failed.push(previous);
            }
        }
    }
    failed
}

fn remove_dropped_package_files(dir: &Path, current: &[String]) -> Vec<String> {
    remove_dropped_package_files_with(dir, current, |path| std::fs::remove_file(path))
}

fn setup(
    reader: BinaryReader,
    dir: Option<PathBuf>,
    clear: bool,
    _args: &Vec<String>,
    _ui: &mut bool,
) -> Option<PathBuf> {
    let dir = if let Some(dir) = dir {
        dir
    } else {
        // home dir
        if let Some(dir) = dirs::data_local_dir() {
            dir.join(app_dir_name(&reader.exe))
        } else {
            eprintln!("not found data local dir");
            return None;
        }
    };

    // A double-click gets the loading window until the client's own window
    // is up, also when nothing needs unpacking.
    #[cfg(windows)]
    if _args.is_empty() {
        *_ui = true;
        ui::setup();
    }
    let mut ts = 0;
    let unpack = clear || !is_timestamp_matches(&dir, &mut ts);
    if unpack {
        std::fs::remove_dir_all(&dir).ok();
    } else {
        #[cfg(windows)]
        ui::set_starting();
    }
    let mut metadata_paths = reader.package_paths.clone();
    metadata_paths.extend(remove_dropped_package_files(&dir, &reader.package_paths));
    let total = reader.files.len();
    for (done, file) in reader.files.iter().enumerate() {
        file.write_to_file(&dir);
        #[cfg(windows)]
        ui::set_progress(done + 1, total);
    }
    #[cfg(windows)]
    ui::set_starting();
    write_meta(&dir, ts, &metadata_paths);
    #[cfg(windows)]
    win::copy_runtime_broker(&dir, &runtime_broker_exe(&reader.exe));
    #[cfg(linux)]
    reader.configure_permission(&dir);
    Some(dir.join(&reader.exe))
}

/// The command that starts the unpacked app `path` with `args`.
fn app_command(path: PathBuf, args: Vec<String>, _ui: bool) -> Command {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_name = exe.file_name().unwrap_or_default();
    // run executable
    let mut cmd = Command::new(path);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);
        if _ui {
            cmd.env(SET_FOREGROUND_WINDOW_ENV_KEY, "1");
        }
    }

    cmd.env(APPNAME_RUNTIME_ENV_KEY, exe_name);
    cmd.env(LAUNCHER_PID_ENV_KEY, std::process::id().to_string());
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    cmd
}

fn execute(path: PathBuf, args: Vec<String>, _ui: bool) -> Option<std::process::Child> {
    println!("executing {}", path.display());
    start_app(app_command(path, args, _ui), _ui)
}

/// [`execute`] for an app the launcher waits for: what the app writes comes
/// to the launcher, which passes it on ([`pass_output_on`]). The app doesn't
/// get the launcher's own output, so a caller that reads it until it closes
/// is done when the launcher ends, also when the app, or a program the app
/// started, keeps running (#1161).
fn execute_waited(path: PathBuf, args: Vec<String>, ui: bool) -> Option<std::process::Child> {
    println!("executing {}", path.display());
    // A handle the launcher got from its caller is inheritable, and a new
    // process gets every inheritable handle, not only the three it is told
    #[cfg(windows)]
    win::keep_output_handles();
    let mut cmd = app_command(path, args, ui);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    start_app(cmd, ui)
}

/// Copies what `child` writes to the launcher's own output, each in a
/// thread. The receiver ends once both are closed.
fn pass_output_on(child: &mut std::process::Child) -> std::sync::mpsc::Receiver<()> {
    fn copy(
        from: Option<impl std::io::Read + Send + 'static>,
        mut to: impl std::io::Write + Send + 'static,
        open: std::sync::mpsc::Sender<()>,
    ) {
        let Some(mut from) = from else {
            return;
        };
        std::thread::spawn(move || {
            let _open = open;
            let mut buf = [0; 4096];
            while let Ok(len @ 1..) = from.read(&mut buf) {
                // Goes on reading when the caller stopped: the app must not
                // wait on a full pipe
                let _ = to.write_all(&buf[..len]).and_then(|_| to.flush());
            }
        });
    }
    let (open, closed) = std::sync::mpsc::channel();
    copy(child.stdout.take(), std::io::stdout(), open.clone());
    copy(child.stderr.take(), std::io::stderr(), open);
    closed
}

fn start_app(mut cmd: Command, _ui: bool) -> Option<std::process::Child> {
    let _child = cmd.spawn();

    #[cfg(windows)]
    if _ui {
        match &_child {
            Ok(child) => unsafe {
                winapi::um::winuser::AllowSetForegroundWindow(child.id() as u32);
            },
            Err(e) => {
                eprintln!("{:?}", e);
            }
        }
    }
    _child.ok()
}

/// Whether the app runs the command line `args` (without the program) as
/// its silent install: its first argument is `--silent-install` once the
/// app took out the switches it reads anywhere, and no `--noinstall` or
/// connection switch sends the app elsewhere first (core_main in
/// src/core_main.rs).
fn is_silent_install(args: &[String]) -> bool {
    const TAKEN_OUT: [&str; 4] = ["--elevate", "--run-as-system", "--quick_support", "--no-server"];
    const ELSEWHERE: [&str; 8] = [
        "--noinstall",
        "--connect",
        "--play",
        "--file-transfer",
        "--view-camera",
        "--port-forward",
        "--terminal",
        "--rdp",
    ];
    let mut command = args.iter().filter(|arg| !TAKEN_OUT.contains(&arg.as_str()));
    command.next().is_some_and(|first| first == "--silent-install")
        && !args.iter().any(|arg| ELSEWHERE.contains(&arg.as_str()))
}

/// An invalid firewall argument also needs the child's exit status, even
/// when it was given to a command other than silent install.
fn waits_for_install_result(args: &[String]) -> bool {
    if is_silent_install(args) {
        return true;
    }
    #[cfg(any(windows, test))]
    return firewall_rules_option::firewall_rules_override(args.iter().map(String::as_str), false)
        .is_err();
    #[cfg(not(any(windows, test)))]
    false
}

/// Waits for `child` until it ends or `limit` passes; past the limit the
/// child keeps running and the wait ends with a timeout error.
fn wait_within(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> std::io::Result<std::process::ExitStatus> {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if start.elapsed() >= limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("the install did not end within {} seconds", limit.as_secs()),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The launcher's exit status for a silent install: the app's own; 1 when
/// the launcher could not unpack it (`started` None), it didn't start, its
/// status couldn't be read, or it didn't end within `limit`.
fn silent_install_status(
    started: Option<Option<std::process::Child>>,
    limit: std::time::Duration,
) -> i32 {
    let Some(Some(mut child)) = started else {
        return 1;
    };
    let output_closed = pass_output_on(&mut child);
    let status = match wait_within(&mut child, limit) {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    // The app's last words are on their way; a program it started, such as
    // the tray, can hold its output open for good
    let _ = output_closed.recv_timeout(OUTPUT_GRACE);
    status
}

/// How long the launcher waits for the rest of the app's output once the
/// app ended.
const OUTPUT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

fn main() -> Result<(), String> {
    let mut args = Vec::new();
    let mut arg_exe = Default::default();
    let mut i = 0;
    for arg in std::env::args() {
        if i == 0 {
            arg_exe = arg.clone();
        } else {
            args.push(arg);
        }
        i += 1;
    }
    let click_setup = args.is_empty() && arg_exe.to_lowercase().ends_with("install.exe");
    #[cfg(windows)]
    let quick_support = args.is_empty() && win::is_quick_support_exe(&arg_exe);
    #[cfg(not(windows))]
    let quick_support = false;

    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--update") {
        if let Err(err) = win::schedule_verified_update_cleanup() {
            eprintln!("Failed to schedule verified update file cleanup: {}", err);
        }
    }

    // Roll-out tools read the install status. Also wait when the app
    // needs to report an invalid firewall option outside silent install.
    let wait_for_result = waits_for_install_result(&args);
    let mut ui = false;
    let reader = BinaryReader::new()?;
    let exe = setup(
        reader,
        None,
        click_setup || args.contains(&"--silent-install".to_owned()),
        &args,
        &mut ui,
    );
    if wait_for_result {
        let started = exe.map(|exe| execute_waited(exe, args, ui));
        std::process::exit(silent_install_status(started, SILENT_INSTALL_LIMIT));
    }
    if let Some(exe) = exe {
        if click_setup {
            args = vec!["--install".to_owned()];
        } else if quick_support {
            args = vec!["--quick_support".to_owned()];
        }
        let _child = execute(exe, args, ui);
        // The loading window stays until the client shows its own.
        #[cfg(windows)]
        if let (true, Some(mut child)) = (ui, _child) {
            win::wait_for_window(&mut child);
        }
    }
    Ok(())
}

#[cfg(windows)]
mod win {
    use std::{fs, os::windows::process::CommandExt, path::Path, process::Command};

    /// Keeps the launcher's standard output and error out of the processes
    /// it starts from now on.
    pub(super) fn keep_output_handles() {
        use winapi::um::{
            handleapi::{SetHandleInformation, INVALID_HANDLE_VALUE},
            processenv::GetStdHandle,
            winbase::{HANDLE_FLAG_INHERIT, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE},
        };
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            unsafe {
                let handle = GetStdHandle(which);
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }

    /// Waits until `child` shows a window (then a moment more, while the
    /// client fades it in), ends, or 30 seconds pass.
    pub(super) fn wait_for_window(child: &mut std::process::Child) {
        use std::time::{Duration, Instant};
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(30) {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            if has_visible_window(child.id()) {
                std::thread::sleep(Duration::from_millis(500));
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn has_visible_window(pid: u32) -> bool {
        use winapi::shared::{
            minwindef::{BOOL, LPARAM, TRUE},
            windef::HWND,
        };
        use winapi::um::winuser::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible};

        struct Search {
            pid: u32,
            found: bool,
        }
        unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
            let search = &mut *(data as *mut Search);
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == search.pid && IsWindowVisible(hwnd) != 0 {
                search.found = true;
                return 0;
            }
            TRUE
        }
        let mut search = Search { pid, found: false };
        unsafe {
            EnumWindows(Some(visit), &mut search as *mut Search as LPARAM);
        }
        search.found
    }

    // Used for privacy mode(magnifier impl).
    pub const RUNTIME_BROKER_EXE: &'static str = "C:\\Windows\\System32\\RuntimeBroker.exe";

    pub(super) fn schedule_verified_update_cleanup() -> std::io::Result<()> {
        use windows::{
            core::{HSTRING, PCWSTR},
            Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT},
        };

        let current_exe = std::env::current_exe()?;
        let is_verified_update = current_exe
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with(super::VERIFIED_UPDATE_FILE_PREFIX) && name.ends_with(".exe")
            });
        if !is_verified_update {
            return Ok(());
        }

        unsafe {
            MoveFileExW(
                &HSTRING::from(current_exe.as_path()),
                PCWSTR::null(),
                MOVEFILE_DELAY_UNTIL_REBOOT,
            )
        }
        .map_err(std::io::Error::other)
    }

    pub(super) fn copy_runtime_broker(dir: &Path, tgt: &str) {
        let src = RUNTIME_BROKER_EXE;
        let target_file = dir.join(tgt);
        if target_file.exists() {
            if let (Ok(src_file), Ok(tgt_file)) = (fs::read(src), fs::read(&target_file)) {
                let src_md5 = format!("{:x}", md5::compute(&src_file));
                let tgt_md5 = format!("{:x}", md5::compute(&tgt_file));
                if src_md5 == tgt_md5 {
                    return;
                }
            }
        }
        let _allow_err = Command::new("taskkill")
            .args(&["/F", "/IM", tgt])
            .creation_flags(winapi::um::winbase::CREATE_NO_WINDOW)
            .output();
        let _allow_err = std::fs::copy(src, &format!("{}\\{}", dir.to_string_lossy(), tgt));
    }

    /// Check if the executable is a Quick Support version.
    /// Note: This function must be kept in sync with `src/core_main.rs`.
    #[inline]
    pub(super) fn is_quick_support_exe(exe: &str) -> bool {
        let exe = exe.to_lowercase();
        exe.contains("-qs-") || exe.contains("-qs.exe") || exe.contains("_qs.exe")
    }
}

#[cfg(test)]
mod meta_tests {
    use super::*;

    #[test]
    fn the_broker_carries_the_clients_name() {
        assert_eq!(runtime_broker_exe("neodesk.exe"), "RuntimeBroker_neodesk.exe");
        assert_eq!(runtime_broker_exe("bin/NeoDesk.exe"), "RuntimeBroker_neodesk.exe");
        assert_eq!(runtime_broker_exe(""), "RuntimeBroker_rustdesk.exe");
    }

    #[test]
    fn resolve_within_rejects_paths_that_escape() {
        let base = Path::new("/base");
        assert_eq!(
            resolve_within(base, "./data/logo.png"),
            Some(base.join("data").join("logo.png"))
        );
        assert_eq!(
            resolve_within(base, ".\\data\\logo.png"),
            Some(base.join("data").join("logo.png"))
        );
        // meta.toml is user-writable, so these must not reach remove_file.
        assert_eq!(resolve_within(base, "../../etc/passwd"), None);
        assert_eq!(resolve_within(base, "/etc/passwd"), None);
        assert_eq!(resolve_within(base, "C:\\Windows\\System32\\x.dll"), None);
        assert_eq!(resolve_within(base, "."), None);
        assert_eq!(resolve_within(base, ""), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn exits_with(code: i32) -> std::process::Command {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", &format!("exit {code}")]);
            c
        } else {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", &format!("exit {code}")]);
            c
        };
        cmd.stdout(Stdio::null());
        cmd
    }

    /// A silent install's failure reaches the launcher's caller (#1018).
    #[test]
    fn a_silent_install_passes_the_apps_exit_status_on() {
        let run = |code: i32| {
            silent_install_status(Some(exits_with(code).spawn().ok()), Duration::from_secs(30))
        };
        assert_eq!(run(0), 0);
        assert_eq!(run(1), 1);
        assert_eq!(run(3), 3);
        assert_eq!(silent_install_status(Some(None), Duration::from_secs(30)), 1, "the app didn't start");
        assert_eq!(silent_install_status(None, Duration::from_secs(30)), 1, "no folder to unpack the app into");
    }

    /// A silent install that hangs fails within the launcher's limit instead
    /// of holding the roll-out tool forever.
    #[test]
    fn a_silent_install_that_hangs_fails_at_the_limit() {
        let mut sleeper = if cfg!(windows) {
            let mut c = std::process::Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = std::process::Command::new("sleep");
            c.arg("30");
            c
        };
        sleeper.stdout(Stdio::null());
        let child = sleeper.spawn().unwrap();
        let pid = child.id();
        let start = Instant::now();
        assert_eq!(silent_install_status(Some(Some(child)), Duration::from_millis(300)), 1);
        assert!(start.elapsed() < Duration::from_secs(5), "waited {:?}", start.elapsed());
        #[cfg(unix)]
        std::process::Command::new("kill").arg(pid.to_string()).status().ok();
        #[cfg(windows)]
        std::process::Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).status().ok();
    }

    /// The launcher of the next test: a process of its own, as its output
    /// has to close when it ends.
    #[test]
    fn launcher_of_a_hanging_install() {
        if std::env::var_os("ND_TEST_HANGING_INSTALL").is_none() {
            return;
        }
        let (app, args) = if cfg!(windows) {
            ("cmd", vec!["/c", "echo from the app& ping -n 8 127.0.0.1"])
        } else {
            ("sh", vec!["-c", "echo from the app; sleep 8"])
        };
        let app = execute_waited(app.into(), args.into_iter().map(str::to_owned).collect(), false);
        std::process::exit(silent_install_status(Some(app), Duration::from_millis(700)));
    }

    /// A caller that reads the launcher's output until it closes is done at
    /// the launcher's limit, although the app runs on (#1161).
    #[test]
    fn a_hanging_install_does_not_hold_the_callers_output() {
        let start = Instant::now();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::launcher_of_a_hanging_install", "--nocapture"])
            .env("ND_TEST_HANGING_INSTALL", "1")
            .output()
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(5), "waited {:?}", start.elapsed());
        assert_eq!(out.status.code(), Some(1));
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("from the app"), "{said}");
    }

    #[test]
    fn the_launcher_waits_for_a_refused_firewall_option() {
        let args = |line: &str| line.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        assert!(waits_for_install_result(&args("--install FIREWALLRULES=0")));
        assert!(waits_for_install_result(&args("--elevate /FIREWALLRULES=0")));
        assert!(waits_for_install_result(&args("--silent-install FIREWALLRULES=0")));
        assert!(!waits_for_install_result(&args("--connect firewall-lab")));
    }

    /// The launcher waits only for the commands the app runs as its silent
    /// install, so it never holds the service or a connection (#1018).
    #[test]
    fn the_launcher_waits_for_the_apps_silent_install_only() {
        let args = |line: &str| line.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        for line in [
            "--silent-install",
            "--silent-install --debug",
            "--elevate --silent-install",
            "--no-server --quick_support --silent-install",
        ] {
            assert!(is_silent_install(&args(line)), "{line}");
        }
        for line in [
            "",
            "--service --silent-install",
            "--install --silent-install",
            "--silent-install --noinstall",
            "--silent-install --connect 123456789",
            "--silent-install --rdp",
            "--silent-installer",
        ] {
            assert!(!is_silent_install(&args(line)), "{line}");
        }
    }

    /// The app learns which process is the launcher, so an install it runs
    /// spares the launcher that waits for it (#1018).
    #[test]
    fn the_app_hears_the_launchers_process_id() {
        let cmd = app_command(PathBuf::from("neodesk.exe"), vec!["--silent-install".into()], false);
        let pid = std::process::id().to_string();
        assert!(
            cmd.get_envs().any(|(key, value)| key == LAUNCHER_PID_ENV_KEY && value == Some(pid.as_ref())),
            "{:?}",
            cmd.get_envs().collect::<Vec<_>>()
        );
    }
}
