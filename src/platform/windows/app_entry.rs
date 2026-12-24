//! Puts back what an antivirus program kept from an installer: the app's entry
//! under Apps and its shortcuts (neodeskapp/neodesk#1276).
//!
//! An antivirus program that ends an installer can take these away and refuse
//! everybody the same names until the computer restarts. A version installed
//! over it then runs, but has no entry and no shortcuts: nobody
//! finds it or can remove it. So the service writes them when the entry is
//! missing, once after its start: a restart of the computer is what helps
//! when they are refused. The same for the choice about the firewall rules,
//! which is kept beside the version.
//!
//! Only for an install the exe made and finished
//! (install_commands::EXE_INSTALL_VALUE): every removal takes that mark away
//! first, and an MSI has its entry from Windows Installer. A missing shortcut
//! alone stays away, somebody may have deleted it.

use super::{
    get_custom_icon, get_directory_size_kb, get_install_info, get_reg_of_hkcr, get_subkey,
    install_commands,
    installer_shell::{get_known_folder, shortcut_bytes},
    msi_registry, HKLM_PREFIX, REG_NAME_INSTALL_DESKTOPSHORTCUTS,
    REG_NAME_INSTALL_STARTMENUSHORTCUTS,
};
use hbb_common::{config, log, ResultType};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use windows::Win32::UI::Shell::{FOLDERID_ProgramData, FOLDERID_PublicDesktop};
use winreg::{
    enums::{HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY, KEY_WRITE},
    RegKey,
};

/// How long after its start the service looks: an MSI starts it a moment
/// before Windows Installer writes the entry, and an install writes its mark
/// after that.
pub(super) const RESTORE_AFTER: Duration = Duration::from_secs(60);

/// Runs in the service, once after its start.
pub(super) fn restore() {
    let app_name = crate::get_app_name();
    let (_, path, _, exe) = get_install_info();
    if !super::runs_as_installed(&exe) {
        return;
    }
    let ext = format!(".{}", app_name.to_lowercase());
    if get_reg_of_hkcr(&ext, install_commands::EXE_INSTALL_VALUE).as_deref() != Some("1") {
        return;
    }
    match msi_registry::find_product_code(&app_name) {
        Ok(None) => {}
        // An MSI over an exe install whose entry was missing
        Ok(Some(_)) => return,
        Err(err) => {
            log::warn!("Can't tell whether an MSI installed the app: {err}");
            return;
        }
    }
    match restore_missing(&app_name, &path, &exe, &ext) {
        Ok(true) => log::info!("The app's entry under Apps and its shortcuts were missing and are back"),
        Ok(false) => {}
        Err(err) => log::warn!("The app's entry under Apps is missing: {err}"),
    }
    if let Err(err) = save_firewall_choice(&app_name, &path) {
        log::warn!("The registry doesn't take the choice about the firewall rules, it stays beside the program: {err}");
    }
}

/// Whether an exe install is there that nobody began to remove, for an update
/// that gives it the mark: a removal takes the chosen options away with the
/// app's file class, right after the service.
pub(super) fn is_complete_exe_install(app_name: &str) -> bool {
    let ext = format!(".{}", app_name.to_lowercase());
    get_reg_of_hkcr(&ext, REG_NAME_INSTALL_DESKTOPSHORTCUTS).is_some()
        && matches!(msi_registry::find_product_code(app_name), Ok(None))
}

/// Hands the choice beside the program
/// (install_commands::FIREWALL_CHOICE_FILE) in to the registry, where the MSI
/// and older versions look. Without that file nothing is written: whether
/// rules exist says nothing about what the person chose.
fn save_firewall_choice(app_name: &str, path: &str) -> ResultType<()> {
    let file = Path::new(path).join(install_commands::FIREWALL_CHOICE_FILE);
    let Some(choice) = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| install_commands::read_firewall_choice(&text))
    else {
        if super::registry_firewall_rules(app_name)?.is_none() {
            log::info!("No choice about the firewall rules is saved");
        }
        return Ok(());
    };
    if super::registry_firewall_rules(app_name)? != Some(choice) {
        let (key, _) = RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey_with_flags(
            install_commands::version_subkey(app_name),
            KEY_WRITE | KEY_WOW64_64KEY,
        )?;
        let value = if choice { "1" } else { "0" };
        key.set_value(install_commands::FIREWALL_RULES_VALUE, &value)?;
        log::info!("The choice about the firewall rules was missing in the registry and is back: {value}");
    }
    // A "no" stays beside the program too
    if choice {
        std::fs::remove_file(&file)?;
    }
    Ok(())
}

