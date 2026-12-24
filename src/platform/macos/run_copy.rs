//! The background service and the copy of the app it runs from
//! (service_copy.rs): takes in what the install and the updates bring, and a
//! new version someone dragged to /Applications.

use super::{
    bundle_layout, get_bundle_id, is_root, job_names, job_stem, read_bundle_plist_value,
    renamed_bundle, service_copy, validate_update_tree, write_plists,
};
use hbb_common::{anyhow::anyhow, bail, libc, log, ResultType};
use std::{
    collections::HashSet,
    ffi::OsStr,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// The team that signs NeoDesk's releases (scripts/macos_codesign.sh).
const NEODESK_TEAM: &str = "8ZANF9LQ39";
/// The version of the build in its Info.plist. CFBundleShortVersionString
/// has no suffix of a release candidate, and is Desktop's in a Companion.
const VERSION_KEY: &str = "NDVersion";
/// How often the service looks at /Applications.
const LOOK: Duration = Duration::from_secs(60);
/// A new version waits this long for the end of the sessions.
const PATIENCE: Duration = Duration::from_secs(24 * 3600);
/// The longest a system tool may take, for a folder nobody vouches for.
const TOOL_LIMIT: Duration = Duration::from_secs(600);

fn library() -> &'static Path {
    Path::new(service_copy::LIBRARY)
}

fn copy_of_app() -> PathBuf {
    service_copy::bundle(library(), &crate::get_app_name())
}

fn app_in_applications() -> PathBuf {
    PathBuf::from(renamed_bundle::bundle_of(&crate::get_app_name()))
}

/// Whether a program is one of the copy.
pub fn is_in_copy(program: &Path) -> bool {
    program.starts_with(copy_of_app())
}

fn runs_from_copy() -> bool {
    std::env::current_exe().map_or(false, |exe| is_in_copy(&exe))
}

/// Whether launchd starts the copy. The jobs of a release from before it
/// start the app in /Applications.
pub fn jobs_start_copy() -> bool {
    std::fs::read_to_string(job_names::daemon_plist(&job_stem()))
        .map_or(false, |plist| service_copy::starts_copy(&plist, &crate::get_app_name()))
}

/// Whether an administrator has to install the service again: launchd still
/// starts the app in /Applications, and the service has had the time to
/// change that by itself.
pub fn needs_install() -> bool {
    lazy_static::lazy_static! {
        static ref STARTED: Instant = Instant::now();
    }
    STARTED.elapsed() > Duration::from_secs(90) && !jobs_start_copy()
}

/// The team that signed this running program, as the kernel knows it. None
/// for a build nobody signed with a certificate.
pub fn own_team() -> Option<String> {
    extern "C" {
        fn csops(pid: libc::pid_t, ops: libc::c_uint, addr: *mut libc::c_void, size: usize) -> libc::c_int;
    }
    const CS_OPS_TEAMID: libc::c_uint = 14;
    // Eight bytes of kind and length, then the text and its zero
    const HEADER: usize = 8;
    let mut buffer = [0u8; 256];
    let done = unsafe {
        csops(libc::getpid(), CS_OPS_TEAMID, buffer.as_mut_ptr() as *mut _, buffer.len())
    };
    if done != 0 {
        return None;
    }
    let text = &buffer[HEADER..];
    let end = text.iter().position(|byte| *byte == 0)?;
    std::str::from_utf8(&text[..end]).ok().filter(|team| !team.is_empty()).map(str::to_owned)
}

pub fn signed_by_neodesk() -> bool {
    own_team().as_deref() == Some(NEODESK_TEAM)
}

/// What an app has to be signed with to be a version of this one, None when
/// nobody signed this one.
pub fn own_requirement() -> Option<String> {
    service_copy::requirement(&own_identifier()?, &own_team()?)
}

fn own_identifier() -> Option<String> {
    // The service is no app of its own: its bundle has the identifier
    std::env::current_exe()
        .ok()
        .and_then(|exe| service_copy::bundle_of_program(&exe))
        .and_then(|bundle| read_bundle_plist_value(&bundle, "CFBundleIdentifier").ok())
        .or_else(get_bundle_id)
}

