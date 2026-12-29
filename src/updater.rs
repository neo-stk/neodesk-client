mod artifact;
pub(crate) mod companion;
mod download;
#[cfg(any(target_os = "linux", windows))]
#[cfg_attr(not(feature = "headless"), allow(dead_code))]
pub(crate) mod headless;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) mod offline;
pub(crate) mod release;
mod schedule;

use crate::common::do_check_software_update;
pub use release::{update_channel, NewRelease};
use artifact::verified_update_artifact_from_release_page_url;
pub(crate) use artifact::{current_update_arch, current_update_format, current_update_platform};
pub use artifact::{
    current_update_artifact_query, get_update_download_file_from_url,
    verified_update_artifact_for_download_url, verified_update_artifact_for_release_page_url,
};
use hbb_common::config::keys;
use download::{ensure_verified_update_artifact, Source};
use schedule::{Outcome, Schedule};
pub(crate) use download::remove_update_file;
use hbb_common::{bail, config, log, ResultType};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{channel, Receiver, Sender},
        Mutex,
    },
    time::{Duration, Instant},
};

#[cfg(target_os = "windows")]
use std::path::PathBuf;

#[cfg(target_os = "macos")]
use std::os::{
    fd::AsRawFd,
    unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
};

#[cfg(target_os = "macos")]
struct MacUpdateLock {
    _file: std::fs::File,
}

#[cfg(target_os = "macos")]
fn acquire_mac_update_lock() -> ResultType<MacUpdateLock> {
    let path = std::path::PathBuf::from("/var/run/rustdesk-update.lock");
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .custom_flags(hbb_common::libc::O_NOFOLLOW | hbb_common::libc::O_CLOEXEC)
        .open(&path)?;
    let metadata = handle.metadata()?;
    if !metadata.file_type().is_file() || metadata.uid() != 0 {
        bail!("[root-update] update lock is not a root-owned regular file");
    }
    handle.set_permissions(std::fs::Permissions::from_mode(0o600))?;

    // Keep the descriptor open through update preparation and detached-script
    // launch. O_CLOEXEC means this lock does not cover the detached bundle
    // swap; flock is released when this guard is dropped or the process exits.
    let lock_result = unsafe {
        hbb_common::libc::flock(
            handle.as_raw_fd(),
            hbb_common::libc::LOCK_EX | hbb_common::libc::LOCK_NB,
        )
    };
    if lock_result != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            bail!("[root-update] another update is already running");
        }
        return Err(err.into());
    }
    Ok(MacUpdateLock { _file: handle })
}

enum UpdateMsg {
    CheckUpdate,
    Exit,
}

lazy_static::lazy_static! {
    static ref TX_MSG : Mutex<Sender<UpdateMsg>> = Mutex::new(start_auto_update_check());
}

static CONTROLLING_SESSION_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Minimum interval between manual update checks (10 minutes).
pub const MIN_INTERVAL: Duration = Duration::from_secs(60 * 10);

/// How long a failed macOS update keeps the next one from starting (30 minutes).
pub const RETRY_INTERVAL: Duration = Duration::from_secs(60 * 30);

pub fn update_controlling_session_count(count: usize) {
    CONTROLLING_SESSION_COUNT.store(count, Ordering::SeqCst);
}

#[allow(dead_code)]
pub fn start_auto_update() {
    let _sender = TX_MSG.lock().unwrap();
}

#[allow(dead_code)]
pub fn manually_check_update() -> ResultType<()> {
    let sender = TX_MSG.lock().unwrap();
    sender.send(UpdateMsg::CheckUpdate)?;
    Ok(())
}

/// Asks GitHub for the newest desktop release on this computer's channel
/// that is newer than the running build. Remembers it as the update URL
/// (its release page), or clears it when there is none or the check failed.
pub fn check_for_new_release() -> ResultType<Option<NewRelease>> {
    let result = artifact::fetch_newest_release(update_channel());
    let url = match &result {
        Ok(Some(release)) => release.page_url(),
        _ => String::new(),
    };
    *crate::common::SOFTWARE_UPDATE_URL.lock().unwrap() = url;
    result
}

#[allow(dead_code)]
pub fn stop_auto_update() {
    let sender = TX_MSG.lock().unwrap();
    sender.send(UpdateMsg::Exit).unwrap_or_default();
}

#[inline]
/// Returns true when there are no active incoming or outgoing connections.
/// Used to avoid updating while a remote session is in progress.
pub fn has_no_active_conns() -> bool {
    let conns = crate::Connection::alive_conns();
    conns.is_empty() && has_no_controlling_conns()
}

