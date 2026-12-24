#[cfg(test)]
#[path = "directory/tests/security.rs"]
mod security_tests;
#[cfg(test)]
#[path = "directory/tests/clean_up.rs"]
mod clean_up_tests;

use super::super::{
    install_background::OneAtATime,
    installer_shell::{get_known_folder, get_system_executable, path_for_cmd_environment},
    wide_string,
};
use hbb_common::{anyhow::anyhow, bail, log, ResultType};
use std::{
    fs, mem,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{LocalFree, HLOCAL},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT},
        UI::Shell::FOLDERID_ProgramData,
    },
};

pub(in crate::platform::windows) fn path() -> ResultType<PathBuf> {
    let system = get_system_executable("")?;
    let windows = system
        .parent()
        .ok_or_else(|| anyhow!("System directory has no parent"))?;
    let temporary = windows.join("Temp");
    let parent = temporary_parent(&temporary)?;
    Ok(parent.join(format!("{PREFIX}{}", uuid::Uuid::new_v4().simple())))
}

/// How the names of the installer's protected files and folders start.
const PREFIX: &str = "neodesk-install-";

/// [`remove_abandoned`] in the background, not again while the last one runs.
pub(in crate::platform::windows) fn clean_up_in_the_background() {
    static CLEAN_UP: OneAtATime = OneAtATime::new();
    if !CLEAN_UP.start(remove_abandoned) {
        log::debug!("The last clean-up after installers still runs");
    }
}

/// Removes what a declined prompt or a crash left in the folders [`path`]
/// names, and the scripts of installers before this one in System32, once it
/// is an hour old. Only administrators and SYSTEM can, so the service calls
/// it.
fn remove_abandoned() {
    const HOUR: std::time::Duration = std::time::Duration::from_secs(60 * 60);
    let system = get_system_executable("").ok();
    let temporary = system.as_ref().and_then(|p| Some(p.parent()?.join("Temp")));
    let program_data = get_known_folder(&FOLDERID_ProgramData).ok();
    for parent in temporary.into_iter().chain(program_data) {
        remove_abandoned_in(&parent, PREFIX, HOUR);
    }
    if let Some(system) = system {
        remove_abandoned_in(&system, crate::platform::INSTALL_SCRIPT_PREFIX, HOUR);
    }
}

fn remove_abandoned_in(parent: &Path, prefix: &str, older_than: std::time::Duration) {
    let Ok(entries) = fs::read_dir(parent) else { return };
    for entry in entries.flatten() {
        if !entry.file_name().to_str().is_some_and(|name| name.starts_with(prefix)) {
            continue;
        }
        // Of the entry itself, not of what a link points to
        let Ok(metadata) = entry.metadata() else { continue };
        let age = metadata.modified().ok().and_then(|at| at.elapsed().ok());
        if !age.is_some_and(|age| age >= older_than) {
            continue;
        }
        let mut path = entry.path();
        if metadata.is_dir() {
            // Windows renames no folder that is still in use, so an installer
            // that waits for an answer keeps its files
            let aside = parent.join(format!("{prefix}{}", uuid::Uuid::new_v4().simple()));
            if let Err(err) = fs::rename(&path, &aside) {
                log::debug!("{} is still in use: {err}", path.display());
                continue;
            }
            path = aside;
        }
        // Neither follows a link, on the way in or below
        let removed = if metadata.is_dir() { fs::remove_dir_all(&path) } else { fs::remove_file(&path) };
        match removed {
            Ok(()) => log::info!("Removed what an installer left: {}", path.display()),
            Err(err) => log::debug!("{} stays: {err}", path.display()),
        }
    }
}

/// Copies of a person's settings in a folder only administrators can write
/// to. They go when this is dropped.
pub(in crate::platform::windows) struct SettingsCopy {
    folder: PathBuf,
    config: PathBuf,
}