/// What an update has to be signed with: as the copy that runs as root, else
/// as the program that asks for the update.
pub fn installed_requirement() -> Option<String> {
    let signed = Command::new("/usr/bin/codesign")
        .args(["-d", "--verbose=2"])
        .arg(copy_of_app())
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&signed.stderr);
    let value = |name: &str| text.lines().find_map(|line| line.strip_prefix(name)).map(str::to_owned);
    match value("TeamIdentifier=") {
        Some(team) if signed.status.success() && team != "not set" => {
            service_copy::requirement(&value("Identifier=")?, &team)
        }
        _ => own_requirement(),
    }
}

/// Holds an app against `requirement`, with everything in it.
pub fn check_signature(app: &Path, requirement: &str) -> Result<(), String> {
    let output = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R", requirement])
        .arg(app)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("codesign: {err}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "its signature doesn't verify: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn run_tool(tool: &str, args: &[&OsStr]) -> Result<(), String> {
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("{tool}: {err}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{tool}: {status}")),
            Ok(None) if started.elapsed() < TOOL_LIMIT => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                child.kill().ok();
                child.wait().ok();
                return Err(format!("{tool} took too long"));
            }
            Err(err) => return Err(format!("{tool}: {err}")),
        }
    }
}

/// Checks root's copy of an app: a whole app of this name, signed as this
/// one when somebody signed this one.
fn check_copy(copy: &Path) -> Result<(), String> {
    bundle_layout::check(copy, &crate::get_app_name())?;
    if !copy.join("Contents/MacOS/service").is_file() {
        return Err("it has no service".to_owned());
    }
    validate_update_tree(copy, None).map_err(|err| err.to_string())?;
    match own_requirement() {
        Some(requirement) => check_signature(copy, &requirement),
        None => Ok(()),
    }
}

/// Makes the app this program lies in the copy that runs as root. The
/// install and the updates call it through `--write-plists`, after they
/// checked the app; nothing to do for the copy itself.
pub fn place_own() -> ResultType<()> {
    if !is_root() {
        bail!("only root can place the copy that runs as root");
    }
    let exe = std::env::current_exe()?;
    if is_in_copy(&exe) {
        return Ok(());
    }
    let Some(own) = service_copy::bundle_of_program(&exe) else {
        bail!("{} is in no app", exe.display());
    };
    service_copy::take(library(), &crate::get_app_name(), &own, &check_copy, &run_tool)
        .map_err(|err| anyhow!("the copy that runs as root: {err}"))?;
    log::info!("The copy that runs as root is the one of {}", own.display());
    Ok(())
}

/// The version of an app. What isn't an app of its own files has none.
fn version_of(app: &Path) -> String {
    if bundle_layout::check(app, &crate::get_app_name()).is_err() {
        return String::new();
    }
    [VERSION_KEY, "CFBundleShortVersionString"]
        .iter()
        .find_map(|key| read_bundle_plist_value(app, key).ok())
        .unwrap_or_default()
}

/// In the root service, for as long as it runs.
pub fn watch() {
    if !is_root() {
        return;
    }
    let started = std::thread::Builder::new().name("run-copy".to_owned()).spawn(|| {
        if runs_from_copy() {
            look_at_applications();
        } else {
            std::thread::sleep(Duration::from_secs(5));
            move_into_copy();
        }
    });
    if let Err(err) = started {
        log::error!("The watch over /Applications did not start: {err}");
    }
}

/// launchd started the app in /Applications, by the files of a release from
/// before the copy. A build somebody signed moves itself; for another one
/// the app asks for an administrator ([`needs_install`]).
fn move_into_copy() {
    if own_requirement().is_none() {
        log::warn!("The service runs from /Applications until an administrator installs it again: nobody signed this build");
        return;
    }
    while update_runs() {
        std::thread::sleep(LOOK);
    }
    if let Err(err) = write_plists() {
        log::error!("The service stays in /Applications: {err}");
        return;
    }
    log::info!("The service moves to the copy that runs as root");
    start_anew();
}

