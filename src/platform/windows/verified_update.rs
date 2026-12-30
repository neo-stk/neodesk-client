mod file;

use super::{
    admins_alone, get_custom_client_staging_dir, get_reg_of_hkcr,
    handle_custom_client_staging_dir_before_update,
    installer_files::ProtectedInstallFile,
    installer_handoff::{run_cmds, InstallCommands},
    installer_shell::path_for_cmd_environment,
    remove_custom_client_staging_dir, ResultType, REG_NAME_INSTALL_PRINTER,
};
use hbb_common::{allow_err, anyhow::anyhow, bail, log};
use std::path::Path;

pub use file::{copy_and_verify_update_file_sha256, VerifiedUpdateFile};

use crate::platform::VERIFIED_UPDATE_FILE_PREFIX;
const VERIFIED_EXE_FILENAME: &str = "update.exe";
const VERIFIED_MSI_FILENAME: &str = "update.msi";
const VERIFIED_UPDATE_COPY_FAILURE_EXIT_CODE: u32 = 0x5253_0009;
const VERIFIED_EXE_LAUNCH_FAILURE_EXIT_CODE: u32 = 0x5253_000C;

/// Whether `dir`, the custom client staging directory, the folder it is in
/// and its `custom.txt` belong to the system and administrators alone.
pub(super) fn is_system_staging(dir: &Path) -> bool {
    let folders = [dir.parent().unwrap_or(dir), dir];
    let checked = folders
        .iter()
        .try_for_each(|folder| {
            if !std::fs::symlink_metadata(folder)?.is_dir() {
                bail!("{} is not a folder", folder.display());
            }
            admins_alone(folder)
        })
        .and_then(|()| admins_alone(&dir.join("custom.txt")));
    if let Err(err) = &checked {
        log::info!("The update takes no staged custom client file: {err}");
    }
    checked.is_ok()
}

pub fn update_to_verified(file: &str, expected_sha256: &str, expected_size: u64) -> ResultType<()> {
    let extension = file::update_file_extension(file).unwrap_or_default();
    if extension != "exe" && extension != "msi" {
        bail!("Unsupported update file format: {}", file);
    }

    let update_file = copy_and_verify_update_file_sha256(file, expected_sha256)?;
    if let Err(err) = update_file.verify_size(expected_size) {
        update_file.cleanup();
        return Err(err);
    }
    let update_path = match update_file.path_str() {
        Ok(path) => path.to_owned(),
        Err(err) => {
            update_file.cleanup();
            return Err(err);
        }
    };
    let custom_client_staging_dir = get_custom_client_staging_dir();
    if crate::is_custom_client() {
        if let Err(err) = handle_custom_client_staging_dir_before_update(&custom_client_staging_dir)
        {
            update_file.cleanup();
            return Err(err);
        }
    } else {
        // Clean up any residual staging directory from previous custom client.
        allow_err!(remove_custom_client_staging_dir(&custom_client_staging_dir));
    }

    let result = launch_verified_update(&extension, &update_path, expected_sha256);
    clear_custom_client_staging_after_launch_failure(&custom_client_staging_dir, &result);
    update_file.cleanup();
    result
}

fn launch_verified_update(
    extension: &str,
    update_path: &str,
    expected_sha256: &str,
) -> ResultType<()> {
    match extension {
        "exe" => {
            if let Err(err) = launch_verified_exe(update_path, expected_sha256) {
                bail!("Failed to run the update exe: {}", err);
            }
        }
        "msi" => {
            if let Err(err) = install_verified_msi(update_path, expected_sha256, false) {
                bail!("Failed to run the update msi: {}", err);
            }
        }
        _ => bail!("Unsupported update file format: {}", update_path),
    }
    Ok(())
}

fn launch_verified_exe(exe: &str, expected_sha256: &str) -> ResultType<()> {
    let update = ProtectedInstallFile::copy_verified(Path::new(exe), expected_sha256)?;
    let source = path_for_cmd_environment(update.path())?;
    let commands = format!(
        "set \"RUSTDESK_VERIFIED_EXE_SOURCE={source}\"\r\n\
         set \"RUSTDESK_VERIFIED_EXE=%RUSTDESK_OUTPUT_DIR%\\{VERIFIED_EXE_FILENAME}\"\r\n\
         copy /B /Y \"%RUSTDESK_VERIFIED_EXE_SOURCE%\" \"%RUSTDESK_VERIFIED_EXE%\" > nul || exit /b {VERIFIED_UPDATE_COPY_FAILURE_EXIT_CODE}\r\n\
         start \"\" /wait \"%RUSTDESK_VERIFIED_EXE%\" --update || exit /b {VERIFIED_EXE_LAUNCH_FAILURE_EXIT_CODE}"
    );
    run_cmds(
        InstallCommands {
            script: commands,
            files: vec![update],
        },
        false,
        "update-exe",
    )
}