impl SettingsCopy {
    pub(in crate::platform::windows) fn config(&self) -> &Path {
        &self.config
    }
}

impl Drop for SettingsCopy {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.folder) {
            log::warn!("{} stays until the next clean-up: {err}", self.folder.display());
        }
    }
}

/// Copies the config at `config` and what belongs to it, with their dates: an
/// import goes by them. The folder only administrators and SYSTEM can write
/// to, so the service stages a copy here no one can tamper with before it
/// imports it.
pub(in crate::platform::windows) fn copy_settings(config: &Path) -> ResultType<SettingsCopy> {
    let folder = path()?.with_extension("settings");
    create(&folder)?;
    copy_settings_to(config, folder)
}

/// Copies the person's settings into a local folder the service can read,
/// for a profile the service can't reach itself: one on a network share or a
/// mapped drive, which lives in the person's session. The installer runs
/// this as that person, so it reads the share. The folder is this person's
/// own, not the administrators-only one of [`copy_settings`] (which they
/// could not write into), under the same parent and with the same prefix so
/// a later clean-up removes it. It holds only a copy of settings the person
/// already has, which an import trusts no more than it trusts them.
pub(in crate::platform::windows) fn stage_settings_for_service(
    config: &Path,
) -> ResultType<SettingsCopy> {
    let folder = path()?.with_extension("settings");
    fs::create_dir(&folder)
        .map_err(|err| anyhow!("Failed to create staging directory {}: {err}", folder.display()))?;
    copy_settings_to(config, folder)
}

fn copy_settings_to(config: &Path, folder: PathBuf) -> ResultType<SettingsCopy> {
    let (Some(from), Some(name), Some(stem)) =
        (config.parent(), config.file_name(), config.file_stem().and_then(|stem| stem.to_str()))
    else {
        bail!("{} is no settings file", config.display());
    };
    let copy = SettingsCopy { config: folder.join(name), folder };
    fs::copy(config, &copy.config)?;
    // The options, the local ones and the counter of the sealed requests
    for name in [format!("{stem}2.toml"), format!("{stem}_local.toml"), format!("{stem}_sequence")] {
        match fs::copy(from.join(&name), copy.folder.join(&name)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
    }
    Ok(copy)
}

fn temporary_parent(temporary: &Path) -> ResultType<PathBuf> {
    let parent = if has_reparse_parent(temporary)? {
        let fallback = get_known_folder(&FOLDERID_ProgramData)?;
        if has_reparse_parent(&fallback)? {
            bail!(
                "Installer fallback directory contains a reparse point: {}",
                fallback.display()
            );
        }
        log::warn!(
            "Installer temporary directory contains a reparse point; using {} instead of {}",
            fallback.display(),
            temporary.display()
        );
        fallback
    } else {
        temporary.to_owned()
    };
    if !supports_acls(&parent).map_err(|error| {
        anyhow!(
            "Failed to inspect installer volume {}: {error}",
            parent.display()
        )
    })? {
        bail!(
            "Installer temporary volume does not support persistent ACLs: {}",
            parent.display()
        );
    }
    Ok(parent)
}

fn has_reparse_parent(path: &Path) -> ResultType<bool> {
    for parent in path.ancestors() {
        let metadata = fs::symlink_metadata(parent).map_err(|err| {
            anyhow!(
                "Failed to inspect installer temporary parent {}: {err}",
                parent.display()
            )
        })?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Ok(true);
        }
        if !metadata.is_dir() {
            bail!(
                "Installer temporary parent is not a regular directory: {}",
                parent.display()
            );
        }
    }
    Ok(false)
}

fn supports_acls(path: &Path) -> ResultType<bool> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            GetVolumeInformationByHandleW, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        },
    };

    let directory = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    let mut flags = 0;
    unsafe {
        GetVolumeInformationByHandleW(
            HANDLE(directory.as_raw_handle()),
            None,
            None,
            None,
            Some(&mut flags),
            None,
        )?;
    }
    Ok(flags & winapi::um::winnt::FILE_PERSISTENT_ACLS != 0)
}

