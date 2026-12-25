//! NeoDesk Desktop and the NeoDesk Companion on one Windows computer
//! (neodeskapp/neodesk#812): who opens neodesk:// links, how Desktop hands
//! the Companion's links on, and the marker font both apps put there. The
//! rules are in link_schemes.rs; this file reads and writes the registry.
//!
//! - The computer's neodesk:// entry starts Desktop when it is installed,
//!   else the Companion ([`settle_machine_links`]). The install of either
//!   app, its removal and its service (at start and every few minutes)
//!   settle it, so an app removed by an older release that deleted the
//!   entry gets it back.
//! - The installed Companion records its exe under HKLM
//!   ([`record_companion`]); Desktop starts that exe, and only that, with a
//!   link of the Companion as its one argument ([`hand_to_companion`]).
//! - The marker font stays while either app is installed
//!   ([`keeps_marker_font`], [`ensure_marker_font`]).

use std::path::Path;

use hbb_common::{log, ResultType};
use winreg::{enums::*, RegKey};

use super::link_schemes;

/// Where the installed Companion records its exe. Only administrators and
/// SYSTEM write under HKLM\SOFTWARE.
const COMPANION_KEY: &str = "SOFTWARE\\NeoDesk\\Companion";
const COMPANION_EXE_VALUE: &str = "Exe";
/// Set for a process that got its link from the other app ([`take_handed`]).
const HANDED_LINK_ENV: &str = "NEODESK_LINK_HANDED";
/// The names Desktop installs under, today's and before the rename.
const DESKTOP_NAMES: [&str; 2] = ["NeoDesk Desktop", "NeoDesk Client"];
/// The generic Companion's folders; a branded one is found by its record.
const COMPANION_NAMES: [&str; 2] = ["NeoDesk Companion", "NeoDesk Support Agent"];

fn scheme_key() -> String {
    format!("Software\\Classes\\{}", hbb_common::config::URI_SCHEME)
}

fn scheme_command_key() -> String {
    format!("{}\\shell\\open\\command", scheme_key())
}

/// The Program Files folders as the computer names them (HKLM, not the
/// environment, which the person's process may change).
fn program_files() -> Vec<String> {
    let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey("SOFTWARE\\Microsoft\\Windows\\CurrentVersion")
    else {
        return vec!["C:\\Program Files".to_owned()];
    };
    ["ProgramFilesDir", "ProgramW6432Dir", "ProgramFilesDir (x86)"]
        .iter()
        .filter_map(|name| key.get_value::<String, _>(name).ok())
        .filter(|dir| !dir.trim().is_empty())
        .collect()
}

fn same_exe(a: &str, b: &str) -> bool {
    a.trim().replace('/', "\\").eq_ignore_ascii_case(&b.trim().replace('/', "\\"))
}

/// NeoDesk Desktop's installed exe.
pub fn desktop_exe() -> Option<String> {
    DESKTOP_NAMES
        .iter()
        .map(|name| super::install_exe_of(name))
        .find(|exe| exe.is_file())
        .map(|exe| exe.to_string_lossy().into_owned())
}

/// The installed Companion's exe: the one it recorded, or the generic
/// Companion's folder, when it is a neodesk.exe in a folder of its own
/// under Program Files and there.
pub fn companion_exe() -> Option<String> {
    let pf = program_files();
    let pf: Vec<&str> = pf.iter().map(String::as_str).collect();
    let recorded = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(COMPANION_KEY)
        .and_then(|key| key.get_value::<String, _>(COMPANION_EXE_VALUE))
        .ok();
    recorded
        .into_iter()
        .chain(
            COMPANION_NAMES
                .iter()
                .map(|name| super::install_exe_of(name).to_string_lossy().into_owned()),
        )
        .find(|exe| link_schemes::companion_exe_ok(exe, &pf) && Path::new(exe).is_file())
}

/// In the installed Companion: records `exe` as the Companion's.
pub fn record_companion(exe: &str) -> ResultType<()> {
    let (key, _) = RegKey::predef(HKEY_LOCAL_MACHINE).create_subkey(COMPANION_KEY)?;
    key.set_value(COMPANION_EXE_VALUE, &exe.to_owned())?;
    Ok(())
}