fn verified_msi_install_commands(msi: &Path, quiet: bool) -> ResultType<String> {
    use windows::Win32::Foundation::{
        ERROR_SUCCESS, ERROR_SUCCESS_REBOOT_INITIATED, ERROR_SUCCESS_REBOOT_REQUIRED,
    };

    // The input is already verified and protected, including its parent path.
    // Execute the copy from the protected runner to exclude adjacent untrusted files.
    let source = path_for_cmd_environment(msi)?;
    let quiet_args = if quiet { " /qn" } else { "" };
    let app_name = crate::get_app_name();
    let subkey = format!(".{}", app_name.to_lowercase());
    let printer_installed = get_reg_of_hkcr(&subkey, REG_NAME_INSTALL_PRINTER).as_deref()
        != Some("0")
        && remote_printer::is_rd_printer_installed(&app_name).unwrap_or_else(|err| {
            log::warn!(
                "Failed to check printer installation status: {err}; skipping printer installation"
            );
            false
        });
    let printer_args = if printer_installed {
        ""
    } else {
        " INSTALLPRINTER=0"
    };
    Ok(format!(
        "set \"RUSTDESK_VERIFIED_MSI_SOURCE={source}\"\r\n\
         set \"RUSTDESK_VERIFIED_MSI=%RUSTDESK_OUTPUT_DIR%\\{VERIFIED_MSI_FILENAME}\"\r\n\
         copy /B /Y \"%RUSTDESK_VERIFIED_MSI_SOURCE%\" \"%RUSTDESK_VERIFIED_MSI%\" > nul || exit /b {VERIFIED_UPDATE_COPY_FAILURE_EXIT_CODE}\r\n\
         msiexec.exe /i \"%RUSTDESK_VERIFIED_MSI%\"{quiet_args}{printer_args} REBOOT=ReallySuppress /norestart\r\n\
         set \"RUSTDESK_MSI_EXIT_CODE=%ERRORLEVEL%\"\r\n\
         if \"%RUSTDESK_MSI_EXIT_CODE%\"==\"{reboot_initiated}\" exit /b {success}\r\n\
         if \"%RUSTDESK_MSI_EXIT_CODE%\"==\"{reboot_required}\" exit /b {success}\r\n\
         exit /b %RUSTDESK_MSI_EXIT_CODE%",
        success = ERROR_SUCCESS.0,
        reboot_initiated = ERROR_SUCCESS_REBOOT_INITIATED.0,
        reboot_required = ERROR_SUCCESS_REBOOT_REQUIRED.0,
    ))
}

pub(super) fn install_verified_msi(
    msi: &str,
    expected_sha256: &str,
    quiet: bool,
) -> ResultType<()> {
    let update = ProtectedInstallFile::copy_verified(Path::new(msi), expected_sha256)?;
    run_cmds(
        InstallCommands {
            script: verified_msi_install_commands(update.path(), quiet)?,
            files: vec![update],
        },
        false,
        "update-msi",
    )
}

fn clear_custom_client_staging_after_launch_failure(
    staging_dir: &Path,
    launch_result: &ResultType<()>,
) {
    if launch_result.is_ok() {
        return;
    }
    if let Err(err) = remove_custom_client_staging_dir(staging_dir) {
        log::warn!(
            "Failed to clear custom client staging directory {:?}: {}",
            staging_dir,
            err
        );
    }
}

pub fn schedule_current_verified_update_file_cleanup() -> ResultType<()> {
    let current_exe = std::env::current_exe()?;
    if should_schedule_verified_update_cleanup(&current_exe) {
        schedule_file_removal_on_reboot(&current_exe)?;
    }
    Ok(())
}

fn should_schedule_verified_update_cleanup(path: &Path) -> bool {
    // UAC may run under another account whose TEMP directory differs from the caller's.
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(VERIFIED_UPDATE_FILE_PREFIX) && name.ends_with(".exe"))
}

fn schedule_file_removal_on_reboot(path: &Path) -> ResultType<()> {
    use windows::{
        core::{HSTRING, PCWSTR},
        Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT},
    };

    unsafe {
        MoveFileExW(
            &HSTRING::from(path),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    }
    .map_err(|err| {
        anyhow!(
            "Failed to schedule verified update file cleanup for {}: {}",
            path.display(),
            err
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_cleanup_for_verified_exe_only() {
        assert!(should_schedule_verified_update_cleanup(Path::new(
            r"C:\Temp\neodesk-verified-123-456.exe"
        )));
        for path in [
            r"C:\Temp\neodesk-verified-123-456.msi",
            r"C:\Temp\rustdesk.exe",
            r"C:\Temp\neodesk-verified-123-456.exe.bak",
        ] {
            assert!(!should_schedule_verified_update_cleanup(Path::new(path)));
        }
    }

    /// The part with a folder of the system needs administrator rights.
    #[test]
    fn an_update_takes_staged_settings_from_the_system_s_folder() {
        let root = std::env::temp_dir().join(format!("nd-staging-{}", hbb_common::rand::random::<u64>()));
        let dir = root.join("CustomClientStaging");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("custom.txt"), b"custom client").unwrap();
        let person = is_system_staging(&dir);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!person);

        if !crate::platform::is_elevated(None).unwrap_or(false) {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "a runner is elevated");
            eprintln!("skipped: the folder belongs to administrators");
            return;
        }
        crate::headless::windows::make_private_dir(&root).unwrap();
        crate::headless::windows::make_private_dir(&dir).unwrap();
        let empty = is_system_staging(&dir);
        crate::headless::windows::write_install_file_at(&dir.join("custom.txt"), "custom client").unwrap();
        let system = is_system_staging(&dir);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(!empty && system);
    }

    #[test]
    fn failed_verified_update_launch_clears_staged_custom_client_file() {
        let staging_dir = std::env::temp_dir().join(format!(
            "rustdesk-update-staging-cleanup-test-{}-{}",
            std::process::id(),
            hbb_common::rand::random::<u64>()
        ));
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staged_file = staging_dir.join("custom.txt");
        std::fs::write(&staged_file, b"custom client").unwrap();
        let successful_launch: ResultType<()> = Ok(());
        clear_custom_client_staging_after_launch_failure(&staging_dir, &successful_launch);
        assert!(staged_file.exists());
        let launch_result: ResultType<()> = Err(hbb_common::anyhow::anyhow!("launch failed"));

        clear_custom_client_staging_after_launch_failure(&staging_dir, &launch_result);

        assert!(!staged_file.exists());
        std::fs::remove_dir_all(staging_dir).unwrap();
    }
}