pub(super) fn create(path: &Path) -> ResultType<()> {
    let wide_path = wide_string(path_for_cmd_environment(path)?);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // OWNER RIGHTS removes the ordinary creator's implicit WRITE_DAC permission.
    // The owner can inspect the ACL, but only Administrators/SYSTEM can modify contents.
    // https://learn.microsoft.com/windows-server/identity/ad-ds/manage/understand-special-identities-groups#owner-rights
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;RC;;;OW)"),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let result = unsafe { CreateDirectoryW(PCWSTR(wide_path.as_ptr()), Some(&attributes)) };
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    result.map_err(|err| {
        anyhow!(
            "Failed to create protected installer directory {}: {err}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use winapi::um::winnt::MAXIMUM_ALLOWED;
    use windows::{
        core::{Owned, BOOL},
        Win32::{
            Foundation::HANDLE,
            Security::{
                AccessCheck,
                Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
                DuplicateToken, SecurityImpersonation, DACL_SECURITY_INFORMATION, GENERIC_MAPPING,
                GROUP_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PRIVILEGE_SET,
                TOKEN_DUPLICATE, TOKEN_QUERY,
            },
            Storage::FileSystem::{
                FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
                READ_CONTROL,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    #[test]
    fn protected_directory_enforces_creator_permissions() {
        let elevated =
            super::super::super::is_elevated(None).expect("creator elevation should be available");
        // The user-owned parent allows cleanup through DELETE_CHILD. AccessCheck
        // below checks the child's DACL, not that separate parent permission.
        let directory = std::env::temp_dir().join(format!(
            "rustdesk_installer_acl_{}",
            uuid::Uuid::new_v4().simple()
        ));
        create(&directory).expect("production directory creation should succeed");
        let access = creator_directory_access(&directory);
        fs::remove_dir(&directory).expect("test directory should be removed");
        let expected = if elevated {
            FILE_ALL_ACCESS
        } else {
            READ_CONTROL
        };
        assert_eq!(
            access.expect("the created directory's access should be checked"),
            (true, expected.0),
            "only elevated administrators may modify the protected directory"
        );
    }

    fn creator_directory_access(path: &Path) -> ResultType<(bool, u32)> {
        let wide_path = wide_string(path_for_cmd_environment(path)?);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            GetNamedSecurityInfoW(
                PCWSTR(wide_path.as_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                &mut descriptor,
            )
            .ok()?;
        }
        let _descriptor = unsafe { Owned::new(HLOCAL(descriptor.0)) };
        let token = creator_impersonation_token()?;
        let mapping = GENERIC_MAPPING {
            GenericRead: FILE_GENERIC_READ.0,
            GenericWrite: FILE_GENERIC_WRITE.0,
            GenericExecute: FILE_GENERIC_EXECUTE.0,
            GenericAll: FILE_ALL_ACCESS.0,
        };
        let mut privileges = PRIVILEGE_SET::default();
        let mut privilege_size = mem::size_of::<PRIVILEGE_SET>() as u32;
        let mut granted = 0;
        let mut allowed = BOOL::default();
        unsafe {
            AccessCheck(
                descriptor,
                *token,
                MAXIMUM_ALLOWED,
                &mapping,
                Some(&mut privileges),
                &mut privilege_size,
                &mut granted,
                &mut allowed,
            )?;
        }
        Ok((allowed.as_bool(), granted))
    }

    fn creator_impersonation_token() -> ResultType<Owned<HANDLE>> {
        let mut token = HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE,
                &mut token,
            )?
        };
        let token = unsafe { Owned::new(token) };
        let mut impersonation = HANDLE::default();
        unsafe { DuplicateToken(*token, SecurityImpersonation, &mut impersonation)? };
        Ok(unsafe { Owned::new(impersonation) })
    }
}