#[cfg(any(not(target_os = "windows"), feature = "flutter"))]
fn has_no_controlling_conns() -> bool {
    CONTROLLING_SESSION_COUNT.load(Ordering::SeqCst) == 0
}

#[cfg(not(any(not(target_os = "windows"), feature = "flutter")))]
fn has_no_controlling_conns() -> bool {
    let app_exe = format!("{}.exe", crate::get_app_name().to_lowercase());
    for arg in [
        "--connect",
        "--play",
        "--file-transfer",
        "--view-camera",
        "--port-forward",
        "--rdp",
    ] {
        if !crate::platform::get_pids_of_process_with_first_arg(&app_exe, arg).is_empty() {
            return false;
        }
    }
    true
}

fn start_auto_update_check() -> Sender<UpdateMsg> {
    let (tx, rx) = channel();
    std::thread::spawn(move || start_auto_update_check_(rx));
    return tx;
}

/// Installs updates only shortly after this process started or someone
/// signed in at the computer (schedule.rs), never later while it runs. A
/// check the person asks for runs at any time.
fn start_auto_update_check_(rx_msg: Receiver<UpdateMsg>) {
    // The updater downloads into the temp folder of the account it runs
    // as (SYSTEM), which the window's cleanup at its start never sees.
    #[cfg(target_os = "windows")]
    crate::platform::try_remove_temp_update_files();
    let mut schedule = Schedule::started(Instant::now());
    let mut last_manual_check: Option<Instant> = None;
    loop {
        let now = Instant::now();
        schedule.saw_user(now, &signed_in_user());
        let wait = schedule.wait(now);
        match rx_msg.recv_timeout(wait) {
            Ok(UpdateMsg::CheckUpdate) => {
                if last_manual_check.is_some_and(|at| at.elapsed() < MIN_INTERVAL) {
                    continue;
                }
                last_manual_check = Some(Instant::now());
                if !has_no_active_conns() {
                    continue;
                }
                if let Err(e) = check_update(true) {
                    log::error!("Error checking for updates: {}", e);
                }
            }
            Ok(UpdateMsg::Exit) => break,
            Err(_) => {
                let now = Instant::now();
                if !schedule.due(now) {
                    continue;
                }
                let outcome = if !auto_update_allowed() {
                    Outcome::Done
                } else if !has_no_active_conns() {
                    log::info!("A session is open, the update waits.");
                    Outcome::Retry
                } else {
                    match check_update(false) {
                        Ok(()) => Outcome::Done,
                        Err(e) => {
                            log::error!("Error checking for updates: {}", e);
                            Outcome::Failed
                        }
                    }
                };
                schedule.tried(now, outcome);
            }
        }
    }
}

/// Whether updates install by themselves: on unless the setting (or the
/// server's strategy) turned them off.
pub fn auto_update_allowed() -> bool {
    auto_update_allowed_by(&config::Config::get_option(keys::OPTION_ALLOW_AUTO_UPDATE))
}

fn auto_update_allowed_by(value: &str) -> bool {
    value.trim() != "N"
}

/// Who is signed in at the computer the updater runs on, empty for nobody.
#[cfg(target_os = "windows")]
fn signed_in_user() -> String {
    crate::platform::get_active_username()
}

