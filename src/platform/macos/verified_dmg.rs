use super::{
    leftover_mount::{mounted_by_root_update, MOUNT_TEMPLATE},
    update_temp::create_update_temp_dmg_file,
    ResultType,
};
use hbb_common::{anyhow::anyhow, bail, log};
use std::{
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output},
};

// macOS 27.0 deprecates hdiutil; this is not diskutil's minimum supported version.
// Source: hdiutil(1), WHAT'S NEW: https://keith.github.io/xcode-man-pages/hdiutil.1.html
pub(super) const HDIUTIL_DEPRECATED_MACOS_VERSION: u32 = 27;

#[derive(Debug)]
pub(super) struct VerifiedDmg {
    pub(super) file: std::fs::File,
    pub(super) path: PathBuf,
    pub(super) expected_sha256: String,
}

impl Drop for VerifiedDmg {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path) {
            if err.kind() != io::ErrorKind::NotFound {
                log::warn!(
                    "Failed to remove verified DMG copy {}: {}",
                    self.path.display(),
                    err
                );
            }
        }
    }
}

// Retain the named copy until the privileged installer has verified its root-owned copy.
pub(super) fn copy_and_verify_dmg_file(
    file: &str,
    expected_sha256: &str,
    expected_size: Option<u64>,
) -> ResultType<VerifiedDmg> {
    let mut source_file = open_dmg_file(file, expected_size)?;
    let mut verified_dmg = create_verified_dmg_file(expected_sha256)?;
    let copied_size = io::copy(&mut source_file, &mut verified_dmg.file)?;
    if expected_size.is_some_and(|size| size != copied_size) {
        bail!("DMG size mismatch for {}", file);
    }
    verified_dmg.file.flush()?;
    verify_dmg_contents(&mut verified_dmg.file, expected_sha256, file)?;
    Ok(verified_dmg)
}

fn open_dmg_file(file: &str, expected_size: Option<u64>) -> ResultType<std::fs::File> {
    let path_metadata = std::fs::symlink_metadata(file)?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        bail!("Update DMG path is not a regular file: {}", file);
    }
    if expected_size.is_some_and(|size| size != path_metadata.len()) {
        bail!("DMG size mismatch for {}", file);
    }
    let dmg_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(hbb_common::libc::O_NOFOLLOW | hbb_common::libc::O_NONBLOCK)
        .open(file)?;
    let opened_metadata = dmg_file.metadata()?;
    if !opened_metadata.is_file() || expected_size.is_some_and(|size| size != opened_metadata.len())
    {
        bail!("DMG changed while opening {}", file);
    }
    Ok(dmg_file)
}

fn create_verified_dmg_file(expected_sha256: &str) -> ResultType<VerifiedDmg> {
    let (file, path) = create_update_temp_dmg_file()?;
    Ok(VerifiedDmg {
        file,
        path,
        expected_sha256: expected_sha256.trim().to_ascii_lowercase(),
    })
}

fn verify_dmg_contents(
    dmg_file: &mut std::fs::File,
    expected_sha256: &str,
    file: &str,
) -> ResultType<()> {
    use crate::update_hash::{verify_sha256_reader, Sha256VerificationError};

    match verify_sha256_reader(dmg_file, expected_sha256) {
        Ok(()) => Ok(()),
        Err(Sha256VerificationError::InvalidExpected) => {
            bail!("Expected DMG SHA256 is malformed for {}", file)
        }
        Err(Sha256VerificationError::Mismatch { .. }) => {
            bail!("SHA256 mismatch for {}", file)
        }
        Err(Sha256VerificationError::Io(err)) => Err(err.into()),
    }
}

pub(super) struct DmgGuard(Option<String>);

impl DmgGuard {
    pub(super) fn mount_point(&self) -> &str {
        self.0.as_deref().expect("DMG guard has already ejected")
    }

    pub(super) fn eject(&mut self) -> ResultType<()> {
        self.eject_with(detach_dmg)
    }