fn restore_missing(app_name: &str, path: &str, exe: &str, ext: &str) -> ResultType<bool> {
    let subkey = get_subkey(app_name, false);
    let subkey = subkey.strip_prefix(HKLM_PREFIX).unwrap_or(&subkey);
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let there = hklm
        .open_subkey(subkey)
        .and_then(|key| key.get_value::<String, _>("DisplayName"));
    if there.is_ok() {
        return Ok(false);
    }
    // The shortcuts first: the entry says that all of it is there
    for (file, bytes) in shortcuts(app_name, path, exe, ext)? {
        std::fs::write(&file, bytes).map_err(|err| anyhow_at(&file, err))?;
    }
    let (key, _) = hklm.create_subkey(subkey)?;
    let version = crate::VERSION.replace('-', ".");
    let mut numbers = crate::VERSION
        .split(['.', '-'])
        .map(|part| part.parse::<u32>().unwrap_or_default());
    let icon = get_custom_icon(path, exe).unwrap_or_else(|| exe.to_owned());
    for (name, value) in [
        ("DisplayIcon", icon.as_str()),
        ("DisplayVersion", version.as_str()),
        ("Version", version.as_str()),
        ("BuildDate", crate::BUILD_DATE),
        ("InstallLocation", path),
        ("Publisher", app_name),
        ("UninstallString", format!("\"{exe}\" --uninstall").as_str()),
    ] {
        key.set_value(name, &value)?;
    }
    for name in ["VersionMajor", "VersionMinor", "VersionBuild"] {
        key.set_value(name, &numbers.next().unwrap_or_default())?;
    }
    key.set_value("EstimatedSize", &(get_directory_size_kb(path) as u32))?;
    key.set_value("WindowsInstaller", &0u32)?;
    // Last: without it the entry counts as missing
    key.set_value("DisplayName", &app_name.to_owned())?;
    Ok(true)
}

fn anyhow_at(file: &Path, err: std::io::Error) -> hbb_common::anyhow::Error {
    hbb_common::anyhow::anyhow!("{}: {err}", file.display())
}

/// The shortcuts of the install, as the person chose them (install_me).
fn shortcuts(app_name: &str, path: &str, exe: &str, ext: &str) -> ResultType<Vec<(PathBuf, Vec<u8>)>> {
    let icon = get_custom_icon(path, exe);
    let chosen = |name: &str| get_reg_of_hkcr(ext, name).as_deref() == Some("1");
    let programs =
        get_known_folder(&FOLDERID_ProgramData)?.join("Microsoft\\Windows\\Start Menu\\Programs");
    let app = shortcut_bytes(exe, None, icon.as_deref())?;
    let uninstall = shortcut_bytes(exe, Some("--uninstall"), Some("msiexec.exe"))?;
    let app_file = format!("{app_name}.lnk");
    let uninstall_file = format!("Uninstall {app_name}.lnk");
    let mut files = vec![(Path::new(path).join(&uninstall_file), uninstall.clone())];
    if !config::is_outgoing_only() {
        files.push((
            programs.join("Startup").join(format!("{app_name} Tray.lnk")),
            shortcut_bytes(exe, Some("--tray"), icon.as_deref())?,
        ));
    }
    if chosen(REG_NAME_INSTALL_STARTMENUSHORTCUTS) {
        let folder = programs.join(app_name);
        std::fs::create_dir_all(&folder)?;
        files.push((folder.join(&app_file), app.clone()));
        files.push((folder.join(&uninstall_file), uninstall));
    }
    if chosen(REG_NAME_INSTALL_DESKTOPSHORTCUTS) {
        files.push((get_known_folder(&FOLDERID_PublicDesktop)?.join(&app_file), app));
    }
    Ok(files)
}