fn update_runs() -> bool {
    let names: Vec<String> = std::fs::read_dir(renamed_bundle::APPLICATIONS)
        .map(|dir| dir.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    job_names::update_leftovers(&app_in_applications().to_string_lossy(), &names)
}

fn look_at_applications() {
    let (app, name) = (app_in_applications(), crate::get_app_name());
    let own = version_of(&copy_of_app());
    // What was refused, by its version and its time, isn't tried again
    let mut refused = HashSet::new();
    let mut waits: Option<Instant> = None;
    let mut gone = service_copy::Gone::default();
    let mut first = true;
    let mut settled = false;
    let begin = Instant::now();
    loop {
        // An update that brought this version may still go back to the one before
        if !settled && begin.elapsed() > Duration::from_secs(900) {
            settled = true;
            if let Err(err) = service_copy::settle(library(), &name) {
                log::warn!("The copy of before stays: {err}");
            }
        }
        let there = match std::fs::symlink_metadata(&app) {
            _ if update_runs() => None,
            Ok(found) => Some(found.is_dir()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::read_dir(renamed_bundle::APPLICATIONS).is_ok().then_some(false)
            }
            Err(_) => None,
        };
        // On a managed Mac deleting the app is no way out of the management
        if gone.tick(there, LOOK) && !crate::onboard::is_installed_companion() {
            log::warn!("{} has been gone for an hour: the service removes itself", app.display());
            remove_itself();
            return;
        }
        if there == Some(true) {
            let version = version_of(&app);
            let seen = (version.clone(), changed_at(&app));
            if service_copy::newer(&version, &own) && !refused.contains(&seen) {
                let since = *waits.get_or_insert_with(Instant::now);
                // At its start the service takes it at once, so a Mac that
                // always has a session gets it too
                if first || since.elapsed() > PATIENCE || crate::updater::has_no_active_conns_ipc() {
                    log::info!("Version {version} lies in /Applications, the service runs {own}");
                    match take_in(&app, &own) {
                        Ok(()) => {
                            start_anew();
                            return;
                        }
                        Err(err) => {
                            log::warn!("The service stays with {own}: {err}");
                            refused.insert(seen);
                            waits = None;
                        }
                    }
                }
            } else {
                waits = None;
            }
        }
        first = false;
        std::thread::sleep(LOOK);
    }
}

fn changed_at(app: &Path) -> Option<std::time::SystemTime> {
    std::fs::symlink_metadata(app.join("Contents/Info.plist")).and_then(|found| found.modified()).ok()
}

/// Takes in a newer version from /Applications without an administrator:
/// only one signed as the copy that runs, and only a higher one. Then the
/// new version writes the launchd files.
fn take_in(app: &Path, own: &str) -> ResultType<()> {
    let Some(requirement) = own_requirement() else {
        bail!("nobody signed this build, so an administrator has to install the new one");
    };
    let accept = |copy: &Path| {
        check_copy(copy)?;
        check_signature(copy, &requirement)?;
        // Looked up again in the copy: the app can have changed since
        let version = version_of(copy);
        if !service_copy::newer(&version, own) {
            return Err(format!("{version} is not above {own}"));
        }
        Ok(())
    };
    service_copy::take(library(), &crate::get_app_name(), app, &accept, &run_tool)
        .map_err(|err| anyhow!(err))?;
    let written = Command::new(copy_of_app().join("Contents/MacOS/service"))
        .arg("--write-plists")
        .stdin(Stdio::null())
        .status();
    if !written.map_or(false, |status| status.success()) {
        run_tool("/bin/sh", &[OsStr::new("-c"), OsStr::new(&service_copy::restore_commands(&crate::get_app_name()))])
            .map_err(|err| anyhow!("the new version did not start, and the one before is not back: {err}"))?;
        bail!("the new version did not write the launchd files");
    }
    Ok(())
}

/// Has launchd read the file of the service again and start it. The sessions
/// of the signed-in people run in a process of their own and go on.
fn start_anew() {
    let stem = job_stem();
    detached(&format!(
        "launchctl bootout system/{label} 2>/dev/null || true; \
         for _ in $(/usr/bin/seq 1 30); do launchctl print system/{label} >/dev/null 2>&1 || break; sleep 1; done; \
         launchctl bootstrap system '{plist}' 2>/dev/null || launchctl load -w '{plist}'",
        label = job_names::daemon_label(&stem),
        plist = job_names::daemon_plist(&stem),
    ));
}

/// Removes the service, its launchd files and the copy. The settings stay.
fn remove_itself() {
    crate::resource_control::lift();
    let stem = job_stem();
    let agents = super::get_logged_in_uids()
        .iter()
        .map(|uid| format!("launchctl bootout gui/{uid}/{} 2>/dev/null || true; ", job_names::agent_label(&stem)))
        .collect::<String>();
    detached(&format!(
        "{agents}/bin/rm -f '{agent}' '{daemon}'; {copy}; launchctl bootout system/{label} 2>/dev/null || true",
        agent = job_names::agent_plist(&stem),
        daemon = job_names::daemon_plist(&stem),
        copy = service_copy::remove_commands(&crate::get_app_name()),
        label = job_names::daemon_label(&stem),
    ));
}

/// Runs shell commands that end this service, so in a group of their own.
fn detached(commands: &str) {
    let started = Command::new("/bin/sh")
        .args(["-c", &format!("sleep 1; {commands}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if let Err(err) = started {
        log::error!("The service could not start anew: {err}");
    }
}

/// `service --agent`, which launchd starts in each session: becomes the
/// app's `--server`. The signed-in person gets the app in /Applications. At
/// the login window this is root, and root gets the copy.
pub fn run_agent() -> i32 {
    let Some(copy) = std::env::current_exe().ok().and_then(|exe| service_copy::bundle_of_program(&exe)) else {
        return 1;
    };
    // The app's name without its settings, which a launcher needn't read
    let Some(name) = copy.file_stem().map(|name| name.to_owned()) else {
        return 1;
    };
    let app = if unsafe { libc::geteuid() } == 0 {
        copy
    } else {
        hide_from_launch_services(&copy);
        Path::new(renamed_bundle::APPLICATIONS).join(copy.file_name().unwrap_or_default())
    };
    let err = Command::new(app.join("Contents/MacOS").join(name)).arg("--server").exec();
    eprintln!("{}: {err}", app.display());
    // launchd starts a job again that failed: a new version may be on its
    // way to /Applications
    std::thread::sleep(Duration::from_secs(10));
    1
}

/// Takes the copy out of the list of apps macOS opens links and files with: a
/// program that runs from a bundle puts the bundle there, and this one just
/// did. The person's app is the one in /Applications. Again in every session,
/// a little later, so it comes after macOS.
fn hide_from_launch_services(copy: &Path) {
    const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
    // The shell ends at once, and what it leaves is no child of the app
    let started = Command::new("/bin/sh")
        .args(["-c", "(/bin/sleep 10; \"$0\" -u \"$1\") >/dev/null 2>&1 &", LSREGISTER])
        .arg(copy)
        .stdin(Stdio::null())
        .status();
    if let Err(err) = started {
        eprintln!("{}: {err}", copy.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test program is signed by nobody, and so is a copy of a system
    /// tool without its signature.
    #[test]
    fn the_team_and_the_signature_come_from_the_system() {
        assert_eq!(own_team(), None);
        assert!(!signed_by_neodesk());
        assert_eq!(own_requirement(), None);
        let apple = Path::new("/usr/bin/true");
        assert!(check_signature(apple, "=anchor apple").is_ok());
        let ours = service_copy::requirement("com.apple.true", NEODESK_TEAM).unwrap();
        assert!(check_signature(apple, &ours).is_err());
    }
}