/// In the Companion's removal: forgets the record while it names `exe`.
pub fn forget_companion(exe: &str) {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let ours = hklm
        .open_subkey(COMPANION_KEY)
        .and_then(|key| key.get_value::<String, _>(COMPANION_EXE_VALUE))
        .map_or(false, |recorded| same_exe(&recorded, exe));
    if ours {
        if let Err(err) = hklm.delete_subkey_all(COMPANION_KEY) {
            log::warn!("The Companion's record stays: {err}");
        }
    }
}

/// The installed apps apart from `leaving` (an app whose removal runs):
/// Desktop's exe and the Companion's.
fn installed_apps(leaving: Option<&str>) -> (Option<String>, Option<String>) {
    let stays = |exe: Option<String>| exe.filter(|exe| leaving.map_or(true, |l| !same_exe(exe, l)));
    (stays(desktop_exe()), stays(companion_exe()))
}

/// Points the computer's neodesk:// entry at Desktop when it is installed,
/// else at the Companion, and removes it without either. `leaving` is the
/// exe of an app whose removal runs. An entry of a program that is no
/// NeoDesk stays.
pub fn settle_machine_links(leaving: Option<&str>) -> ResultType<()> {
    let (desktop, companion) = installed_apps(leaving);
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let current = hklm
        .open_subkey(scheme_command_key())
        .and_then(|key| key.get_value::<String, _>(""))
        .ok();
    if current
        .as_deref()
        .map_or(false, |command| !command.trim().is_empty() && !link_schemes::starts_neodesk(command))
    {
        log::info!("neodesk:// stays with the program that has it");
        return Ok(());
    }
    match link_schemes::scheme_program(desktop.as_deref(), companion.as_deref()) {
        Some(exe) => {
            let command = format!("\"{exe}\" \"%1\"");
            if current.as_deref() != Some(command.as_str()) {
                let (key, _) = hklm.create_subkey(scheme_key())?;
                key.set_value("URL Protocol", &"")?;
                let (key, _) = hklm.create_subkey(scheme_command_key())?;
                key.set_value("", &command)?;
                log::info!("neodesk:// links open in {exe}");
            }
        }
        None => {
            if hklm.open_subkey(scheme_key()).is_ok() {
                hklm.delete_subkey_all(scheme_key())?;
                log::info!("neodesk:// links go: no NeoDesk app is installed");
            }
        }
    }
    Ok(())
}

/// Whether the marker font stays while the app at `leaving` is removed:
/// another NeoDesk app is installed.
pub fn keeps_marker_font(leaving: &str) -> bool {
    let (desktop, companion) = installed_apps(Some(leaving));
    desktop.is_some() || companion.is_some()
}

/// Puts the marker font back into the Fonts folder when it is missing,
/// for an installed app whose fonts another app's removal took.
pub fn ensure_marker_font() {
    let Some(windir) = std::env::var_os("SystemRoot") else {
        return;
    };
    let fonts = Path::new(&windir).join("Fonts");
    let file = fonts.join(super::super::marker_font::FILE_NAME);
    if !file.exists() {
        if let Err(err) = std::fs::write(&file, super::super::marker_font::FONT) {
            log::warn!("The marker font did not go back: {err}");
            return;
        }
        log::info!("Put the marker font back into {}", fonts.display());
    }
    let registered = RegKey::predef(HKEY_LOCAL_MACHINE)
        .create_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Fonts")
        .and_then(|(key, _)| {
            key.set_value(
                super::install_commands::MARKER_FONT_VALUE,
                &super::install_commands::MARKER_FONT_FILE.to_owned(),
            )
        });
    if let Err(err) = registered {
        log::warn!("The marker font is not registered: {err}");
    }
}

/// `--settle-links`: the MSI's install and the service. The installed
/// Companion records its exe; then the computer's neodesk:// entry and the
/// marker font are settled.
pub fn settle_installed() {
    if super::is_installed() && crate::onboard::is_companion_package() {
        if let Ok(exe) = std::env::current_exe() {
            if let Err(err) = record_companion(&exe.to_string_lossy()) {
                log::warn!("The Companion's record is not written: {err}");
            }
        }
    }
    if let Err(err) = settle_machine_links(None) {
        log::warn!("neodesk:// links are not settled: {err}");
    }
    if super::is_installed() {
        ensure_marker_font();
    }
}

