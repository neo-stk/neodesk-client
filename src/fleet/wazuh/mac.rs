//! The Wazuh agent on macOS: its launchd job, its package's receipt and
//! the file the package's scripts take the manager from. Measured on the
//! 4.10.5 and 4.14.11 packages (docs/wazuh-agent-job.md, "macOS").

use std::{
    io::Write,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use super::agent::{failed, Deadline, Failed, Paths, Service};
use super::text;
use crate::fleet::process;

const JOB: &str = "system/com.wazuh.agent";
const PLIST: &str = "/Library/LaunchDaemons/com.wazuh.agent.plist";
/// Packages up to 4.13 keep their launcher here
const STARTUP_ITEM: &str = "/Library/StartupItems/WAZUH";
const RECEIPT: &str = "com.wazuh.pkg.wazuh-agent";
const LAUNCHCTL: &str = "/bin/launchctl";
const PKGUTIL: &str = "/usr/sbin/pkgutil";
const DSCL: &str = "/usr/bin/dscl";

/// Where the package's postinstall looks for its settings. It runs the
/// file as root's shell script, and the older packages do so whoever wrote
/// it, in a folder where everybody can put one.
const ENVIRONMENT: &str = "/tmp/wazuh_envs";

/// An installation gets at least this long. Apple's installer has the work done
/// by a service of the system, which goes on when the installer is ended.
pub const INSTALL_TIME: Duration = Duration::from_secs(180);

/// [`ENVIRONMENT`] as this job's own: removed when dropped.
pub struct Environment(std::path::PathBuf);

impl Environment {
    /// The installation may still go on and read it. Without it anybody could
    /// put one in its place, so it stays: it is root's, holds no secret, and
    /// goes with the next installation or start of the Mac.
    pub fn stays(self) {
        std::mem::forget(self);
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Whether nobody but root can replace root's files in a folder, as in `/tmp`:
/// it is root's and has the sticky bit, or nobody else writes there at all.
fn keeps_roots_files(uid: u32, mode: u32) -> bool {
    uid == 0 && (mode & 0o022 == 0 || mode & 0o1000 != 0)
}

/// Takes the place of whatever is at `path` with a new file of ours that
/// holds `text`. Made anew and never followed: once it is there, the
/// folder's sticky bit keeps others from replacing it.
fn own_file(path: &Path, text: &str) -> std::io::Result<Environment> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(hbb_common::libc::O_NOFOLLOW)
        .open(path)?;
    let own = Environment(path.to_owned());
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(own)
}

/// The settings for the package's scripts: the manager on a fresh install,
/// nothing on an upgrade. The address passed text::check_address, so it
/// holds nothing a shell reads.
fn environment_text(manager: Option<(&str, u16)>) -> String {
    match manager {
        Some((address, port)) => format!("WAZUH_MANAGER='{address}'\nWAZUH_MANAGER_PORT='{port}'\n"),
        None => String::new(),
    }
}

/// Puts the package's settings file in place, also when there is nothing
/// to say: an installer must never read somebody else's.
pub fn environment(manager: Option<(&str, u16)>) -> Result<Environment, Failed> {
    use std::os::unix::fs::MetadataExt;
    let folder = Path::new(ENVIRONMENT).parent().unwrap_or(Path::new("/"));
    if !std::fs::metadata(folder).map_or(false, |found| keeps_roots_files(found.uid(), found.mode())) {
        return Err(failed(
            "install_failed",
            format!("{} has other rights than macOS gives it, so the installer's settings aren't safe there.", folder.display()),
        ));
    }
    own_file(Path::new(ENVIRONMENT), &environment_text(manager)).map_err(|err| {
        failed(
            "install_failed",
            format!("The installer's settings can't be written: {err}"),
        )
    })
}

fn loaded(limit: Duration) -> bool {
    process::quick(LAUNCHCTL, &["print", JOB], limit).is_ok()
}

/// Runs `wazuh-control`, only while nobody but root can change it or a folder
/// on the way to it.
fn control(p: &Paths, args: &[&str], limit: Duration) {
    let program = p.dir.join("bin/wazuh-control");
    if let Some(open) = program.ancestors().find(|part| !only_roots(part)) {
        hbb_common::log::warn!("wazuh agent: wazuh-control isn't run, {} isn't root's alone", open.display());
        return;
    }
    let _ = process::quick(&program.to_string_lossy(), args, limit);
}

fn only_roots(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .map_or(false, |found| found.uid() == 0 && !found.file_type().is_symlink() && found.mode() & 0o022 == 0)
}

/// The state of the agent itself. launchd's job is a launcher that runs on
/// when the agent ended, so the agent's own process counts. A file it left
/// behind can name the number of another process by now.
pub fn service(p: &Paths) -> Service {
    let Ok(entries) = std::fs::read_dir(p.dir.join("var/run")) else {
        return Service::Unknown;
    };
    let alive = entries
        .flatten()
        .filter_map(|e| agent_pid(&e.file_name().to_string_lossy()))
        .any(|pid| program_of(pid).as_deref() == Some(p.dir.join("bin/wazuh-agentd").as_path()));
    if alive {
        Service::Running
    } else {
        Service::Stopped
    }
}

/// The program a process runs.
fn program_of(pid: i32) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use hbb_common::libc;
        use std::os::unix::ffi::OsStringExt;
        let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        buffer.truncate(usize::try_from(len).ok().filter(|len| *len > 0)?);
        Some(std::ffi::OsString::from_vec(buffer).into())
    }
    // For the tests, which run on Linux
    #[cfg(not(target_os = "macos"))]
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// The process id in the name of the agent's pid file,
/// `wazuh-agentd-<pid>.pid`.
fn agent_pid(name: &str) -> Option<i32> {
    name.strip_prefix("wazuh-agentd-")?
        .strip_suffix(".pid")?
        .parse()
        .ok()
        .filter(|pid| *pid > 0)
}

/// Stops the agent and takes its job out of launchd, and waits until both
/// are gone: launchd starts no job of a name it still holds.
pub fn stop(p: &Paths, deadline: Deadline) {
    let limit = || deadline.cap(Duration::from_secs(60));
    control(p, &["stop"], limit());
    if !loaded(limit()) {
        return;
    }
    let _ = process::quick(LAUNCHCTL, &["bootout", JOB], limit());
    let until = Instant::now() + deadline.cap(Duration::from_secs(40));
    while loaded(limit()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Starts the agent through launchd, from the beginning when it runs.
pub fn start(p: &Paths, deadline: Deadline) -> Result<(), String> {
    stop(p, deadline);
    let limit = deadline.cap(Duration::from_secs(60));
    if limit.is_zero() {
        return Err("the job's time is up".to_owned());
    }
    let _ = process::quick(LAUNCHCTL, &["enable", JOB], limit);
    process::quick(LAUNCHCTL, &["bootstrap", "system", PLIST], limit)?;
    let until = Instant::now() + deadline.cap(Duration::from_secs(60));
    while Instant::now() < until {
        if service(p) == Service::Running {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("launchd started its job, but the agent doesn't run".to_owned())
}

pub fn package_known(limit: Duration) -> bool {
    process::quick(PKGUTIL, &["--pkg-info", RECEIPT], limit).is_ok()
}

/// Whether launchd's part of the agent is here.
pub fn job_present() -> bool {
    [PLIST, STARTUP_ITEM]
        .iter()
        .any(|path| std::fs::symlink_metadata(path).is_ok())
}

/// The installer for a package.
pub fn installer(file: &Path) -> Command {
    let mut command = Command::new("/usr/sbin/installer");
    command.arg("-pkg").arg(file).args(["-target", "/"]);
    command
}

/// Uninstalls the agent. macOS has no uninstaller for a package: these are
/// the steps Wazuh documents, the agent's folder last (agent.rs).
pub fn uninstall(p: &Paths, deadline: Deadline) -> Result<(), Failed> {
    let limit = || deadline.cap(Duration::from_secs(60));
    stop(p, deadline);
    if service(p) == Service::Running {
        return Err(failed("uninstall_failed", "The Wazuh agent doesn't stop."));
    }
    for path in [PLIST, STARTUP_ITEM] {
        let gone = match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
            Ok(_) => std::fs::remove_file(path),
            Err(_) => Ok(()),
        };
        gone.map_err(|err| {
            failed(
                "uninstall_failed",
                format!("{path} can't be removed: {}", err.kind()),
            )
        })?;
    }
    super::agent::remove_folder(p).map_err(|err| {
        failed(
            "uninstall_failed",
            format!(
                "The agent's folder can't be removed: {}",
                super::files::unsafe_reason(&err)
                    .map(str::to_owned)
                    .unwrap_or_else(|| err.kind().to_string())
            ),
        )
    })?;
    // An account of a person can have that name too
    let user = process::quick(DSCL, &[".", "-read", "/Users/wazuh", "NFSHomeDirectory", "UserShell"], limit());
    let accounts: &[&str] = match user {
        Ok(user) if !is_packages_account(&user) => &[],
        _ => &["/Users/wazuh", "/Groups/wazuh"],
    };
    for account in accounts {
        if let Err(out) = process::quick(DSCL, &[".", "-delete", account], limit()) {
            hbb_common::log::warn!(
                "wazuh agent: {account} stayed after the uninstall: {}",
                text::cut(out.trim(), 200)
            );
        }
    }
    if package_known(limit()) {
        process::quick(PKGUTIL, &["--forget", RECEIPT], limit()).map_err(|out| {
            failed(
                "uninstall_failed",
                format!("The package's receipt can't be removed: {}", text::cut(out.trim(), 500)),
            )
        })?;
    }
    Ok(())
}

/// Whether dscl describes the account Wazuh's package makes: one nobody signs
/// in with.
fn is_packages_account(user: &str) -> bool {
    let has = |key: &str, value: &str| user.lines().any(|line| line.trim() == format!("{key}: {value}"));
    has("NFSHomeDirectory", "/var/wazuh") && has("UserShell", "/usr/bin/false")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// A file somebody planted for the installer to run as root is neither
    /// kept nor written through.
    #[test]
    fn the_installers_settings_are_always_ours() {
        let dir = std::env::temp_dir().join(format!("neodesk-wz-env-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wazuh_envs");
        let victim = dir.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let text = environment_text(Some(("wazuh.example.com", 1514)));
        assert_eq!(text, "WAZUH_MANAGER='wazuh.example.com'\nWAZUH_MANAGER_PORT='1514'\n");

        let planted: [&dyn Fn(); 4] = [
            &|| {},
            &|| std::fs::write(&path, "touch /tmp/owned").unwrap(),
            &|| std::os::unix::fs::symlink(&victim, &path).unwrap(),
            &|| std::fs::create_dir_all(path.join("sub")).unwrap(),
        ];
        for plant in planted {
            plant();
            let own = own_file(&path, &text).unwrap();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_file() && meta.nlink() == 1);
            assert_eq!(meta.mode() & 0o777, 0o600);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            drop(own);
            assert!(std::fs::symlink_metadata(&path).is_err(), "it goes after the install");
        }
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_settings_stay_while_the_installation_may_go_on() {
        let path = std::env::temp_dir().join(format!("neodesk-wz-stays-{}", uuid::Uuid::new_v4().simple()));
        own_file(&path, "x").unwrap().stays();
        assert!(path.exists());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn only_the_packages_own_account_goes() {
        assert!(is_packages_account("NFSHomeDirectory: /var/wazuh\nUserShell: /usr/bin/false\n"));
        for person in [
            "NFSHomeDirectory: /Users/wazuh\nUserShell: /bin/zsh\n",
            "NFSHomeDirectory: /var/wazuh\nUserShell: /bin/zsh\n",
            "",
        ] {
            assert!(!is_packages_account(person), "{person}");
        }
    }

    #[test]
    fn the_installers_settings_need_a_folder_where_they_stay_ours() {
        assert!(keeps_roots_files(0, 0o1777));
        assert!(keeps_roots_files(0, 0o755));
        // Without the sticky bit anybody replaces them, and so does the owner
        assert!(!keeps_roots_files(0, 0o777));
        assert!(!keeps_roots_files(501, 0o1777));
    }

    #[test]
    fn a_pid_file_without_its_process_is_a_stopped_agent() {
        assert_eq!(agent_pid("wazuh-agentd-812.pid"), Some(812));
        for other in ["wazuh-execd-812.pid", "wazuh-agentd-.pid", "wazuh-agentd-0.pid", "wazuh-agentd.state"] {
            assert_eq!(agent_pid(other), None, "{other}");
        }
        let root = std::env::temp_dir().join(format!("neodesk-wz-pid-{}", uuid::Uuid::new_v4().simple()));
        let p = super::super::agent::test_paths(&root);
        let run = p.dir.join("var/run");
        std::fs::create_dir_all(&run).unwrap();
        assert_eq!(service(&p), Service::Stopped);
        // The number belongs to another program by now
        std::fs::write(run.join(format!("wazuh-agentd-{}.pid", std::process::id())), "").unwrap();
        assert_eq!(service(&p), Service::Stopped);
        let agent = p.dir.join("bin/wazuh-agentd");
        std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
        std::fs::copy(std::fs::canonicalize("/bin/sleep").unwrap(), &agent).unwrap();
        let mut child = Command::new(&agent).arg("30").spawn().unwrap();
        let file = run.join(format!("wazuh-agentd-{}.pid", child.id()));
        std::fs::write(&file, "").unwrap();
        assert_eq!(service(&p), Service::Running);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(service(&p), Service::Stopped);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
