//! The background service and the copy of the app it runs from
//! (service_copy.rs): takes in what the install and the updates bring, and a
//! new version someone dragged to /Applications.

use super::{
    bundle_layout, get_bundle_id, is_root, job_names, job_stem, managed_file, read_bundle_plist_value,
    renamed_bundle, service_copy, validate_update_tree, write_plists,
};
use hbb_common::{
    anyhow::anyhow,
    bail,
    base64::{engine::general_purpose::STANDARD, Engine as _},
    libc, log, ResultType,
};
use std::{
    collections::HashMap,
    ffi::OsStr,
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

/// The team that signs NeoDesk's releases (scripts/macos_codesign.sh).
const NEODESK_TEAM: &str = "8ZANF9LQ39";
/// The version of the build in its Info.plist. CFBundleShortVersionString is
/// no stand-in for it: that has no suffix of a release candidate, and is
/// Desktop's in a Companion, so an older Companion would count as newer.
const VERSION_KEY: &str = "NDVersion";
/// How often the service looks at /Applications.
const LOOK: Duration = Duration::from_secs(60);
/// A new version waits this long for the end of the sessions.
const PATIENCE: Duration = Duration::from_secs(24 * 3600);
/// A version that was refused is tried again after this long: what was wrong
/// can have been a copy that wasn't through yet, or a full disk.
const AGAIN: Duration = Duration::from_secs(3600);
/// And one that didn't start after this long.
const AGAIN_AFTER_START: Duration = Duration::from_secs(24 * 3600);
/// A version that was taken in is on trial until it has run this long
/// (service_copy::START).
const PROVEN: Duration = Duration::from_secs(300);
/// The one before is kept this long, since an update that brought this one may
/// still go back to it.
const SETTLED: Duration = Duration::from_secs(900);
/// A service that has run for this long doesn't end again and again.
const STEADY: Duration = Duration::from_secs(60);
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

/// Whether launchd starts the copy, and it is there. The jobs of a release
/// from before it start the app in /Applications.
pub fn jobs_start_copy() -> bool {
    let stem = job_stem();
    let app = crate::get_app_name();
    copy_of_app().join("Contents/MacOS/service").is_file()
        && service_copy::starter(library(), &app).is_file()
        && [job_names::daemon_plist(&stem), job_names::agent_plist(&stem)].iter().all(|plist| {
            std::fs::read_to_string(plist)
                .map_or(false, |plist| service_copy::starts_copy(&plist, &app))
        })
}

/// Whether an administrator has to install the service again: launchd still
/// starts the app in /Applications, or the service doesn't run or ends again and
/// again, and it has had the time to change that by itself.
pub fn needs_install() -> bool {
    lazy_static::lazy_static! {
        static ref STARTED: Instant = Instant::now();
    }
    STARTED.elapsed() > Duration::from_secs(90) && (!jobs_start_copy() || is_down())
}

/// Whether the service has not run steadily for some minutes. The home page
/// asks all the time, so a thread of its own looks, now and then.
fn is_down() -> bool {
    struct Seen {
        looked: Option<Instant>,
        steady: Instant,
    }
    lazy_static::lazy_static! {
        static ref SEEN: Mutex<Seen> = Mutex::new(Seen { looked: None, steady: Instant::now() });
    }
    let mut seen = SEEN.lock().unwrap_or_else(|err| err.into_inner());
    if seen.looked.map_or(true, |looked| looked.elapsed() > Duration::from_secs(15)) {
        seen.looked = Some(Instant::now());
        std::thread::spawn(|| {
            if service_age().map_or(false, |age| age >= STEADY) {
                SEEN.lock().unwrap_or_else(|err| err.into_inner()).steady = Instant::now();
            }
        });
    }
    seen.steady.elapsed() > 4 * STEADY
}

/// How long the service has run, None when it doesn't.
fn service_age() -> Option<Duration> {
    let output = Command::new("/bin/ps").args(["-axo", "uid=,etime=,args="]).stdin(Stdio::null()).output().ok()?;
    service_copy::service_age(
        &String::from_utf8_lossy(&output.stdout),
        &copy_of_app().join("Contents/MacOS/service"),
    )
}

/// Waits until the service has run for `steady`. False when it ends meanwhile,
/// or isn't there for a while.
pub fn runs_for(steady: Duration) -> bool {
    let begin = Instant::now();
    let mut last = Duration::ZERO;
    let mut ended = 0;
    let mut missing = 0;
    while begin.elapsed() < steady + Duration::from_secs(30) && ended < 2 && missing < 10 {
        match service_age() {
            Some(age) if age >= steady => return true,
            Some(age) => {
                if age < last {
                    ended += 1;
                }
                (last, missing) = (age, 0);
            }
            None => missing += 1,
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    false
}

/// As `--install-service` asks before it leaves everything as it is.
pub fn service_is_steady() -> bool {
    runs_for(STEADY)
}

/// The team that signed this running program, as the kernel knows it. None
/// for a build nobody signed with a certificate.
pub fn own_team() -> Option<String> {
    super::peer_code::own().team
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

/// Whether every program in an app that passed [`check_signature`] is the one
/// it was signed with, and not another one of ours (service_copy::sealed_code).
pub fn check_programs(app: &Path) -> Result<(), String> {
    let contents = app.join("Contents");
    let resources = std::fs::read_to_string(contents.join("_CodeSignature/CodeResources"))
        .map_err(|err| format!("its signature can't be read: {err}"))?;
    for (name, sealed) in service_copy::sealed_code(&resources)? {
        if name.ends_with(".framework") {
            service_copy::one_version(&contents.join(&name))?;
        }
        let sealed = STANDARD.decode(&sealed).map(hex::encode).map_err(|err| format!("{name}: {err}"))?;
        let said = Command::new("/usr/bin/codesign")
            .args(["-d", "--verbose=4"])
            .arg(contents.join(&name))
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("codesign: {err}"))?;
        if service_copy::code_hash(&String::from_utf8_lossy(&said.stderr)) != Some(sealed.as_str()) {
            return Err(format!("{name} is not the one it was signed with"));
        }
    }
    Ok(())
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
        Some(requirement) => check_signature(copy, &requirement).and_then(|_| check_programs(copy)),
        None => Ok(()),
    }
}

/// Makes the app this program lies in the copy that runs as root. The
/// install and the updates call it through `--write-plists`, after they
/// checked the app; the copy itself only sees that its starter is there.
pub fn place_own() -> ResultType<()> {
    if !is_root() {
        bail!("only root can place the copy that runs as root");
    }
    let exe = std::env::current_exe()?;
    let app = crate::get_app_name();
    if is_in_copy(&exe) {
        renew_starter(false);
        if !service_copy::starter(library(), &app).is_file() {
            bail!("without its starter launchd can't start the service");
        }
        return Ok(());
    }
    let Some(own) = service_copy::bundle_of_program(&exe) else {
        bail!("{} is in no app", exe.display());
    };
    service_copy::take(library(), &app, &own, &check_copy, &trial_name, &run_tool)
        .map_err(|err| anyhow!("the copy that runs as root: {err}"))?;
    // The starter that looks after a copy on trial is the one of before
    if on_trial().is_none() || !service_copy::starter(library(), &app).is_file() {
        service_copy::place_starter(library(), &app, &run_tool).map_err(|err| anyhow!("the starter: {err}"))?;
    }
    log::info!("The copy that runs as root is the one of {}", own.display());
    Ok(())
}

/// The version of an app. What isn't an app of its own files has none, nor has
/// a release from before [`VERSION_KEY`]: it knows nothing of the copy either.
fn version_of(app: &Path) -> String {
    if bundle_layout::check(app, &crate::get_app_name()).is_err() {
        return String::new();
    }
    read_bundle_plist_value(app, VERSION_KEY).unwrap_or_default()
}

/// In the root service, for as long as it runs.
pub fn watch() {
    if !is_root() {
        return;
    }
    let started = std::thread::Builder::new().name("run-copy".to_owned()).spawn(|| {
        if runs_from_copy() {
            // A copy on trial stays with the launchd files that know the way back
            if on_trial().is_none() && renew_plists() {
                start_anew();
            } else {
                look_at_applications();
            }
        } else {
            std::thread::sleep(Duration::from_secs(5));
            move_into_copy();
        }
    });
    if let Err(err) = started {
        log::error!("The watch over /Applications did not start: {err}");
    }
}

/// A version that was taken in finds the launchd files of the one before, which
/// start the copy as well. True when it wrote its own in their place.
fn renew_plists() -> bool {
    if update_runs() || super::plists_are_own() {
        return false;
    }
    match write_plists() {
        Ok(()) => super::plists_are_own(),
        Err(err) => {
            log::warn!("The launchd files stay as they are: {err}");
            false
        }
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

/// Whether the app is in /Applications, None when that can't be said now. A
/// link counts as the app it leads to, which can lie on a disk that isn't
/// connected.
pub fn app_is_there() -> Option<bool> {
    let app = app_in_applications();
    match (std::fs::metadata(&app), std::fs::symlink_metadata(&app)) {
        _ if update_runs() => None,
        (Ok(found), _) => Some(found.is_dir()),
        (Err(_), Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::read_dir(renamed_bundle::APPLICATIONS).is_ok().then_some(false)
        }
        _ => None,
    }
}

fn look_at_applications() {
    let (app, name) = (app_in_applications(), crate::get_app_name());
    let mut own = version_of(&copy_of_app());
    // What was refused, by its version and its time, waits
    let mut refused: HashMap<Seen, Instant> = did_not_start().into_iter().collect();
    let mut waits: Option<Instant> = None;
    let mut gone = service_copy::Gone::default();
    let mut first = true;
    let mut proven = false;
    // Whether the starter is of this version
    let mut current = false;
    let mut settled = false;
    let begin = Instant::now();
    loop {
        // Without it launchd couldn't start the service the next time
        renew_starter(false);
        if proven && !current {
            current = renew_starter(true);
        }
        if !proven && begin.elapsed() > PROVEN && answers() {
            proven = true;
            current = renew_starter(true);
            if on_trial().is_some() && passes_trial() {
                return;
            }
        }
        if proven && !settled && begin.elapsed() > SETTLED {
            settled = true;
            if let Err(err) = service_copy::settle(library(), &name) {
                log::warn!("The copy of before stays: {err}");
            }
        }
        // Without its own version nothing says what is newer
        if !service_copy::is_version(&own) {
            own = version_of(&copy_of_app());
        }
        let there = app_is_there();
        // On a managed Mac deleting the app is no way out of the management
        let stays = crate::onboard::device_managed() || crate::onboard::is_companion_package();
        if gone.tick(there, LOOK) && !stays {
            log::warn!("{} has been gone for an hour: the service removes itself", app.display());
            remove_itself();
            return;
        }
        if there == Some(true) {
            let version = version_of(&app);
            let seen = (version.clone(), changed_at(&app));
            refused.retain(|_, until| *until > Instant::now());
            // While this version is on trial, the one before is the one to keep
            if service_copy::newer(&version, &own) && !refused.contains_key(&seen) && on_trial().is_none() {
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
                            refused.insert(seen, Instant::now() + AGAIN);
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

/// A version in /Applications, and when it was made, in seconds.
type Seen = (String, u64);

fn changed_at(app: &Path) -> u64 {
    std::fs::symlink_metadata(app.join("Contents/Info.plist"))
        .and_then(|found| found.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs())
}

fn named(seen: &Seen) -> String {
    format!("{} {}", seen.0, seen.1)
}

/// What a copy is called while it is on trial: as [`Seen`] in /Applications,
/// where an update puts it before. No trial while launchd starts another
/// program than the copy: a release from before the copy leaves the one of an
/// update it took back, and that never ran well.
fn trial_name(copy: &Path) -> Option<String> {
    jobs_start_copy().then(|| named(&(version_of(copy), changed_at(&app_in_applications()))))
}

/// Why the silent update leaves the service alone now.
pub fn holds_updates() -> Option<service_copy::Hold> {
    service_copy::hold(library(), &crate::get_app_name(), AGAIN_AFTER_START)
}

/// Whether the version that was put in last didn't last, and the one before
/// runs again.
pub fn went_back() -> bool {
    service_copy::refused_note(library(), &crate::get_app_name()).exists()
}

fn on_trial() -> Option<String> {
    service_copy::on_trial(library(), &crate::get_app_name())
}

/// Makes this version the starter: when there is none, and once it has `proven`
/// itself also in the place of another one. Whether it is now.
fn renew_starter(proven: bool) -> bool {
    let app = crate::get_app_name();
    let there = service_copy::starter(library(), &app).is_file();
    if there && !proven {
        return false;
    }
    if there && service_copy::starter_is_current(library(), &app) {
        return true;
    }
    match service_copy::place_starter(library(), &app, &run_tool) {
        Ok(()) => {
            log::info!("The starter of the service is the one of {}", version_of(&copy_of_app()));
            true
        }
        Err(err) => {
            log::warn!("The starter of the service stays as it is: {err}");
            false
        }
    }
}

/// The copy on trial has run long enough. It brings its own launchd files when
/// they are others: then it starts once more, still on trial, and this is true.
fn passes_trial() -> bool {
    let name = crate::get_app_name();
    if renew_plists() {
        if let Err(err) = service_copy::renew_trial(library(), &name) {
            log::warn!("{err}");
        }
        start_anew();
        return true;
    }
    match service_copy::end_trial(library(), &name) {
        Ok(()) => log::info!("Version {} runs well and stays", version_of(&copy_of_app())),
        Err(err) => log::warn!("The trial goes on: {err}"),
    }
    false
}

fn socket() -> String {
    format!("/tmp/{}-service/ipc_service", job_stem())
}

/// Whether the service takes connections.
fn answers() -> bool {
    UnixStream::connect(socket()).is_ok()
}

/// The version that didn't last its trial, after which the one before came back
/// (service_copy::START), and until when it waits.
fn did_not_start() -> Option<(Seen, Instant)> {
    let note = service_copy::refused_note(library(), &crate::get_app_name());
    let age = std::fs::metadata(&note).and_then(|found| found.modified()).ok()?.elapsed().unwrap_or_default();
    let left = AGAIN_AFTER_START.checked_sub(age)?;
    let text = std::fs::read_to_string(&note).ok()?;
    let (version, at) = text.trim().split_once(' ')?;
    log::warn!("Version {version} did not run well, the one before runs again");
    Some(((version.to_owned(), at.parse().ok()?), Instant::now() + left))
}

/// Takes in a newer version from /Applications without an administrator:
/// only one signed as the copy that runs, and only a higher one. Nothing of it
/// runs before launchd starts it: the launchd files start the copy already.
fn take_in(app: &Path, own: &str) -> ResultType<()> {
    if own_requirement().is_none() {
        bail!("nobody signed this build, so an administrator has to install the new one");
    }
    let accept = |copy: &Path| {
        check_copy(copy)?;
        // Looked up again in the copy: the app can have changed since
        let version = version_of(copy);
        if !service_copy::newer(&version, own) {
            return Err(format!("{version} is not above {own}"));
        }
        Ok(())
    };
    // Their start script is what looks after the new version
    if !super::plists_are_own() {
        write_plists()?;
    }
    service_copy::take(library(), &crate::get_app_name(), app, &accept, &trial_name, &run_tool).map_err(|err| anyhow!(err))
}

/// Has launchd read the file of the service again and start it. The sessions of
/// the signed-in people run in a process of their own and go on.
fn start_anew() {
    let stem = job_stem();
    let (daemon, daemon_plist, agent_plist) =
        (job_names::daemon_label(&stem), job_names::daemon_plist(&stem), job_names::agent_plist(&stem));
    let jobs = service_copy::Jobs {
        daemon: &daemon,
        daemon_plist: &daemon_plist,
        socket: &socket(),
        agent_plist: &agent_plist,
    };
    detached(&service_copy::start_commands(&crate::get_app_name(), &jobs));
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

/// `service --start <service>`, which launchd starts: becomes the shell script
/// that starts the service in the copy (service_copy::START).
pub fn run_starter(service: &str) -> i32 {
    let own = std::env::current_exe().ok().and_then(|starter| service_copy::service_of_starter(&starter));
    if own.as_deref() != Some(Path::new(service)) {
        eprintln!("{service} is not the service this program starts");
        return 1;
    }
    let err = Command::new("/bin/sh").args(["-c", service_copy::START, service]).exec();
    eprintln!("/bin/sh: {err}");
    let err = Command::new(service).exec();
    eprintln!("{service}: {err}");
    1
}

/// `service --agent`, which launchd starts in each session: becomes the
/// app's `--server`. The signed-in person gets the app in /Applications. At
/// the login window this is root, and root gets the copy. So does the person
/// on a managed Mac whose app is gone, or nobody could look after it until
/// somebody puts the app back.
pub fn run_agent() -> i32 {
    let Some(copy) = std::env::current_exe().ok().and_then(|exe| service_copy::bundle_of_program(&exe)) else {
        return 1;
    };
    // The app's name without its settings, which a launcher needn't read
    let Some(name) = copy.file_stem().map(|name| name.to_owned()) else {
        return 1;
    };
    let program = |app: &Path| app.join("Contents/MacOS").join(&name);
    let become_app = |app: &Path| {
        let err = Command::new(program(app)).arg("--server").exec();
        eprintln!("{}: {err}", app.display());
    };
    if unsafe { libc::geteuid() } == 0 {
        become_app(&copy);
        std::thread::sleep(Duration::from_secs(10));
        return 1;
    }
    hide_from_launch_services(&copy);
    let app = Path::new(renamed_bundle::APPLICATIONS).join(copy.file_name().unwrap_or_default());
    become_app(&app);
    // launchd starts a job again that failed: a new version may be on its
    // way to /Applications
    for _ in 0..6 {
        std::thread::sleep(Duration::from_secs(10));
        if program(&app).exists() {
            return 1;
        }
    }
    if is_managed(&copy) {
        become_app(&copy);
    }
    1
}

/// Whether a server manages this Mac, by the install-time file next to the
/// folder of the copy.
fn is_managed(copy: &Path) -> bool {
    let Some(folder) = copy.parent().and_then(Path::parent) else {
        return false;
    };
    matches!(managed_file::read(&managed_file::in_folder(folder)), Ok(Some(_)))
}

/// Takes the copy out of the list of apps macOS opens links and files with: a
/// program that runs from a bundle puts the bundle there, and this one just
/// did. The person's app is the one in /Applications. Again in every session,
/// a little later, so it comes after macOS, and three times, because a busy
/// Mac adds it late.
fn hide_from_launch_services(copy: &Path) {
    const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
    // The shell ends at once, and what it leaves is no child of the app
    let started = Command::new("/bin/sh")
        .args(["-c", "(for wait in 10 20 90; do /bin/sleep $wait; \"$0\" -u \"$1\"; done) >/dev/null 2>&1 &", LSREGISTER])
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