    pub(super) fn eject_with(
        &mut self,
        detach: impl FnOnce(&str) -> io::Result<ExitStatus>,
    ) -> ResultType<()> {
        let mount_point = self.mount_point();
        let status = detach(mount_point)
            .map_err(|error| anyhow!("Failed to detach DMG mount {mount_point}: {error}"))?;
        if !status.success() {
            bail!("Failed to detach DMG mount {mount_point}: {status}");
        }
        let mount_point = self.0.take().unwrap();
        remove_dmg_mount_point(&mount_point);
        Ok(())
    }
}

impl Drop for DmgGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt as _;
        let Some(mount_point) = self.0.as_deref() else {
            return;
        };
        let path = Path::new(mount_point);
        match std::fs::metadata(path)
            .and_then(|mount| Ok(mount.dev() != std::fs::metadata(path.parent().unwrap())?.dev()))
        {
            Ok(false) => remove_dmg_mount_point(mount_point),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            _ => {
                if let Err(error) = self.eject() {
                    log::warn!("{error}");
                }
            }
        }
    }
}

/// diskutil where hdiutil is deprecated.
fn diskutil() -> Option<&'static str> {
    (super::major_version() >= HDIUTIL_DEPRECATED_MACOS_VERSION).then_some("/usr/sbin/diskutil")
}

/// Runs a disk command: `modern` with `diskutil`, or `legacy` with hdiutil
/// without one and when it is missing.
fn run_disk_tool<T>(
    diskutil: Option<&str>,
    modern: &[&str],
    legacy: &[&str],
    run: impl Fn(&mut Command) -> io::Result<T>,
) -> io::Result<T> {
    if let Some(diskutil) = diskutil {
        match run(Command::new(diskutil).args(modern)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                log::warn!("{diskutil} not found; falling back to hdiutil: {err}");
            }
            result => return result,
        }
    }
    run(Command::new("/usr/bin/hdiutil").args(legacy))
}

fn detach_dmg(mount_point: &str) -> io::Result<ExitStatus> {
    detach_dmg_with(diskutil(), mount_point)
}

pub(super) fn detach_dmg_with(diskutil: Option<&str>, mount_point: &str) -> io::Result<ExitStatus> {
    run_disk_tool(
        diskutil,
        &["eject", "force", mount_point],
        &["detach", mount_point, "-force"],
        |command| command.status(),
    )
}

pub(super) fn attach_dmg(dmg_path: &str) -> ResultType<DmgGuard> {
    attach_dmg_with(diskutil(), dmg_path)
}