#[cfg(target_os = "macos")]
fn signed_in_user() -> String {
    mac_console_user()
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn signed_in_user() -> String {
    String::new()
}

fn check_update(manually: bool) -> ResultType<()> {
    // On macOS, auto-update is handled by check_update_as_root() in the service process.
    // The shared check_update() path is only used for manual update checks from the GUI.
    #[cfg(target_os = "macos")]
    if !manually {
        return Ok(());
    }
    // An installed Companion updates from the server it is paired with
    // (companion.rs), Desktop from GitHub
    #[cfg(target_os = "windows")]
    if let Some(kind) = companion::companion_update_kind() {
        if !(manually || auto_update_allowed()) {
            return Ok(());
        }
        return companion::check_and_install(kind);
    }
    #[cfg(target_os = "windows")]
    // Other builds have no update here, and some no uninstall entry to read
    let update_msi =
        crate::common::is_neodesk_client_build() && crate::platform::is_msi_installed()?;
    #[cfg(not(target_os = "windows"))]
    let update_msi = false;
    if !(manually || auto_update_allowed()) {
        return Ok(());
    }
    if !crate::common::is_neodesk_client_build() {
        return Ok(());
    }
    do_check_software_update()?;

    let update_url = crate::common::SOFTWARE_UPDATE_URL.lock().unwrap().clone();
    if update_url.is_empty() {
        log::debug!("No update available.");
    } else {
        let update_format = current_update_format(update_msi);
        if update_format == "unknown" {
            log::debug!("Automatic update is not supported on this platform.");
            return Ok(());
        }
        let query = crate::update_metadata::UpdateArtifactQuery {
            product: crate::update_metadata::UpdateProduct::Desktop,
            platform: current_update_platform(),
            arch: current_update_arch(),
            format: update_format,
        };
        let artifact = verified_update_artifact_from_release_page_url(&update_url, &query)?;
        let download_url = artifact.url.as_str();
        #[cfg(target_os = "windows")]
        let version = artifact.version.as_str();
        #[cfg(target_os = "windows")]
        log::debug!("New version available: {}", &version);
        let Some(file_path) = get_update_download_file_from_url(download_url) else {
            bail!("Failed to get the file path from the URL: {}", download_url);
        };
        ensure_verified_update_artifact(
            Source::GitHub,
            download_url,
            &file_path,
            artifact.size,
            &artifact.sha256,
        )?;
        // We have checked if the `conns` is empty before, but we need to check again.
        // No need to care about the downloaded file here, because it's rare case that the `conns` are empty
        // before the download, but not empty after the download.
        if has_no_active_conns() {
            #[cfg(target_os = "windows")]
            update_new_version(update_msi, version, &file_path, &artifact.sha256);
            #[cfg(target_os = "macos")]
            {
                let Some(file_path) = file_path.to_str() else {
                    bail!("Invalid UTF-8 path: {}", file_path.display());
                };
                crate::platform::macos::update_to_verified_dmg(
                    file_path,
                    &artifact.sha256,
                    Some(artifact.size),
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn verified_update_path(
    p: &str,
    expected_sha256: &str,
    kind: &str,
    file_path: &Path,
) -> Option<(crate::platform::VerifiedUpdateFile, String)> {
    let update_file = match crate::platform::copy_and_verify_update_file_sha256(p, expected_sha256)
    {
        Ok(update_file) => update_file,
        Err(e) => {
            log::error!("Refusing to update from invalid {}: {}", kind, e);
            remove_update_file(file_path);
            return None;
        }
    };
    let update_path = match update_file.path_str() {
        Ok(path) => path.to_owned(),
        Err(e) => {
            log::error!("Failed to get verified {} path: {}", kind, e);
            update_file.cleanup();
            remove_update_file(file_path);
            return None;
        }
    };
    Some((update_file, update_path))
}

#[cfg(target_os = "windows")]
fn update_new_version(update_msi: bool, version: &str, file_path: &PathBuf, expected_sha256: &str) -> bool {
    log::debug!(
        "New version is downloaded, update begin, update msi: {update_msi}, version: {version}, file: {:?}",
        file_path.to_str()
    );
    if let Some(p) = file_path.to_str() {
        if let Some(session_id) = crate::platform::get_current_process_session_id() {
            if update_msi {
                let Some((update_file, update_path)) =
                    verified_update_path(p, expected_sha256, "msi", file_path)
                else {
                    return false;
                };
                let result = crate::platform::update_me_msi(&update_path, expected_sha256, true);
                update_file.cleanup();
                match result {
                    Ok(_) => {
                        log::debug!("New version \"{}\" updated.", version);
                        return true;
                    }
                    Err(e) => {
                        log::error!(
                            "Failed to install the new msi version  \"{}\": {}",
                            version,
                            e
                        );
                        remove_update_file(file_path);
                    }
                }
            } else {
                let Some((update_file, update_path)) =
                    verified_update_path(p, expected_sha256, "exe", file_path)
                else {
                    return false;
                };
                let custom_client_staging_dir = if crate::is_custom_client() {
                    let custom_client_staging_dir =
                        crate::platform::get_custom_client_staging_dir();
                    if let Err(e) = crate::platform::handle_custom_client_staging_dir_before_update(
                        &custom_client_staging_dir,
                    ) {
                        log::error!(
                            "Failed to handle custom client staging dir before update: {}",
                            e
                        );
                        update_file.cleanup();
                        remove_update_file(file_path);
                        return false;
                    }
                    Some(custom_client_staging_dir)
                } else {
                    // Clean up any residual staging directory from previous custom client
                    let staging_dir = crate::platform::get_custom_client_staging_dir();
                    hbb_common::allow_err!(crate::platform::remove_custom_client_staging_dir(
                        &staging_dir
                    ));
                    None
                };
                let update_launched = match crate::platform::launch_privileged_process(
                    session_id,
                    &format!("\"{}\" --update", update_path),
                ) {
                    Ok(h) => {
                        if h.is_null() {
                            log::error!("Failed to update to the new version: {}", version);
                            false
                        } else {
                            log::debug!("New version \"{}\" is launched.", version);
                            unsafe {
                                winapi::um::handleapi::CloseHandle(h);
                            }
                            true
                        }
                    }
                    Err(e) => {
                        log::error!("Failed to run the new version: {}", e);
                        false
                    }
                };
                if !update_launched {
                    if let Some(dir) = custom_client_staging_dir {
                        hbb_common::allow_err!(crate::platform::remove_custom_client_staging_dir(
                            &dir
                        ));
                    }
                    update_file.cleanup();
                    remove_update_file(file_path);
                }
                return update_launched;
            }
        } else {
            log::error!(
                "Failed to get the current process session id, Error {}",
                std::io::Error::last_os_error()
            );
            remove_update_file(file_path);
        }
    } else {
        // unreachable!()
        log::error!(
            "Failed to convert the file path to string: {}",
            file_path.display()
        );
    }
    false
}

/// Queries all active connections (remote, file-transfer, port-forward, camera, terminal)
/// from every logged-in user's --server process via IPC.
/// The root service cannot read connection state directly since connections
/// live in user --server processes. Handles fast user switching by querying
/// all GUI users, including the login-window server at UID 0. Falls back to
/// false (assumes sessions active) on any IPC error to avoid updating during
/// an unknown session state.
#[cfg(target_os = "macos")]
pub fn has_no_active_conns_ipc() -> bool {
    let result = match hbb_common::tokio::runtime::Runtime::new() {
        Ok(rt) => rt.block_on(query_no_active_conns_ipc()),
        Err(err) => Err(hbb_common::anyhow::anyhow!(
            "failed to create IPC runtime: {err}"
        )),
    };
    match result {
        Ok(no_active_conns) => no_active_conns,
        Err(err) => {
            log::warn!(
                "[root-update] Unable to determine active connection state; deferring update: {}",
                err
            );
            false
        }
    }
}

#[cfg(target_os = "macos")]
async fn query_no_active_conns_ipc() -> ResultType<bool> {
    const IPC_TIMEOUT_MS: u64 = 1_000;
    // An empty GUI user set maps to UID 0 so LoginWindow must also confirm it is idle.
    let uids = crate::platform::get_logged_in_uids();
    for uid in uids {
        let mut conn = crate::ipc::connect_for_uid(IPC_TIMEOUT_MS, uid, "")
            .await
            .map_err(|err| {
                hbb_common::anyhow::anyhow!("IPC connection failed for uid {uid}: {err}")
            })?;
        conn.send(&crate::ipc::Data::HasNoActiveConns(None))
            .await
            .map_err(|err| hbb_common::anyhow::anyhow!("IPC send failed for uid {uid}: {err}"))?;
        match conn.next_timeout(IPC_TIMEOUT_MS).await {
            Ok(Some(crate::ipc::Data::HasNoActiveConns(Some(true)))) => {}
            Ok(Some(crate::ipc::Data::HasNoActiveConns(Some(false)))) => return Ok(false),
            Ok(Some(_)) => bail!("unexpected active-connection IPC response for uid {uid}"),
            Ok(None) => bail!("active-connection IPC closed for uid {uid}"),
            Err(err) => bail!("active-connection IPC failed for uid {uid}: {err}"),
        }
    }
    Ok(true)
}

/// Whether an update failed less than [`RETRY_INTERVAL`] ago. The updater
/// script records the failure right before launchd restarts the old daemon,
/// so the restart doesn't retry the same broken release at once. An older
/// marker is removed.
#[cfg(target_os = "macos")]
fn previous_update_failed_recently() -> bool {
    let marker = crate::platform::macos::update_failure_file();
    let marker = std::path::Path::new(&marker);
    if !marker.exists() {
        return false;
    }
    let remaining = std::fs::metadata(marker)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| {
            std::time::SystemTime::now()
                .duration_since(modified)
                .ok()
        })
        .map(|elapsed| RETRY_INTERVAL.saturating_sub(elapsed))
        .unwrap_or(RETRY_INTERVAL);
    if !remaining.is_zero() {
        log::info!(
            "[root-update] Previous update failed; no new try for {} seconds.",
            remaining.as_secs()
        );
        return true;
    }
    match std::fs::remove_file(marker) {
        Ok(()) => log::info!("[root-update] Previous update retry interval elapsed."),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => log::warn!("[root-update] Failed to clear failure marker: {}", err),
    }
    false
}

/// Logs what an update that rolled back left behind, once per start of the
/// daemon: the old daemon starts again right after the rollback.
#[cfg(target_os = "macos")]
fn log_previous_update_failure() {
    let path = crate::platform::macos::update_failure_file();
    if let Ok(diagnostics) = std::fs::read_to_string(&path) {
        log::error!("[root-update] The last update failed and was rolled back ({path}):");
        for line in diagnostics.lines() {
            log::error!("{line}");
        }
    }
}

/// Starts the silent automatic update for macOS, in `start_os_service()`,
/// which runs as root through the LaunchDaemon. Like on Windows it installs
/// only shortly after the daemon started or someone signed in (schedule.rs).
#[cfg(target_os = "macos")]
pub fn start_auto_update_macos() {
    let spawn_result = std::thread::Builder::new()
        .name("rustdesk-auto-update".to_owned())
        .spawn(|| {
            log::info!("[root-update] Auto-update scheduler thread started.");
            log_previous_update_failure();
            let mut failure_reported = false;
            let mut schedule = Schedule::started(Instant::now());
            loop {
                let now = Instant::now();
                failure_reported = failure_reported || companion::report_rolled_back_update();
                schedule.saw_user(now, &mac_console_user());
                if schedule.due(now) {
                    let outcome = if !auto_update_allowed() || previous_update_failed_recently() {
                        Outcome::Done
                    } else if let Some(hold) = crate::platform::macos::holds_updates() {
                        use crate::platform::macos::service_copy::Hold;
                        match hold {
                            Hold::Trial => {
                                log::info!("[root-update] The version that runs is on trial, the update waits.");
                                Outcome::Retry
                            }
                            Hold::Refused => {
                                log::info!("[root-update] The last new version did not run well, no new try today.");
                                Outcome::Done
                            }
                        }
                    } else if !has_no_active_conns_ipc() {
                        log::info!("[root-update] Active session in progress, the update waits.");
                        Outcome::Retry
                    } else {
                        // A started update is done here even though the
                        // detached script may still fail: the restarted
                        // daemon opens the next window.
                        match check_update_as_root() {
                            Ok(_) => Outcome::Done,
                            Err(e) => {
                                log::error!("[root-update] Update check failed: {}", e);
                                Outcome::Failed
                            }
                        }
                    };
                    schedule.tried(now, outcome);
                }
                std::thread::sleep(schedule.wait(Instant::now()));
            }
        });
    if let Err(err) = spawn_result {
        log::error!("[root-update] Failed to start scheduler thread: {}", err);
    }
}

/// The owner of the console as a uid, empty at the login window (root owns
/// it there). Read without starting a process, since it is read every few
/// seconds.
#[cfg(target_os = "macos")]
fn mac_console_user() -> String {
    match std::fs::metadata("/dev/console") {
        Ok(metadata) if metadata.uid() != 0 => metadata.uid().to_string(),
        _ => String::new(),
    }
}

/// A new folder for a root download that only root can use. mktemp, so a
/// local user cannot pre-create a predictable path and permanently deny
/// updates for a reused service PID.
#[cfg(target_os = "macos")]
fn private_download_dir() -> ResultType<String> {
    let private_tmp_output = std::process::Command::new("/usr/bin/mktemp")
        .args(["-d", "/tmp/.rustdeskdownload-XXXXXX"])
        .output()?;
    if !private_tmp_output.status.success() {
        bail!(
            "[root-update] Failed to create private download directory: {}",
            String::from_utf8_lossy(&private_tmp_output.stderr).trim()
        );
    }
    let private_tmp = String::from_utf8(private_tmp_output.stdout)
        .map_err(|err| hbb_common::anyhow::anyhow!("[root-update] mktemp output error: {}", err))?
        .trim()
        .to_owned();
    if private_tmp.is_empty() {
        bail!("[root-update] mktemp returned an empty download directory");
    }
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&private_tmp, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(private_tmp)
}

#[cfg(target_os = "macos")]
pub fn check_update_as_root() -> ResultType<bool> {
    let _update_lock = acquire_mac_update_lock()?;
    if !auto_update_allowed() {
        log::info!("[root-update] Auto update is disabled, skipping.");
        return Ok(false);
    }
    let companion = companion::companion_update_kind();
    if companion.is_none() && !crate::common::is_neodesk_client_build() {
        log::info!("[root-update] Not the NeoDesk Desktop build, skipping its updates.");
        return Ok(false);
    }
    // Before their folders go, which hold the images
    crate::platform::unmount_leftover_images();
    // Clean up only old temp dirs from previous failed updates. The detached
    // installer keeps using its update directory after this process exits and
    // releases the advisory lock, so a newly-started daemon must not remove a
    // directory that still belongs to the active transaction.
    if let Ok(entries) = std::fs::read_dir("/tmp") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".rustdeskupdate-root-")
                || name_str.starts_with(".rustdeskdownload-")
            {
                let path = entry.path();
                let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let mode = metadata.mode() & 0o7777;
                let is_stale = metadata
                    .modified()
                    .ok()
                    .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
                    .is_some_and(|age| age >= RETRY_INTERVAL);
                if metadata.file_type().is_dir() && metadata.uid() == 0 && mode == 0o700 && is_stale
                {
                    if let Err(err) = std::fs::remove_dir_all(&path) {
                        log::warn!(
                            "[root-update] Failed to remove stale temp dir {}: {}",
                            path.display(),
                            err
                        );
                    }
                }
            }
        }
    }
    // An installed Companion updates from the server it is paired with
    // (companion.rs), Desktop from GitHub
    if let Some(kind) = companion {
        let private_tmp = private_download_dir()?;
        let result = companion::check_and_install_as_root(kind, Path::new(&private_tmp));
        if let Err(err) = std::fs::remove_dir_all(&private_tmp) {
            log::warn!("[root-update] Failed to remove temp dir {}: {}", private_tmp, err);
        }
        return result;
    }
    if let Err(e) = do_check_software_update() {
        bail!("[root-update] Failed to check for software update: {}", e);
    }
    let update_url = crate::common::SOFTWARE_UPDATE_URL.lock().unwrap().clone();
    if update_url.is_empty() {
        log::info!("[root-update] No update available.");
        return Ok(false);
    }
    let query = current_update_artifact_query(false);
    let artifact = verified_update_artifact_from_release_page_url(&update_url, &query)?;
    let dmg_url = artifact.url.as_str();
    log::info!(
        "[root-update] New version: {}, downloading from {}",
        artifact.version,
        dmg_url
    );
    // Validate URL against GitHub release allowlist before downloading as root
    let Some(file_path_validated) = get_update_download_file_from_url(dmg_url) else {
        bail!("[root-update] URL failed allowlist check: {}", dmg_url);
    };
    drop(file_path_validated);
    let private_tmp = private_download_dir()?;
    let file_path = Path::new(&private_tmp).join(&artifact.file_name);
    let tmp_path = file_path.to_string_lossy().to_string();
    if let Err(err) = ensure_verified_update_artifact(
        Source::GitHub,
        dmg_url,
        &file_path,
        artifact.size,
        &artifact.sha256,
    ) {
        if let Err(cleanup_err) = std::fs::remove_dir_all(&private_tmp) {
            log::warn!(
                "[root-update] Failed to remove temp dir {}: {}",
                private_tmp,
                cleanup_err
            );
        }
        return Err(err);
    }
    log::info!("[root-update] Downloaded and verified at {}", tmp_path);
    // Recheck active sessions before installing — download can take minutes
    if !has_no_active_conns_ipc() {
        if let Err(e) = std::fs::remove_dir_all(&private_tmp) {
            log::warn!("[root-update] Failed to remove temp dir {}: {}", private_tmp, e);
        }
        bail!("[root-update] Active session started during download, deferring update.");
    }
    // Install silently as root
    let result = crate::platform::update_from_dmg_as_root(&tmp_path, &artifact.version);
    // Clean up download directory
    if let Err(e) = std::fs::remove_dir_all(&private_tmp) {
        log::warn!(
            "[root-update] Failed to remove temp dir {}: {}",
            private_tmp,
            e
        );
    }
    result.map(|_| true)
}

#[cfg(test)]
mod tests {
    use super::auto_update_allowed_by;

    #[test]
    fn updates_install_by_themselves_unless_turned_off() {
        assert!(auto_update_allowed_by(""));
        assert!(auto_update_allowed_by("Y"));
        assert!(!auto_update_allowed_by("N"));
    }
}