/// `--settle-links-leaving`: the MSI's removal, before the files go.
pub fn settle_leaving() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let exe = exe.to_string_lossy().into_owned();
    if crate::onboard::is_companion_package() {
        forget_companion(&exe);
    }
    if let Err(err) = settle_machine_links(Some(&exe)) {
        log::warn!("neodesk:// links are not settled: {err}");
    }
}

/// The lines of the exe install script that register neodesk:// for
/// `nested_exe`: none for the Companion while Desktop is installed, which
/// keeps the links and hands the Companion's on; the Companion records its
/// exe either way.
pub fn install_commands(nested_exe: &str, exe: &str) -> String {
    let scheme = hbb_common::config::URI_SCHEME;
    let companion = crate::onboard::is_companion_package();
    let record = if companion {
        format!(
            "reg add \"HKEY_LOCAL_MACHINE\\{COMPANION_KEY}\" /f /v {COMPANION_EXE_VALUE} /t REG_SZ /d \"{exe}\""
        )
    } else {
        String::new()
    };
    if companion && desktop_exe().is_some() {
        log::info!("neodesk:// stays with NeoDesk Desktop, which hands the Companion's links on");
        return record;
    }
    format!("
    reg add HKEY_CLASSES_ROOT\\{scheme} /f
    reg add HKEY_CLASSES_ROOT\\{scheme} /f /v \"URL Protocol\" /t REG_SZ /d \"\"
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell /f
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell\\open /f
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell\\open\\command /f
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell\\open\\command /f /ve /t REG_SZ /d \"\\\"{nested_exe}\\\" \\\"%%1\\\"\"
    {record}
    ")
}

/// The lines of the exe uninstall script for neodesk:// while the app at
/// `leaving` goes: the entry moves to the other app, or goes without one;
/// the Companion's record goes with the Companion.
pub fn uninstall_commands(leaving: &str) -> String {
    let scheme = hbb_common::config::URI_SCHEME;
    let forget = if crate::onboard::is_companion_package() {
        format!("reg delete \"HKEY_LOCAL_MACHINE\\{COMPANION_KEY}\" /f")
    } else {
        String::new()
    };
    let (desktop, companion) = installed_apps(Some(leaving));
    match link_schemes::scheme_program(desktop.as_deref(), companion.as_deref()) {
        Some(other) => {
            let other = super::escape_nested_cmd_ampersands(other);
            format!("
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell\\open\\command /f /ve /t REG_SZ /d \"\\\"{other}\\\" \\\"%%1\\\"\"
    {forget}
    ")
        }
        None => format!("
    reg delete HKEY_CLASSES_ROOT\\{scheme} /f
    {forget}
    "),
    }
}

/// Whether this process got its link from the other app. Takes the mark out
/// of the environment, so nothing this process starts inherits it, such as a
/// browser that opens links itself. Once, at the start.
pub fn take_handed() -> bool {
    let handed = std::env::var_os(HANDED_LINK_ENV).is_some();
    std::env::remove_var(HANDED_LINK_ENV);
    handed
}

/// In NeoDesk Desktop: starts the installed Companion with `link` when it
/// is one of the Companion's links and wasn't handed on before (`handed`)
/// (link_handover.rs [`hands_to_companion`]). Nothing in the link picks the
/// program: it is the Companion's recorded exe, started directly (no shell)
/// with the link as its one argument. True when the Companion took it.
///
/// A support invite puts the process it starts into quick support, which its
/// children inherit. The Companion decides for itself whether the invite is
/// one of its own server.
///
/// [`hands_to_companion`]: crate::platform::link_handover::hands_to_companion
pub fn hand_to_companion(link: &str, handed: bool) -> bool {
    if crate::onboard::is_companion_package() {
        return false;
    }
    let Some(exe) = companion_exe() else {
        return false;
    };
    let own = std::env::current_exe()
        .ok()
        .map(|own| own.to_string_lossy().into_owned());
    if !crate::platform::link_handover::hands_to_companion(link, handed, own.as_deref(), &exe) {
        return false;
    }
    match std::process::Command::new(&exe)
        .arg(link)
        .env_remove(crate::onboard::QUICK_SUPPORT_ENV)
        .env(HANDED_LINK_ENV, "1")
        .spawn()
    {
        Ok(_) => {
            log::info!("Handed a Companion link to {exe}");
            true
        }
        Err(err) => {
            log::warn!("The Companion at {exe} did not start: {err}");
            false
        }
    }
}