pub(super) fn attach_dmg_with(diskutil: Option<&str>, dmg_path: &str) -> ResultType<DmgGuard> {
    let guard = DmgGuard(Some(create_dmg_mount_point()?));
    let mount_point = guard.mount_point();
    // Update images are input only, so never mount them writable.
    let output = attach_dmg_readonly(diskutil, dmg_path, mount_point)?;
    if !output.status.success() {
        bail!(
            "Failed to attach DMG image at {dmg_path} to {mount_point}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(guard)
}

fn attach_dmg_readonly(
    diskutil: Option<&str>,
    dmg_path: &str,
    mount_point: &str,
) -> io::Result<Output> {
    run_disk_tool(
        diskutil,
        &["image", "attach", "--readOnly", "--nobrowse", "--mountPoint", mount_point, dmg_path],
        &["attach", "-readonly", "-nobrowse", "-mountpoint", mount_point, dmg_path],
        |command| command.output(),
    )
}

pub(super) fn create_dmg_mount_point() -> ResultType<String> {
    let output = Command::new("/usr/bin/mktemp")
        .args(["-d", MOUNT_TEMPLATE])
        .output()?;
    if !output.status.success() {
        bail!(
            "Failed to create a private DMG mount directory: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mount_point = String::from_utf8(output.stdout)
        .map_err(|e| anyhow!("Invalid DMG mount directory: {}", e))?
        .trim()
        .to_owned();
    if mount_point.is_empty() {
        bail!("Failed to create a private DMG mount directory");
    }
    Ok(mount_point)
}

/// Unmounts the images of this app that an earlier update as root left
/// mounted, because the service was ended in the middle of it. Only while
/// holding the update lock, which every update as root takes: what is mounted
/// then belongs to none that still runs.
pub fn unmount_leftover_images() {
    let app = format!("{}.app", crate::get_app_name());
    for (mount_point, mounted_by) in mounted_volumes() {
        if mounted_by_root_update(&mount_point, mounted_by)
            && Path::new(&mount_point).join(&app).is_dir()
        {
            log::info!("[root-update] Unmounting {mount_point}, which an earlier update left");
            drop(DmgGuard(Some(mount_point)));
        }
    }
}

/// Where each volume is mounted and the user who mounted it, from what the
/// system remembers: a network volume that doesn't answer isn't asked.
fn mounted_volumes() -> Vec<(String, u32)> {
    use hbb_common::libc::{c_int, getfsstat, statfs, MNT_NOWAIT};

    let count = unsafe { getfsstat(std::ptr::null_mut(), 0, MNT_NOWAIT) };
    if count <= 0 {
        return Vec::new();
    }
    // Some more, for what is mounted between the two calls
    let mut volumes: Vec<statfs> = Vec::with_capacity(count as usize + 8);
    let size = volumes.capacity() * std::mem::size_of::<statfs>();
    let filled = unsafe { getfsstat(volumes.as_mut_ptr(), size as c_int, MNT_NOWAIT) };
    if filled <= 0 {
        return Vec::new();
    }
    unsafe { volumes.set_len((filled as usize).min(volumes.capacity())) };
    volumes
        .iter()
        .map(|volume| {
            let name = unsafe { std::ffi::CStr::from_ptr(volume.f_mntonname.as_ptr()) };
            (name.to_string_lossy().into_owned(), volume.f_owner)
        })
        .collect()
}

fn remove_dmg_mount_point(mount_point: &str) {
    if let Err(err) = std::fs::remove_dir(mount_point) {
        if err.kind() != io::ErrorKind::NotFound {
            log::warn!(
                "Failed to remove DMG mount directory {}: {}",
                mount_point,
                err
            );
        }
    }
}

pub(super) fn verified_dmg_path(verified_dmg: &VerifiedDmg) -> ResultType<&str> {
    use std::os::unix::fs::MetadataExt as _;

    let path_metadata = std::fs::symlink_metadata(&verified_dmg.path)?;
    let file_metadata = verified_dmg.file.metadata()?;
    if !path_metadata.is_file()
        || path_metadata.dev() != file_metadata.dev()
        || path_metadata.ino() != file_metadata.ino()
    {
        bail!("Verified DMG path changed: {}", verified_dmg.path.display());
    }
    verified_dmg
        .path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid verified DMG path: {}", verified_dmg.path.display()))
}

pub(super) fn verify_stored_dmg(verified_dmg: &VerifiedDmg) -> ResultType<()> {
    let mut file = verified_dmg.file.try_clone()?;
    verify_dmg_contents(
        &mut file,
        &verified_dmg.expected_sha256,
        &verified_dmg.path.to_string_lossy(),
    )
}

pub(super) fn extract_dmg_inner(
    dmg_path: &str,
    target_dir: &str,
    installed_app: &Path,
) -> ResultType<()> {
    extract_dmg_with_detach(dmg_path, target_dir, installed_app, detach_dmg)
}

pub(super) fn extract_dmg_with_detach(
    dmg_path: &str,
    target_dir: &str,
    installed_app: &Path,
    detach: impl FnOnce(&str) -> io::Result<ExitStatus>,
) -> ResultType<()> {
    let mut guard = attach_dmg(dmg_path)?;
    let mount_point = guard.mount_point();
    let app_name = format!("{}.app", crate::get_app_name());
    let src_path = format!("{}/{}", mount_point, app_name);
    super::verify_update_app(installed_app, Path::new(&src_path), &crate::get_app_name())?;
    let dest_path = format!("{}/{}", target_dir, app_name);
    let copy_status = Command::new("/usr/bin/ditto")
        .args(&[&src_path, &dest_path])
        .status()?;

    if !copy_status.success() {
        bail!(
            "Failed to copy application from {} to {}: {:?}",
            src_path,
            dest_path,
            copy_status
        );
    }
    if !Path::new(&dest_path).exists() {
        bail!(
            "Copy operation failed - destination not found at {}",
            dest_path
        );
    }
    guard.eject_with(detach)
}
