//! Lines of the elevated install script that name the app. The app name is
//! the service name and the name of the install folder, the shortcuts and
//! the registry keys, and a custom client's name can hold spaces,
//! apostrophes, `&`, brackets and letters outside ASCII.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/platform/windows/install_commands.rs`.

/// Refuses a name the install can't use. Inside double quotes cmd.exe takes
/// every character literally except `"` and `%` (the script runs with
/// delayed expansion off), and the other characters here can't be in a
/// folder or shortcut name.
pub fn validate_app_name(name: &str) -> Result<(), String> {
    const REFUSED: &[char] = &['"', '%', '\\', '/', ':', '*', '?', '<', '>', '|'];
    if name.trim().is_empty() {
        return Err("The application name is empty.".to_owned());
    }
    if name.trim() != name || name.ends_with('.') {
        return Err(format!(
            "The application name \"{name}\" starts or ends with a space or ends with a dot, which Windows drops from folder names."
        ));
    }
    // The longest name a Windows service can have.
    if name.encode_utf16().count() > 256 {
        return Err("The application name is longer than 256 characters.".to_owned());
    }
    if let Some(c) = name.chars().find(|c| REFUSED.contains(c) || c.is_control()) {
        return Err(format!(
            "The application name {name:?} contains {c:?}, which Windows does not allow in a folder or shortcut name or which the installer cannot pass on."
        ));
    }
    Ok(())
}

/// `"value"`, one argument for cmd.exe and for the program it starts.
pub fn quoted(value: &str) -> String {
    format!("\"{value}\"")
}

/// A value inside `\"...\"` of a quoted argument stands outside cmd.exe's
/// quotes, so its `^` and `&` need a caret.
fn nested(value: &str) -> String {
    value.replace('^', "^^").replace('&', "^&")
}

pub fn stop_service(name: &str) -> String {
    format!("sc stop {}", quoted(name))
}

/// Has the service take away what the console's resources set up, before the
/// uninstall stops it: this script runs as an administrator, which can't
/// (fleet/mod.rs remove_resources_command). Nothing when the app stays.
pub fn remove_fleet_resources(exe: &str, for_reinstall: bool) -> String {
    if for_reinstall {
        return String::new();
    }
    // The path can have letters outside ASCII
    format!("chcp 65001\n    {} --remove-fleet-resources", quoted(exe))
}

pub fn delete_service(name: &str) -> String {
    format!("sc delete {}", quoted(name))
}

/// Starts the service `name`; when it doesn't start and isn't running,
/// the script fails at its end ([`replaced_check`]).
pub fn start_service_or_fail(name: &str) -> String {
    let name = quoted(name);
    format!("sc start {name} || sc query {name} | find \"RUNNING\" >nul || set \"{NOT_REPLACED}=1\"")
}

/// What the app's own program does with its service when it is started with
/// `--service-control` (flutter/windows/runner/service_control.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStep {
    /// [`create_service`]
    Create,
    /// [`start_service_or_fail`]
    Start,
    /// [`stop_service`] and [`delete_service`]
    Remove,
}

/// Set while the service step still has to run through `sc`.
const BY_SCRIPT: &str = "ND_SERVICE_BY_SCRIPT";

/// Why the program couldn't do the service step, as a Windows error number:
/// 0 when it did, or when nobody asked it.
const SERVICE_ERROR: &str = "ND_SERVICE_ERROR";
/// Stands for a program that ended without a Windows error, as in a crash.
const SERVICE_ERROR_UNKNOWN: u32 = 0xFFFF;
/// The script's exit code is one of these plus [`SERVICE_ERROR`] when the
/// program couldn't do the service step: `sc` did it, or couldn't either.
const BY_SCRIPT_DONE: u32 = 0x5253_0000 + 0x10_0000;
const BY_SCRIPT_FAILED: u32 = 0x5253_0000 + 0x11_0000;

/// What a script does before its first and after its last step, so its exit
/// code says why the program couldn't do the service step.
pub fn service_error_first() -> String {
    format!("set \"{SERVICE_ERROR}=0\"")
}

pub fn service_error_last() -> String {
    format!("if not \"%{SERVICE_ERROR}%\"==\"0\" set /a \"{SERVICE_ERROR}+={BY_SCRIPT_DONE}\" >nul\nexit /b %{SERVICE_ERROR}%")
}

/// What cmd.exe reports, instead of a Windows error, for a program that isn't
/// there.
pub const PROGRAM_NOT_THERE: u32 = 9009;

/// How a script went whose service step the program couldn't do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByScript {
    pub done: bool,
    /// The Windows error, None when the program ended without one.
    pub error: Option<u32>,
}

/// Reads the exit code of a script. None: the program did its service step,
/// or the script had none, or it ended for another reason.
pub fn by_script(exit_code: u32) -> Option<ByScript> {
    let (base, error) = (exit_code & 0xFFFF_0000, exit_code & 0xFFFF);
    let done = match base {
        BY_SCRIPT_DONE => true,
        BY_SCRIPT_FAILED => false,
        _ => return None,
    };
    Some(ByScript { done, error: (error != SERVICE_ERROR_UNKNOWN).then_some(error) })
}

/// Runs `step` through the installed program `exe`, which asks Windows for it
/// directly: some antivirus programs end a script that sets up a service.
/// `script` does the same with `sc`. It runs when the program at `exe` isn't
/// this version's, which would open its window instead and never end, and when
/// the program couldn't do it.
pub fn service_step(step: ServiceStep, name: &str, exe: &str, script: &str) -> String {
    let (operation, program) = match step {
        ServiceStep::Create => ("create", format!(" {}", quoted(exe))),
        ServiceStep::Start => ("start", String::new()),
        ServiceStep::Remove => ("remove", String::new()),
    };
    let script = script
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| format!("if defined {BY_SCRIPT} {}", line.trim()))
        .collect::<Vec<_>>()
        .join("\n");
    // One line per step, no `( )` block: see create_service. The program is
    // called directly: a batch file waits for a window program too, and
    // `start` would open a message box nobody sees when the program is gone
    // or blocked, and wait for it.
    format!(
        "
set \"{BY_SCRIPT}=\"
if defined {NOT_REPLACED} set \"{BY_SCRIPT}=1\"
if not defined {BY_SCRIPT} {exe} --service-control {operation} {name}{program}
if not defined {BY_SCRIPT} set \"{SERVICE_ERROR}=%ERRORLEVEL%\"
if %{SERVICE_ERROR}% LSS 0 set \"{SERVICE_ERROR}={SERVICE_ERROR_UNKNOWN}\"
if %{SERVICE_ERROR}% GTR {SERVICE_ERROR_UNKNOWN} set \"{SERVICE_ERROR}={SERVICE_ERROR_UNKNOWN}\"
if not \"%{SERVICE_ERROR}%\"==\"0\" set \"{BY_SCRIPT}=1\"
{script}
",
        exe = quoted(exe),
        name = quoted(name),
    )
}

/// Creates the service `name` that runs `exe --service`, or points an
/// existing one at `exe`, and starts it; when any of these fails the
/// script fails at its end ([`replaced_check`]), so an install whose
/// service is missing or doesn't run never reports success. One line per
/// step instead of an `if (...) else (...)` block, which a `)` in the
/// unquoted `exe` would end.
pub fn create_service(name: &str, exe: &str) -> String {
    let display = quoted(&format!("{name} Service"));
    let start = start_service_or_fail(name);
    let name = quoted(name);
    let exe = nested(exe);
    format!(
        "
set \"{FOUND}=\" & sc query {name} >nul 2>&1 && set \"{FOUND}=1\"
if defined {FOUND} sc config {name} binpath= \"\\\"{exe}\\\" --service\" start= auto || set \"{NOT_REPLACED}=1\"
if not defined {FOUND} sc create {name} binpath= \"\\\"{exe}\\\" --service\" start= auto DisplayName= {display} || set \"{NOT_REPLACED}=1\"
sc failure {name} reset= 86400 actions= restart/5000/restart/10000/restart/30000
sc failureflag {name} 1
{start}
"
    )
}

/// The variable [`create_service`] sets while the service exists.
const FOUND: &str = "ND_SERVICE_FOUND";

/// Runs `exe --import-config config_path` once as the service `name`, which
/// copies the user's settings into the service's profile. `administrator`:
/// the user is one, so the server they set counts as allowed
/// (server_rights.rs).
pub fn import_config_service(name: &str, exe: &str, config_path: &str, administrator: bool) -> String {
    let display = quoted(&format!("{name} Service"));
    let name = quoted(name);
    let exe = nested(exe);
    let config_path = nested(config_path);
    let by = if administrator { " --by-administrator" } else { "" };
    format!(
        "
sc stop {name}
sc delete {name}
sc create {name} binpath= \"\\\"{exe}\\\" --import-config \\\"{config_path}\\\"{by}\" start= auto DisplayName= {display}
sc start {name}
sc stop {name}
sc delete {name}
"
    )
}

/// The file in the program's folder that has the service take over the
/// person's settings at its next start, once. Only administrators can write
/// there. An install used to run a service of its own for it
/// ([`import_config_service`]), and antivirus programs stop an installer at
/// that.
pub const IMPORT_FILE_NAME: &str = "import-settings.txt";

/// The text of [`IMPORT_FILE_NAME`]; `administrator` as in
/// [`import_config_service`].
pub fn import_file_text(config_path: &str, administrator: bool) -> String {
    format!("{config_path}\n{}\n", if administrator { "administrator" } else { "" })
}

/// Reads [`import_file_text`]: the config's path and whether an administrator
/// set it. None without an absolute path.
pub fn read_import_file(text: &str) -> Option<(String, bool)> {
    let mut lines = text.lines().map(str::trim);
    let path = lines.next().filter(|path| path.get(1..3) == Some(":\\"))?;
    Some((path.to_owned(), lines.next() == Some("administrator")))
}

/// Ends the processes of the client's executable `exe_name`.exe; `filter`
/// is empty or a taskkill ` /FI "..."` filter.
pub fn kill_processes(exe_name: &str, filter: &str) -> String {
    format!(
        "taskkill /F /IM {}{filter}",
        quoted(&format!("{exe_name}.exe"))
    )
}

/// Whether the commands that end the processes of the app in the folders
/// `own` leave the process of the client's executable at `exe` running: a
/// process of another NeoDesk app installed under Program Files, such as
/// NeoDesk Desktop next to the Companion (neodeskapp/neodesk#616). The
/// app's own processes and ones started from anywhere else end as before.
pub fn spares_process(exe: &str, own: &[&str], program_files: &[&str]) -> bool {
    let norm = |path: &str| path.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let exe = norm(exe);
    let Some((dir, _)) = exe.rsplit_once('\\') else {
        return false;
    };
    if own.iter().any(|own| !own.is_empty() && norm(own) == dir) {
        return false;
    }
    program_files.iter().any(|pf| {
        let pf = norm(pf);
        !pf.is_empty() && dir.starts_with(&format!("{pf}\\"))
    })
}

/// The taskkill filters that keep the processes `pids` running.
pub fn spare_filter(pids: &[u32]) -> String {
    pids.iter().map(|pid| format!(" /FI \"PID ne {pid}\"")).collect()
}

/// `reg add` of the file class `.ext` and the link class `ext` that open
/// `exe`.
pub fn add_app_classes(ext: &str, exe: &str) -> String {
    let file_class = format!("HKEY_CLASSES_ROOT\\.{ext}");
    let link_class = format!("HKEY_CLASSES_ROOT\\{ext}");
    let key = |class: &str, sub: &str| quoted(&format!("{class}{sub}"));
    let (file, icon, file_shell, file_open, file_command) = (
        key(&file_class, ""),
        key(&file_class, "\\DefaultIcon"),
        key(&file_class, "\\shell"),
        key(&file_class, "\\shell\\open"),
        key(&file_class, "\\shell\\open\\command"),
    );
    let (link, link_shell, link_open, link_command) = (
        key(&link_class, ""),
        key(&link_class, "\\shell"),
        key(&link_class, "\\shell\\open"),
        key(&link_class, "\\shell\\open\\command"),
    );
    let exe = nested(exe);
    format!(
        "
reg add {file} /f
reg add {icon} /f
reg add {icon} /f /ve /t REG_SZ  /d \"\\\"{exe}\\\",0\"
reg add {file_shell} /f
reg add {file_open} /f
reg add {file_command} /f
reg add {file_command} /f /ve /t REG_SZ /d \"\\\"{exe}\\\" --play \\\"%%1\\\"\"
reg add {link} /f
reg add {link} /f /v \"URL Protocol\" /t REG_SZ /d \"\"
reg add {link_shell} /f
reg add {link_open} /f
reg add {link_command} /f
reg add {link_command} /f /ve /t REG_SZ /d \"\\\"{exe}\\\" \\\"%%1\\\"\"
"
    )
}

/// Set while an exe install is complete: only then its service writes a
/// missing entry under Apps and the shortcuts again (app_entry.rs). An MSI
/// never sets it, Windows Installer looks after its own.
pub const EXE_INSTALL_VALUE: &str = "EXEINSTALL";

/// The last word of an install that worked: [`EXE_INSTALL_VALUE`]. Also of
/// an update, for an install from before there was a mark.
pub fn mark_exe_install(ext: &str) -> String {
    format!("if not defined {NOT_REPLACED} {}", add_install_option(ext, EXE_INSTALL_VALUE, "1"))
}

/// The first line of every removal, also of the one before an install over
/// it: from here on nothing brings the entry back, even when the rest of the
/// script never runs.
pub fn unmark_exe_install(ext: &str) -> String {
    format!(
        "reg delete {} /f /v {EXE_INSTALL_VALUE} >nul 2>&1",
        quoted(&format!("HKEY_CLASSES_ROOT\\.{ext}"))
    )
}

/// Stores the install option `option` = `value` in the file class `.ext`.
pub fn add_install_option(ext: &str, option: &str, value: &str) -> String {
    format!(
        "reg add {} /f /v {option} /t REG_SZ /d \"{value}\"",
        quoted(&format!("HKEY_CLASSES_ROOT\\.{ext}"))
    )
}

#[path = "firewall_rules_option.rs"]
mod firewall_rules_option;
#[cfg(windows)]
pub(crate) use firewall_rules_option::firewall_rules_override;
pub(crate) use firewall_rules_option::FIREWALL_RULES_VALUE;

/// Keeps the choice about the firewall rules beside the program when the
/// registry doesn't take it, and a "no" always: that one is the person's own,
/// and nothing may turn it into a "yes" when the registry loses it. It holds
/// "0" or "1" and counts before the registry.
pub const FIREWALL_CHOICE_FILE: &str = "firewall-rules.txt";

/// The choice in the text of [`FIREWALL_CHOICE_FILE`] or in the registry.
/// None when it says neither: unknown stays unknown.
pub fn read_firewall_choice(text: &str) -> Option<bool> {
    match text.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// The command that saves the firewall choice.
fn save_firewall_choice(app_name: &str, enabled: bool) -> String {
    let key = quoted(&version_key(app_name));
    let value = u8::from(enabled);
    format!("reg add {key} /f /reg:64 /v {FIREWALL_RULES_VALUE} /t REG_SZ /d {value}")
}

/// An update's step for an install from before the choice was saved: it has
/// the rules, so the choice is saved as on, as the MSI does. Empty when there
/// is a choice.
pub fn save_missing_firewall_choice(app_name: &str, saved: Option<bool>) -> String {
    match saved {
        Some(_) => String::new(),
        None => format!(
            "if not defined {NOT_REPLACED} {}",
            save_firewall_choice(app_name, true)
        ),
    }
}

pub fn install_firewall_rules(
    app_name: &str,
    exe: &str,
    enabled: bool,
    previous: Option<bool>,
    previous_exe: Option<&str>,
) -> String {
    let rule = quoted(&format!("{app_name} Service"));
    let save = |enabled| save_firewall_choice(app_name, enabled);
    let mut commands = String::new();
    if let Some(previous) = previous {
        // The uninstaller deleted the key before the replacement was tried.
        commands.push_str(&format!("if defined {NOT_REPLACED} {}\n", save(previous)));
    }
    let file = quoted(&match exe.rsplit_once('\\') {
        Some((folder, _)) => format!("{folder}\\{FIREWALL_CHOICE_FILE}"),
        None => FIREWALL_CHOICE_FILE.to_owned(),
    });
    commands.push_str(&format!("if not defined {NOT_REPLACED} if exist {file} del /f /q {file}\n"));
    commands.push_str(&if enabled {
        format!("if not defined {NOT_REPLACED} ({} || >{file} echo 1)", save(true))
    } else {
        format!("if not defined {NOT_REPLACED} ({} & >{file} echo 0)", save(false))
    });
    if let Some(previous_exe) = previous_exe {
        let remove = remove_firewall_rules(app_name, previous_exe);
        if !remove.is_empty() {
            commands.push_str(&format!("\nif not defined {NOT_REPLACED} (\n{remove}\n)"));
        }
    }
    if enabled {
        for direction in ["out", "in"] {
            commands.push_str(&format!(
                "\nif not defined {NOT_REPLACED} netsh advfirewall firewall add rule name={rule} dir={direction} action=allow program={exe} enable=yes",
                exe = quoted(exe),
            ));
        }
    }
    commands
}

pub fn remove_firewall_rules(app_name: &str, exe: &str) -> String {
    if !safe_in_script(exe) {
        return String::new();
    }
    let exe = quoted(exe);
    [format!("{app_name} Service"), "neodesk Service".to_owned()]
        .map(|rule| {
            let rule = quoted(&rule);
            format!(
                "netsh advfirewall firewall show rule name={rule} | find {rule} >nul\nif not errorlevel 1 netsh advfirewall firewall delete rule name={rule} program={exe}"
            )
        })
        .join("\n")
}

pub fn delete_app_classes(ext: &str) -> String {
    format!(
        "reg delete {} /f\nreg delete {} /f",
        quoted(&format!("HKEY_CLASSES_ROOT\\.{ext}")),
        quoted(&format!("HKEY_CLASSES_ROOT\\{ext}"))
    )
}

/// The install-time file of the Companion (onboard/install_file.rs), which a
/// renamed app's install carries over to its new folder.
pub const INSTALL_FILE_NAME: &str = "neodesk-install.txt";

/// Copies the Companion's install-time file from the old folder `old_path`
/// to `new_path`, unless the new folder has one or both are the same.
pub fn carry_install_file(old_path: &str, new_path: &str) -> String {
    let old_path = old_path.trim_end_matches('\\');
    let new_path = new_path.trim_end_matches('\\');
    if old_path.eq_ignore_ascii_case(new_path) {
        return String::new();
    }
    let from = quoted(&format!("{old_path}\\{INSTALL_FILE_NAME}"));
    let to = quoted(&format!("{new_path}\\{INSTALL_FILE_NAME}"));
    format!("if exist {from} if not exist {to} copy /Y {from} {to}")
}

/// Removes the exe install of the app under its name before the rename,
/// `old_name` in `old_path`, when the app installs as `new_name` in
/// `new_path`: its service, its processes, the uninstall entry, the file
/// and link classes, the install state, the shortcuts and the folder. The
/// Companion's install-time file goes to the new folder first, unless the
/// new folder has one. Runs after the new folder exists and before the new
/// program is copied, so an old folder that is the new one stays.
pub fn remove_renamed_install(
    old_name: &str,
    old_path: &str,
    new_path: &str,
    exe_name: &str,
    filter: &str,
) -> String {
    let old_path = old_path.trim_end_matches('\\');
    let new_path = new_path.trim_end_matches('\\');
    let same_folder = old_path.eq_ignore_ascii_case(new_path);
    let carry_file = carry_install_file(old_path, new_path);
    let remove_folder = if same_folder {
        String::new()
    } else {
        format!("if exist {path} rd /s /q {path}", path = quoted(old_path))
    };
    let uninstall_key = format!(
        "HKEY_LOCAL_MACHINE\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{old_name}"
    );
    let start_menu =
        format!("%ProgramData%\\Microsoft\\Windows\\Start Menu\\Programs\\{old_name}");
    let desktop = format!("%PUBLIC%\\Desktop\\{old_name}.lnk");
    let startup = format!(
        "%PROGRAMDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\{old_name} Tray.lnk"
    );
    format!(
        "
{stop_service}
{delete_service}
{kill_processes}
{carry_file}
netsh advfirewall firewall delete rule name={firewall}
{delete_app_classes}
reg delete {uninstall_key} /f
reg delete {uninstall_key_wow} /f
reg delete {software_key} /f
{remove_folder}
if exist {start_menu} rd /s /q {start_menu}
if exist {desktop} del /f /q {desktop}
if exist {startup} del /f /q {startup}
",
        stop_service = stop_service(old_name),
        delete_service = delete_service(old_name),
        kill_processes = kill_processes(exe_name, filter),
        firewall = quoted(&format!("{old_name} Service")),
        delete_app_classes = delete_app_classes(&old_name.to_lowercase()),
        uninstall_key_wow = quoted(&uninstall_key.replace("Microsoft", "Wow6432Node\\Microsoft")),
        uninstall_key = quoted(&uninstall_key),
        software_key = quoted(&format!("HKEY_LOCAL_MACHINE\\Software\\{old_name}")),
        start_menu = quoted(&start_menu),
        desktop = quoted(&desktop),
        startup = quoted(&startup),
    )
}

/// The marker font's file name in the Fonts folder. The console's support
/// page measures the font by its family name to tell that NeoDesk is
/// installed (res/marker-font).
pub const MARKER_FONT_FILE: &str = "NeoDeskMarker.ttf";
/// The font's registry value: its full name and the format.
pub const MARKER_FONT_VALUE: &str = "NeoDesk Marker Regular (TrueType)";
const FONTS_KEY: &str = "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Fonts";

/// Copies the marker font from `staged` into the Fonts folder and registers
/// it. Any of these lines may fail (a font file in use) without stopping the
/// install: none of them ends the script.
pub fn add_marker_font(staged: &str) -> String {
    let installed = format!("%WINDIR%\\Fonts\\{MARKER_FONT_FILE}");
    format!(
        "
if exist \"{staged}\" copy /Y \"{staged}\" \"{installed}\" >nul 2>&1
if exist \"{installed}\" reg add {key} /f /v {value} /t REG_SZ /d {file} >nul 2>&1
",
        key = quoted(FONTS_KEY),
        value = quoted(MARKER_FONT_VALUE),
        file = quoted(MARKER_FONT_FILE),
    )
}

/// Unregisters the marker font and deletes its file. A font in use stays
/// until the next uninstall or a reinstall overwrites it.
pub fn remove_marker_font() -> String {
    let installed = format!("%WINDIR%\\Fonts\\{MARKER_FONT_FILE}");
    format!(
        "
reg delete {key} /f /v {value} >nul 2>&1
if exist \"{installed}\" del /f /q \"{installed}\" >nul 2>&1
",
        key = quoted(FONTS_KEY),
        value = quoted(MARKER_FONT_VALUE),
    )
}

/// The key under HKEY_LOCAL_MACHINE that holds the installed app's version
/// in its value [`VERSION_VALUE`], one place for every install: the exe
/// installer, the MSI, an update and NeoDesk Headless
/// (neodeskapp/neodesk#1018). The exe installer and an update write it,
/// the service writes it again at each start (it is the only writer of an
/// MSI or a Headless install), and an uninstall removes it.
pub fn version_subkey(app_name: &str) -> String {
    format!("SOFTWARE\\NeoDesk\\{app_name}")
}

/// The value of [`version_subkey`] with the version, as the app reports it
/// to its server (`1.6.1`, `1.6.1-rc.2`).
pub const VERSION_VALUE: &str = "Version";

fn version_key(app_name: &str) -> String {
    format!("HKEY_LOCAL_MACHINE\\{}", version_subkey(app_name))
}

/// Whether `version` may go into the elevated script: three numbers
/// with dots, then at most a pre-release suffix of letters, digits, dots
/// and hyphens (`1.6.1`, `1.6.1-rc.2`). Nothing cmd.exe reads as a
/// variable, quote or operator.
pub fn valid_version(version: &str) -> bool {
    let (core, suffix) = match version.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (version, None),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    numbers.len() == 3
        && numbers.iter().all(|n| !n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()))
        && suffix.map_or(true, |s| {
            !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        })
}

/// Writes the installed app's version, in the 64-bit view of the registry
/// whatever process runs the script. Nothing for a version that isn't
/// [`valid_version`]: the service writes it through the registry API at its
/// start.
pub fn write_version(app_name: &str, version: &str) -> String {
    if !valid_version(version) {
        return String::new();
    }
    format!(
        "reg add {} /f /reg:64 /v {VERSION_VALUE} /t REG_SZ /d {}",
        quoted(&version_key(app_name)),
        quoted(version)
    )
}

/// The variable the script sets when a step failed: the program wasn't
/// replaced, or the service couldn't be created or started.
const NOT_REPLACED: &str = "ND_PROGRAM_NOT_REPLACED";

/// Set when the registry refused the version and no service will write it.
/// Its own variable: the program is there, so the steps after it still run.
const VERSION_REFUSED: &str = "ND_VERSION_REFUSED";

/// Whether a copy of the program's folder that left `name` behind leaves a
/// program that can't run: its libraries, other programs and the
/// runtime's data (`flutter_windows.dll`, `data\app.so`,
/// `data\icudtl.dat`). The privacy mode's broker, `broker_exe`, is no file
/// of the package: the install copies it from Windows.
pub fn is_program_file(name: &str, broker_exe: &str) -> bool {
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name);
    if file.eq_ignore_ascii_case(broker_exe) {
        return false;
    }
    let extension = file.rsplit_once('.').map_or("", |(_, extension)| extension);
    ["dll", "exe", "so", "dat"].iter().any(|e| extension.eq_ignore_ascii_case(e))
}

/// Compares `files`, paths below the new program's folder `new_dir`, with
/// the installed ones in `installed_dir`. XCOPY goes on past a file it
/// can't replace and says nothing in its exit status, so one that differs
/// sets the script's failure flag ([`replaced_check`]).
pub fn compare_program_files(files: &[String], new_dir: &str, installed_dir: &str) -> String {
    let below = |dir: &str, file: &str| quoted(&format!("{}\\{file}", dir.trim_end_matches('\\')));
    files
        .iter()
        .map(|file| {
            format!(
                "fc /b {} {} >nul 2>&1 || set \"{NOT_REPLACED}=1\"",
                below(new_dir, file),
                below(installed_dir, file)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// [`write_version`] for an install or an update: only when the installed
/// program `installed_exe` is now the same file as the new one `new_exe`,
/// and `compare_files` ([`compare_program_files`]) finds the files next to
/// it replaced too, so a copy that failed never names a version the
/// computer doesn't run; [`replaced_check`] ends the script with a failure
/// then. A registry that refuses the write fails nothing: the app is
/// installed, and its service writes the version later
/// (note_installed_version in platform/windows.rs). Without a service that
/// will run (`service_follows` false) nobody would, so then it fails.
pub fn write_version_if_replaced(
    app_name: &str,
    version: &str,
    new_exe: &str,
    installed_exe: &str,
    compare_files: &str,
    service_follows: bool,
) -> String {
    // The files are always compared, so a copy that failed fails the
    // script whatever the version looks like; only the registry write
    // depends on the version's form ([`valid_version`])
    let mut compare = format!(
        "set \"{NOT_REPLACED}=\" & fc /b {} {} >nul 2>&1 || set \"{NOT_REPLACED}=1\"",
        quoted(new_exe),
        quoted(installed_exe)
    );
    if !compare_files.is_empty() {
        compare.push('\n');
        compare.push_str(compare_files);
    }
    let write = write_version(app_name, version);
    if write.is_empty() {
        return compare;
    }
    if service_follows {
        format!("{compare}\nif not defined {NOT_REPLACED} {write}")
    } else {
        format!("{compare}\nset \"{VERSION_REFUSED}=\"\nif not defined {NOT_REPLACED} ({write} || set \"{VERSION_REFUSED}=1\")")
    }
}

/// The portable launcher that waits for this install, which the commands
/// that end the app's processes spare: `said` is the process ID the
/// launcher passed down, `parent` the process that started this one. It
/// counts only when the two agree and the launcher isn't a program in the
/// app's folders `own`, which the install must end to replace it (#1018).
pub fn launcher_to_spare(
    said: Option<&str>,
    parent: Option<u32>,
    exe_of: impl FnOnce(u32) -> Option<String>,
    own: &[&str],
) -> Option<u32> {
    let pid: u32 = said?.trim().parse().ok().filter(|pid| *pid != 0)?;
    if parent != Some(pid) {
        return None;
    }
    let exe = exe_of(pid)?;
    let norm = |path: &str| path.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let exe = norm(&exe);
    let (dir, _) = exe.rsplit_once('\\')?;
    if own.iter().any(|own| !own.is_empty() && norm(own) == dir) {
        return None;
    }
    Some(pid)
}

/// The exit code of a script whose administrator didn't allow the server.
pub const SERVER_DECLINED: u32 = 0x5253_0011;

/// The first step of an install that would allow the server in the install-time
/// `file`: this version's program `exe` asks the administrator about it
/// (onboard::ask_about_server). Without a yes the script ends here, before it
/// changes anything.
pub fn ask_about_server(exe: &str, file: &str) -> String {
    format!(
        "{} --ask-about-server {}\nif not \"%ERRORLEVEL%\"==\"0\" exit /b {SERVER_DECLINED}\n",
        quoted(exe),
        quoted(file)
    )
}

/// The milliseconds an elevated command is waited for: `limit`, or
/// INFINITE without one. A limit never turns into INFINITE.
pub fn wait_millis(limit: Option<std::time::Duration>) -> u32 {
    match limit {
        None => u32::MAX,
        Some(limit) => limit.as_millis().min(u128::from(u32::MAX - 1)) as u32,
    }
}

/// Whether `--elevate` or `--run-as-system` (`elevate`) relaunches the
/// portable app elevated or as SYSTEM: only for an app not `installed`,
/// and never for a silent install (`command` is the app's first argument),
/// whose script elevates itself and whose caller waits for its status;
/// the relaunch would end with 0 at once and drop the install (#1018).
pub fn takes_portable_elevation(installed: bool, elevate: bool, command: Option<&str>) -> bool {
    !installed && elevate && command != Some("--silent-install")
}

/// The exit status of `--silent-install`, which roll-out tools read: 0
/// only when installing is allowed and the install succeeded (#1018).
pub fn silent_install_status(allowed: bool, installed: bool) -> i32 {
    if allowed && installed {
        0
    } else {
        1
    }
}

/// The script's last line: it fails when the program wasn't replaced, after
/// every other step (the service started again) ran.
pub fn replaced_check() -> String {
    format!(
        "if defined {VERSION_REFUSED} set \"{NOT_REPLACED}=1\"
if defined {NOT_REPLACED} if not \"%{SERVICE_ERROR}%\"==\"0\" set /a \"{SERVICE_ERROR}+={BY_SCRIPT_FAILED}\" >nul
if defined {NOT_REPLACED} if not \"%{SERVICE_ERROR}%\"==\"0\" exit /b %{SERVICE_ERROR}%
if defined {NOT_REPLACED} exit /b 1"
    )
}

/// Whether `value` can stand inside the elevated script's quotes: nothing
/// cmd.exe expands there (`%`) or reads as a quote, operator or line end.
pub fn safe_in_script(value: &str) -> bool {
    !value.contains(['\0', '"', '%', '\r', '\n', '|', '<', '>'])
}

/// The parts of the exe installer's script (platform/windows.rs
/// install_me), each as the script has it. `write_version` comes after the
/// program's copy and runs only when the installed program is the new one.
pub struct InstallSteps<'a> {
    pub uninstall_str: &'a str,
    pub path: &'a str,
    pub remove_renamed: &'a str,
    pub copy_exe: &'a str,
    pub extra_files: &'a str,
    pub subkey: &'a str,
    pub display_icon: &'a str,
    pub app_name: &'a str,
    pub version: &'a str,
    pub build_date: &'a str,
    pub version_major: &'a str,
    pub version_minor: &'a str,
    pub version_build: &'a str,
    pub nested_exe: &'a str,
    pub size: u64,
    pub write_version: &'a str,
    pub mk_shortcut_commands: &'a str,
    pub uninstall_shortcut_commands: &'a str,
    pub tray_shortcuts: &'a str,
    pub shortcuts: &'a str,
    pub tmp_path: &'a str,
    pub dels: &'a str,
    pub marker_font: &'a str,
    pub import_config: &'a str,
    pub after_install: &'a str,
    pub install_remote_printer: &'a str,
    pub sleep: &'a str,
}

/// The exe installer's script. The printer is set up before `after_install`
/// starts the service, which would open the one of the version before.
pub fn install_script(s: &InstallSteps) -> String {
    format!(
        "
{uninstall_str}
chcp 65001
md \"{path}\"
{remove_renamed}
{copy_exe}
{extra_files}
reg add {subkey} /f
reg add {subkey} /f /v DisplayIcon /t REG_SZ /d \"{display_icon}\"
reg add {subkey} /f /v DisplayName /t REG_SZ /d \"{app_name}\"
reg add {subkey} /f /v DisplayVersion /t REG_SZ /d \"{version}\"
reg add {subkey} /f /v Version /t REG_SZ /d \"{version}\"
reg add {subkey} /f /v BuildDate /t REG_SZ /d \"{build_date}\"
reg add {subkey} /f /v InstallLocation /t REG_SZ /d \"{path}\"
reg add {subkey} /f /v Publisher /t REG_SZ /d \"{app_name}\"
reg add {subkey} /f /v VersionMajor /t REG_DWORD /d {version_major}
reg add {subkey} /f /v VersionMinor /t REG_DWORD /d {version_minor}
reg add {subkey} /f /v VersionBuild /t REG_DWORD /d {version_build}
reg add {subkey} /f /v UninstallString /t REG_SZ /d \"\\\"{nested_exe}\\\" --uninstall\"
reg add {subkey} /f /v EstimatedSize /t REG_DWORD /d {size}
reg add {subkey} /f /v WindowsInstaller /t REG_DWORD /d 0
{write_version}
{mk_shortcut_commands}
{uninstall_shortcut_commands}
{tray_shortcuts}
{shortcuts}
copy /Y \"{tmp_path}\\Uninstall {app_name}.lnk\" \"{path}\\\"
{dels}
{marker_font}
{import_config}
{install_remote_printer}
{after_install}
{mark_exe_install}
{sleep}
{replaced_check}
    ",
        uninstall_str = s.uninstall_str,
        path = s.path,
        remove_renamed = s.remove_renamed,
        copy_exe = s.copy_exe,
        extra_files = s.extra_files,
        subkey = s.subkey,
        display_icon = s.display_icon,
        app_name = s.app_name,
        version = s.version,
        build_date = s.build_date,
        version_major = s.version_major,
        version_minor = s.version_minor,
        version_build = s.version_build,
        nested_exe = s.nested_exe,
        size = s.size,
        write_version = s.write_version,
        mk_shortcut_commands = s.mk_shortcut_commands,
        uninstall_shortcut_commands = s.uninstall_shortcut_commands,
        tray_shortcuts = s.tray_shortcuts,
        shortcuts = s.shortcuts,
        tmp_path = s.tmp_path,
        dels = s.dels,
        marker_font = s.marker_font,
        import_config = s.import_config,
        after_install = s.after_install,
        mark_exe_install = mark_exe_install(&s.app_name.to_lowercase()),
        install_remote_printer = s.install_remote_printer,
        sleep = s.sleep,
        replaced_check = replaced_check(),
    )
}

/// The parts of the update's script, in the order it runs them: the
/// version is written after the program was copied and renamed.
pub struct UpdateSteps<'a> {
    pub stop_service: &'a str,
    pub kill_processes: &'a str,
    pub reg_cmd: &'a str,
    pub copy_exe: &'a str,
    pub rename_exe: &'a str,
    pub write_version: &'a str,
    pub firewall_choice: &'a str,
    pub install_file: &'a str,
    pub remove_meta_toml: &'a str,
    pub marker_font: &'a str,
    pub restore_service: &'a str,
    pub mark_exe_install: &'a str,
    pub uninstall_printer: &'a str,
    pub install_printer: &'a str,
    pub sleep: &'a str,
}

/// The update's script (platform/windows.rs update_me).
pub fn update_script(s: &UpdateSteps) -> String {
    format!(
        "
chcp 65001
{}
{}
{}
{}
{}
{}
{}
{}
{}
{}
{}
{}
{}
{}
{}
{}
    ",
        s.stop_service,
        s.kill_processes,
        s.reg_cmd,
        s.copy_exe,
        s.rename_exe,
        s.write_version,
        s.firewall_choice,
        s.install_file,
        s.remove_meta_toml,
        s.marker_font,
        s.restore_service,
        s.mark_exe_install,
        s.uninstall_printer,
        s.install_printer,
        s.sleep,
        replaced_check(),
    )
}

/// Removes the printer driver and adapter that versions up to 1.6.1 brought
/// along: an update copies its files over the old ones and removes none.
/// `path` is the install folder.
pub fn remove_printer_files(path: &str) -> String {
    let adapter = quoted(&format!("{path}\\printer_driver_adapter.dll"));
    let driver = quoted(&format!("{path}\\drivers\\RustDeskPrinterDriver"));
    let drivers = quoted(&format!("{path}\\drivers"));
    // The last one goes only when nothing else is in it
    format!(
        "if exist {adapter} del /f /q {adapter}\n\
         if exist {driver} rd /s /q {driver}\n\
         if exist {drivers} rd {drivers} >nul 2>&1"
    )
}

/// Removes the installed app's version, quietly when there is none.
/// `for_reinstall` keeps the choice about the firewall rules, which is
/// beside it: an install that breaks off after this line must not lose it.
pub fn remove_version(app_name: &str, for_reinstall: bool) -> String {
    let value = if for_reinstall { format!(" /v {VERSION_VALUE}") } else { String::new() };
    format!("reg delete {} /f /reg:64{value} >nul 2>&1", quoted(&version_key(app_name)))
}

/// Whether the service writes the version at its start: the value it found
/// (None for no key or no value) is another one.
pub fn version_needs_writing(found: Option<&str>, version: &str) -> bool {
    !version.is_empty() && found != Some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_removes_only_the_printers_files() {
        assert_eq!(
            remove_printer_files(r"C:\Program Files\NeoDesk Desktop"),
            r#"if exist "C:\Program Files\NeoDesk Desktop\printer_driver_adapter.dll" del /f /q "C:\Program Files\NeoDesk Desktop\printer_driver_adapter.dll"
if exist "C:\Program Files\NeoDesk Desktop\drivers\RustDeskPrinterDriver" rd /s /q "C:\Program Files\NeoDesk Desktop\drivers\RustDeskPrinterDriver"
if exist "C:\Program Files\NeoDesk Desktop\drivers" rd "C:\Program Files\NeoDesk Desktop\drivers" >nul 2>&1"#
        );
    }

    /// #1161: XCOPY /C says nothing about a library it
    /// couldn't replace.
    #[test]
    fn a_library_that_was_not_replaced_fails_the_install() {
        let broker = "RuntimeBroker_neodesk.exe";
        for name in ["flutter_windows.dll", "librustdesk.DLL", r"data\app.so", r"data\icudtl.dat", "rustdesk.exe"] {
            assert!(is_program_file(name, broker), "{name}");
        }
        for name in [broker, "runtimebroker_NEODESK.exe", r"data\flutter_assets\icon.svg", "meta.toml", "dll"] {
            assert!(!is_program_file(name, broker), "{name}");
        }
        let files = ["flutter_windows.dll".to_owned(), r"data\app.so".to_owned()];
        let compare = compare_program_files(&files, r"C:\Temp\nd\", r"C:\Program Files\NeoDesk Desktop");
        assert_eq!(
            compare,
            "fc /b \"C:\\Temp\\nd\\flutter_windows.dll\" \"C:\\Program Files\\NeoDesk Desktop\\flutter_windows.dll\" >nul 2>&1 || set \"ND_PROGRAM_NOT_REPLACED=1\"\n\
             fc /b \"C:\\Temp\\nd\\data\\app.so\" \"C:\\Program Files\\NeoDesk Desktop\\data\\app.so\" >nul 2>&1 || set \"ND_PROGRAM_NOT_REPLACED=1\""
        );
        // After the program's own compare, which clears the flag, and before
        // the version is written
        let write = write_version_if_replaced("NeoDesk Desktop", "1.6.1", "new.exe", "old.exe", &compare, true);
        let at = |part: &str| write.find(part).unwrap_or_else(|| panic!("{part} missing in {write}"));
        assert!(at("set \"ND_PROGRAM_NOT_REPLACED=\"") < at("flutter_windows.dll"));
        assert!(at("app.so") < at("if not defined ND_PROGRAM_NOT_REPLACED reg add"));
    }

    #[test]
    fn a_failed_reinstall_restores_the_saved_choice() {
        let exe = exe_of("NeoDesk Companion");
        let commands = install_firewall_rules("NeoDesk Companion", &exe, true, Some(false), None);
        let (restore, next) = commands.split_once('\n').unwrap();
        assert!(restore.starts_with("if defined ND_PROGRAM_NOT_REPLACED reg add"));
        assert!(restore.ends_with("/d 0"));
        assert!(next.starts_with("if not defined ND_PROGRAM_NOT_REPLACED"));
        assert_eq!(next.matches("firewall add rule").count(), 2);
    }

    #[test]
    fn reinstall_changes_firewall_rules_only_after_replacement() {
        let app = "NeoDesk Desktop";
        let old_exe = exe_of(app);
        let new_exe = r"D:\NeoDesk Desktop\neodesk.exe";
        let commands = install_firewall_rules(app, new_exe, false, Some(true), Some(&old_exe));
        let cleanup = remove_firewall_rules(app, &old_exe);
        let guarded_cleanup = format!("if not defined {NOT_REPLACED} (\n{cleanup}\n)");
        assert!(commands.contains(&guarded_cleanup), "{commands}");
        assert!(commands.contains(&format!("if defined {NOT_REPLACED} reg add")));
        assert!(commands.contains("/v FIREWALLRULES /t REG_SZ /d 1"));
        assert!(!commands.contains("firewall add rule"));

        let commands = install_firewall_rules(app, new_exe, true, Some(false), Some(&old_exe));
        let at = |part: &str| commands.find(part).unwrap_or_else(|| panic!("{part} missing"));
        let add = format!("firewall add rule name=\"{app} Service\" dir=out action=allow program=\"{new_exe}\"");
        assert!(at(&guarded_cleanup) < at(&add));
    }

    #[test]
    fn the_install_script_saves_an_opt_out_and_adds_no_firewall_rule() {
        let exe = exe_of("NeoDesk Companion");
        let skipped = install_firewall_rules("NeoDesk Companion", &exe, false, None, None);
        assert!(skipped.contains(r#""HKEY_LOCAL_MACHINE\SOFTWARE\NeoDesk\NeoDesk Companion" /f /reg:64 /v FIREWALLRULES /t REG_SZ /d 0"#));
        assert!(!skipped.contains("firewall add rule"));
        let enabled = install_firewall_rules("NeoDesk Companion", &exe, true, None, None);
        assert_eq!(enabled.matches("firewall add rule").count(), 2);
        assert!(enabled.contains("/v FIREWALLRULES /t REG_SZ /d 1"));
    }

    #[test]
    fn an_update_keeps_a_saved_firewall_choice() {
        for saved in [true, false] {
            assert_eq!(save_missing_firewall_choice("NeoDesk Desktop", Some(saved)), "");
        }
    }

    #[test]
    fn uninstall_filters_both_firewall_rule_names_by_program() {
        let exe = exe_of("NeoDesk Companion");
        let commands = remove_firewall_rules("NeoDesk Companion", &exe);
        let deletes: Vec<_> = commands.lines().filter(|line| line.contains("delete rule")).collect();
        assert_eq!(deletes.len(), 2);
        assert!(deletes[0].ends_with(&format!(r#"name="NeoDesk Companion Service" program="{exe}""#)));
        assert!(deletes[1].ends_with(&format!(r#"name="neodesk Service" program="{exe}""#)));
    }

    /// neodeskapp/neodesk#1018: one fixed key per app, written and removed
    /// in the 64-bit view, which the Wazuh agent's configuration check reads.
    #[test]
    fn the_version_goes_to_one_key_per_app() {
        assert_eq!(version_subkey("NeoDesk Desktop"), "SOFTWARE\\NeoDesk\\NeoDesk Desktop");
        assert_eq!(
            write_version("NeoDesk Companion", "1.0.1"),
            "reg add \"HKEY_LOCAL_MACHINE\\SOFTWARE\\NeoDesk\\NeoDesk Companion\" /f /reg:64 /v Version /t REG_SZ /d \"1.0.1\""
        );
        assert_eq!(
            remove_version("NeoDesk Headless", false),
            "reg delete \"HKEY_LOCAL_MACHINE\\SOFTWARE\\NeoDesk\\NeoDesk Headless\" /f /reg:64 >nul 2>&1"
        );
        assert!(version_needs_writing(None, "1.6.1"));
        assert!(version_needs_writing(Some("1.6.0"), "1.6.1"));
        assert!(!version_needs_writing(Some("1.6.1"), "1.6.1"));
        assert!(!version_needs_writing(None, ""), "a build that doesn't know its version");
    }

    /// Only a plain version goes into the elevated script: cmd.exe would
    /// expand %TEMP% or run what follows a `&` (#1018).
    #[test]
    fn only_a_plain_version_goes_into_the_script() {
        for good in ["1.6.1", "1.6.1-rc.2", "10.0.0-dev.352", "1.0.0-beta-2"] {
            assert!(valid_version(good), "{good}");
            assert!(!write_version("NeoDesk Desktop", good).is_empty(), "{good}");
        }
        for bad in ["", "1.6", "1.6.1.2", "1.6.x", "1.6.1-", "1.6.1-%TEMP%", "1.6.1-rc&calc", "1.6.1\"1", "1.6.1 ", "%TEMP%", "1.6.1-rc^2", "1.6.1-ü"] {
            assert!(!valid_version(bad), "{bad}");
            assert_eq!(write_version("NeoDesk Desktop", bad), "", "{bad}");
            assert!(!write_version_if_replaced("NeoDesk Desktop", bad, "a.exe", "b.exe", "", true).contains("reg add"), "{bad}");
        }
    }

    /// An update writes the version after the copy and the rename, and only
    /// when the installed program is the new one: a failed copy leaves the
    /// old version in place (#1018).
    #[test]
    fn an_update_names_its_version_only_once_the_program_is_replaced() {
        let write = write_version_if_replaced(
            "NeoDesk Desktop",
            "1.6.1",
            r"C:\Users\me\AppData\Local\Temp\nd-update\neodesk.exe",
            r"C:\Program Files\NeoDesk Desktop\neodesk.exe",
            "",
            true,
        );
        assert!(write.starts_with("set \"ND_PROGRAM_NOT_REPLACED=\" & fc /b "), "{write}");
        assert!(
            write.contains(" >nul 2>&1 || set \"ND_PROGRAM_NOT_REPLACED=1\"\nif not defined ND_PROGRAM_NOT_REPLACED reg add \"HKEY_LOCAL_MACHINE\\SOFTWARE\\NeoDesk\\NeoDesk Desktop\" /f /reg:64 /v Version /t REG_SZ /d \"1.6.1\""),
            "{write}"
        );
        let script = update_script(&UpdateSteps {
            stop_service: "STOP",
            kill_processes: "KILL",
            reg_cmd: "REG",
            copy_exe: "XCOPY",
            rename_exe: "MOVE",
            write_version: &write,
            firewall_choice: &save_missing_firewall_choice("NeoDesk Desktop", None),
            install_file: "FILE",
            remove_meta_toml: "META",
            marker_font: "FONT",
            restore_service: "START",
            mark_exe_install: "MARK",
            uninstall_printer: "",
            install_printer: "",
            sleep: "",
        });
        let at = |part: &str| script.find(part).unwrap_or_else(|| panic!("{part} missing"));
        assert!(at("STOP") < at("XCOPY") && at("XCOPY") < at("MOVE"));
        assert!(at("MOVE") < at("fc /b"), "the version after the copy and the rename");
        assert!(at("fc /b") < at("START"), "before the service starts");
        assert!(at("fc /b") < at("if not defined ND_PROGRAM_NOT_REPLACED reg add \"HKEY_LOCAL_MACHINE\\SOFTWARE\\NeoDesk\\NeoDesk Desktop\" /f /reg:64 /v FIREWALLRULES /t REG_SZ /d 1\n"));
        assert!(at("START") < at("if defined ND_PROGRAM_NOT_REPLACED exit /b 1"), "the failure after the service is back");
        assert!(script.trim_end().ends_with("if defined ND_PROGRAM_NOT_REPLACED exit /b 1"));
    }

    /// The exe installer writes the version after the program's copy, only
    /// when the installed program is the new one, and fails the script
    /// otherwise: a copy that failed (the old program still locked, a
    /// failed fresh install) names no version (#1018).
    #[test]
    fn the_installer_names_its_version_only_once_the_program_is_copied() {
        let write = write_version_if_replaced("NeoDesk Desktop", "1.6.1", r"C:\Temp\nd\neodesk.exe", r"C:\Program Files\NeoDesk Desktop\neodesk.exe", "", true);
        assert!(write.starts_with("set \"ND_PROGRAM_NOT_REPLACED=\" & fc /b "), "{write}");
        assert!(write.contains("|| set \"ND_PROGRAM_NOT_REPLACED=1\""), "{write}");
        let script = install_script(&InstallSteps {
            uninstall_str: "UNINSTALL-OLD",
            path: r"C:\Program Files\NeoDesk Desktop",
            remove_renamed: "",
            copy_exe: "XCOPY-PROGRAM",
            extra_files: "",
            subkey: "\"HKLM\\X\"",
            display_icon: "icon",
            app_name: "NeoDesk Desktop",
            version: "1.6.1",
            build_date: "2026-12-12 10:00",
            version_major: "1",
            version_minor: "6",
            version_build: "1",
            nested_exe: "neodesk.exe",
            size: 1,
            write_version: &write,
            mk_shortcut_commands: "",
            uninstall_shortcut_commands: "",
            tray_shortcuts: "",
            shortcuts: "",
            tmp_path: "%RUSTDESK_OUTPUT_DIR%",
            dels: "",
            marker_font: "",
            import_config: "",
            after_install: "AFTER-INSTALL",
            install_remote_printer: "SET-UP-PRINTER",
            sleep: "",
        });
        let at = |part: &str| script.find(part).unwrap_or_else(|| panic!("{part} missing"));
        assert!(at("UNINSTALL-OLD") < at("XCOPY-PROGRAM"));
        assert!(at("XCOPY-PROGRAM") < at("fc /b"), "the version after the copy");
        assert!(at("fc /b") < at("SET-UP-PRINTER"));
        assert!(at("SET-UP-PRINTER") < at("AFTER-INSTALL"), "the service opens the new printer");
        // The entry may come back only once all of it is there, and not from
        // the moment something takes it away (app_entry.rs)
        let mark = r#"reg add "HKEY_CLASSES_ROOT\.neodesk desktop" /f /v EXEINSTALL /t REG_SZ /d "1""#;
        assert!(at("/v DisplayName ") < at(mark) && at("AFTER-INSTALL") < at(mark), "{script}");
        assert_eq!(unmark_exe_install("neodesk desktop"), r#"reg delete "HKEY_CLASSES_ROOT\.neodesk desktop" /f /v EXEINSTALL >nul 2>&1"#);
        assert!(script.trim_end().ends_with("if defined ND_PROGRAM_NOT_REPLACED exit /b 1"), "{script}");
    }

    /// The updater refuses a path cmd.exe would change inside the script,
    /// as the exe installer does (#1018).
    #[test]
    fn a_path_cmd_would_change_is_refused() {
        assert!(safe_in_script(r"C:\Program Files\NeoDesk Desktop\neodesk.exe"));
        assert!(safe_in_script(r"C:\Users\Müller & Söhne\AppData\Local\Temp\neodesk.exe"));
        for bad in [r"C:\Users\%USERNAME%\neodesk.exe", r"C:\100%\neodesk.exe", "C:\\a\"b", "C:\\a|b", "C:\\a>b", "C:\\a\nb"] {
            assert!(!safe_in_script(bad), "{bad}");
        }
    }

    const NAMES: &[&str] = &[
        "NeoDesk Desktop",
        "NeoDesk Companion",
        "NeoDesk Client",
        "NeoDesk Support Agent",
        "Müller & Söhne IT",
        "O'Brien (Support)!",
        "Caret^Desk",
        "远程协助",
    ];

    fn exe_of(name: &str) -> String {
        format!(r"C:\Program Files\{name}\neodesk.exe")
    }

    /// The commands cmd.exe runs for one batch file line, each as the
    /// argument list its program gets: `%%` made `%`, the line split at
    /// `&&`, `||`, `&` and `|` outside quotes, redirections dropped, carets
    /// outside quotes removed, then each command split by the C runtime's
    /// rules.
    fn commands(line: &str) -> Vec<Vec<String>> {
        let mut raw = vec![String::new()];
        let mut chars = line.chars().peekable();
        let mut in_quotes = false;
        while let Some(c) = chars.next() {
            if c == '%' {
                assert_eq!(chars.next(), Some('%'), "a single % expands in {line:?}");
                raw.last_mut().unwrap().push('%');
                continue;
            }
            if in_quotes {
                in_quotes = c != '"';
                raw.last_mut().unwrap().push(c);
                continue;
            }
            match c {
                '"' => {
                    in_quotes = true;
                    raw.last_mut().unwrap().push(c);
                }
                '^' => {
                    if let Some(next) = chars.next() {
                        raw.last_mut().unwrap().push(next);
                    }
                }
                '&' | '|' => {
                    if chars.peek() == Some(&c) {
                        chars.next();
                    }
                    raw.push(String::new());
                }
                '>' | '<' => {
                    let current = raw.last_mut().unwrap();
                    if current.ends_with(|d: char| d.is_ascii_digit()) {
                        current.pop();
                    }
                    if chars.peek() == Some(&'&') {
                        chars.next();
                    }
                    while chars.peek() == Some(&' ') {
                        chars.next();
                    }
                    while chars.peek().map_or(false, |d| !d.is_whitespace()) {
                        chars.next();
                    }
                }
                _ => raw.last_mut().unwrap().push(c),
            }
        }
        raw.iter()
            .map(|command| argv(command))
            .filter(|args| !args.is_empty())
            .collect()
    }

    /// Splits a command line like the C runtime of the program it starts.
    fn argv(command: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut current = String::new();
        let mut started = false;
        let mut in_quotes = false;
        let chars: Vec<char> = command.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                let start = i;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                }
                let count = i - start;
                if i < chars.len() && chars[i] == '"' {
                    current.push_str(&"\\".repeat(count / 2));
                    if count % 2 == 1 {
                        current.push('"');
                        i += 1;
                    }
                } else {
                    current.push_str(&"\\".repeat(count));
                }
                started = true;
                continue;
            }
            if c == '"' {
                if in_quotes && chars.get(i + 1) == Some(&'"') {
                    current.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = !in_quotes;
                started = true;
            } else if c.is_whitespace() && !in_quotes {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            } else {
                current.push(c);
                started = true;
            }
            i += 1;
        }
        if started {
            args.push(current);
        }
        args
    }

    fn script_commands(script: &str) -> Vec<Vec<String>> {
        script.lines().flat_map(commands).collect()
    }

    fn find<'a>(commands: &'a [Vec<String>], start: &[&str]) -> &'a Vec<String> {
        commands
            .iter()
            .find(|args| args.len() >= start.len() && args[..start.len()] == *start)
            .unwrap_or_else(|| panic!("no command starts with {start:?} in {commands:?}"))
    }

    fn assert_only_programs(commands: &[Vec<String>], programs: &[&str]) {
        for args in commands {
            assert!(
                programs.contains(&args[0].as_str()),
                "unexpected command {args:?}"
            );
        }
    }

    #[test]
    fn names_windows_can_use_are_accepted() {
        for name in NAMES
            .iter()
            .chain(&["RustDesk", "RustDesk-Admin1", "RustDesk_Admin"])
        {
            assert_eq!(validate_app_name(name), Ok(()), "{name}");
        }
    }

    #[test]
    fn names_that_break_the_script_or_a_file_name_are_refused() {
        let long = "a".repeat(257);
        for name in [
            "",
            " ",
            "NeoDesk ",
            " NeoDesk",
            "NeoDesk.",
            "Neo\"Desk",
            "100% Desk",
            "Neo\\Desk",
            "Neo/Desk",
            "Neo:Desk",
            "Neo*Desk",
            "Neo?Desk",
            "Neo<Desk",
            "Neo>Desk",
            "Neo|Desk",
            "Neo\nDesk",
            "Neo\rDesk",
            "Neo\tDesk",
            "Neo\0Desk",
            long.as_str(),
        ] {
            assert!(validate_app_name(name).is_err(), "{name:?} was accepted");
        }
    }

    #[test]
    fn service_commands_get_the_whole_name() {
        for name in NAMES {
            for (script, verb) in [
                (stop_service(name), "stop"),
                (delete_service(name), "delete"),
            ] {
                let commands = script_commands(&script);
                assert_eq!(
                    commands,
                    vec![vec!["sc".to_owned(), verb.to_owned(), name.to_string()]]
                );
            }
        }
    }

    /// A command as it runs: without its `if [not] defined VAR` guard.
    fn unguarded(args: &[String]) -> Vec<String> {
        match args {
            [i, d, _, rest @ ..] if i == "if" && d == "defined" => rest.to_vec(),
            [i, n, d, _, rest @ ..] if i == "if" && n == "not" && d == "defined" => rest.to_vec(),
            _ => args.to_vec(),
        }
    }

    #[test]
    fn the_service_is_created_under_the_whole_name() {
        for name in NAMES {
            let exe = exe_of(name);
            let commands: Vec<Vec<String>> = script_commands(&create_service(name, &exe)).iter().map(|c| unguarded(c)).collect();
            assert_only_programs(&commands, &["sc", "set", "find"]);
            let binpath = format!("\"{exe}\" --service");
            let display = format!("{name} Service");
            let create = find(&commands, &["sc", "create"]);
            assert_eq!(
                create[2..],
                [
                    name.to_string(),
                    "binpath=".to_owned(),
                    binpath.clone(),
                    "start=".to_owned(),
                    "auto".to_owned(),
                    "DisplayName=".to_owned(),
                    display,
                ],
                "{name}"
            );
            let config = find(&commands, &["sc", "config"]);
            assert_eq!(
                config[2..],
                [
                    name.to_string(),
                    "binpath=".to_owned(),
                    binpath,
                    "start=".to_owned(),
                    "auto".to_owned(),
                ]
            );
            for verb in ["query", "failure", "failureflag", "start"] {
                assert_eq!(find(&commands, &["sc", verb])[2], *name, "sc {verb}");
            }
        }
    }

    /// A service that can't be created, pointed at the new program or
    /// started fails the script after a good copy, at its end like a
    /// failed copy (#1018); one already running doesn't.
    #[test]
    fn a_service_that_cannot_be_set_up_fails_the_script() {
        let lines: Vec<String> = create_service("NeoDesk Desktop", r"C:\Program Files (x86)\NeoDesk Desktop\neodesk.exe")
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_owned)
            .collect();
        let line = |start: &str| lines.iter().find(|l| l.starts_with(start)).unwrap_or_else(|| panic!("{start} in {lines:?}")).clone();
        assert_eq!(line("set \"ND_SERVICE_FOUND=\""), "set \"ND_SERVICE_FOUND=\" & sc query \"NeoDesk Desktop\" >nul 2>&1 && set \"ND_SERVICE_FOUND=1\"");
        for step in ["if defined ND_SERVICE_FOUND sc config ", "if not defined ND_SERVICE_FOUND sc create "] {
            assert!(line(step).ends_with(" || set \"ND_PROGRAM_NOT_REPLACED=1\""), "{}", line(step));
            // No ( ) block: the ) of "(x86)" stands outside cmd.exe's quotes
            assert!(!line(step).contains("ND_SERVICE_FOUND ("), "{}", line(step));
        }
        let start = line("sc start ");
        assert_eq!(start, start_service_or_fail("NeoDesk Desktop"));
        assert_eq!(
            start,
            "sc start \"NeoDesk Desktop\" || sc query \"NeoDesk Desktop\" | find \"RUNNING\" >nul || set \"ND_PROGRAM_NOT_REPLACED=1\""
        );
        // In the install script the service comes before the final check
        let script = install_script(&InstallSteps {
            uninstall_str: "",
            path: r"C:\Program Files\NeoDesk Desktop",
            remove_renamed: "",
            copy_exe: "XCOPY",
            extra_files: "",
            subkey: "\"HKLM\\X\"",
            display_icon: "icon",
            app_name: "NeoDesk Desktop",
            version: "1.6.1",
            build_date: "",
            version_major: "1",
            version_minor: "6",
            version_build: "1",
            nested_exe: "neodesk.exe",
            size: 1,
            write_version: "",
            mk_shortcut_commands: "",
            uninstall_shortcut_commands: "",
            tray_shortcuts: "",
            shortcuts: "",
            tmp_path: "%RUSTDESK_OUTPUT_DIR%",
            dels: "",
            marker_font: "",
            import_config: "",
            after_install: &create_service("NeoDesk Desktop", r"C:\Program Files\NeoDesk Desktop\neodesk.exe"),
            install_remote_printer: "",
            sleep: "",
        });
        let at = |part: &str| script.find(part).unwrap_or_else(|| panic!("{part} missing"));
        assert!(at("sc start ") < at("if defined ND_PROGRAM_NOT_REPLACED exit /b 1"));
    }

    /// The program does the service step; `sc` does it when the program is an
    /// older one, which doesn't know the command, or couldn't.
    #[test]
    fn a_service_step_runs_through_sc_unless_the_new_program_did_it() {
        for name in NAMES {
            let exe = exe_of(name);
            for (step, operation, script, by_sc) in [
                (ServiceStep::Create, "create", create_service(name, &exe), 6),
                (ServiceStep::Start, "start", start_service_or_fail(name), 1),
                (ServiceStep::Remove, "remove", format!("{}\n{}", stop_service(name), delete_service(name)), 2),
            ] {
                let step = service_step(step, name, &exe, &script);
                let lines: Vec<&str> = step.lines().filter(|line| !line.is_empty()).collect();
                assert_eq!(lines[0], "set \"ND_SERVICE_BY_SCRIPT=\"");
                assert_eq!(lines[1], "if defined ND_PROGRAM_NOT_REPLACED set \"ND_SERVICE_BY_SCRIPT=1\"");
                assert!(
                    lines[2].starts_with(&format!(
                        "if not defined ND_SERVICE_BY_SCRIPT \"{exe}\" --service-control {operation} \"{name}\""
                    )),
                    "{}",
                    lines[2]
                );
                assert_eq!(lines[3], "if not defined ND_SERVICE_BY_SCRIPT set \"ND_SERVICE_ERROR=%ERRORLEVEL%\"");
                assert_eq!(lines[6], "if not \"%ND_SERVICE_ERROR%\"==\"0\" set \"ND_SERVICE_BY_SCRIPT=1\"");
                assert_eq!(lines[7..].len(), by_sc, "{lines:?}");
                assert!(lines[7..].iter().all(|line| line.starts_with("if defined ND_SERVICE_BY_SCRIPT ")), "{lines:?}");
            }
        }
    }

    #[test]
    fn the_service_reads_whose_settings_it_takes_over() {
        let path = r"C:\Users\Zoë\AppData\Roaming\NeoDesk Desktop\config\NeoDesk Desktop.toml";
        for administrator in [true, false] {
            let text = import_file_text(path, administrator);
            assert_eq!(read_import_file(&text), Some((path.to_owned(), administrator)));
            assert_eq!(read_import_file(&text.replace('\n', "\r\n")), Some((path.to_owned(), administrator)));
        }
        for text in ["", "\n", "config.toml\nadministrator\n", r"\\server\share\config.toml"] {
            assert_eq!(read_import_file(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_exit_code_says_why_the_script_did_the_service_step() {
        assert_eq!(by_script(BY_SCRIPT_DONE + 5), Some(ByScript { done: true, error: Some(5) }));
        assert_eq!(by_script(BY_SCRIPT_FAILED + 1072), Some(ByScript { done: false, error: Some(1072) }));
        assert_eq!(by_script(BY_SCRIPT_DONE + SERVICE_ERROR_UNKNOWN), Some(ByScript { done: true, error: None }));
        // Everything else a script ends with: done, not replaced, a reason of
        // the handoff (0x5253_0005), a crash
        for other in [0, 1, 0x5253_0005, 0x5253_000C, 0xC000_0005] {
            assert_eq!(by_script(other), None, "{other:#x}");
        }
        // cmd.exe calculates with signed 32-bit numbers
        assert!(BY_SCRIPT_FAILED + SERVICE_ERROR_UNKNOWN < i32::MAX as u32);
    }

    #[test]
    fn the_settings_import_runs_under_the_whole_name() {
        for name in NAMES {
            let exe = exe_of(name);
            let config = format!(r"C:\Users\Zoë\AppData\Roaming\{name}\config\{name}.toml");
            let commands = script_commands(&import_config_service(name, &exe, &config, false));
            assert_only_programs(&commands, &["sc"]);
            let create = find(&commands, &["sc", "create"]);
            assert_eq!(create[2], *name);
            assert_eq!(create[4], format!("\"{exe}\" --import-config \"{config}\""));
            let commands = script_commands(&import_config_service(name, &exe, &config, true));
            let create = commands.iter().find(|command| command.contains(&"create".to_owned())).unwrap();
            assert_eq!(create[4], format!("\"{exe}\" --import-config \"{config}\" --by-administrator"));
            assert_eq!(
                create[7..],
                [format!("DisplayName="), format!("{name} Service")]
            );
            for args in &commands {
                assert_eq!(args[2], *name, "{args:?}");
            }
        }
    }

    #[test]
    fn the_other_apps_processes_keep_running() {
        let pf = [r"C:\Program Files", r"C:\Program Files (x86)"];
        let own = [r"C:\Program Files\NeoDesk Companion", r"C:\Program Files\NeoDesk Support Agent\"];
        // NeoDesk Desktop's service, tray and window while the Companion
        // installs, updates or uninstalls
        assert!(spares_process(r"C:\Program Files\NeoDesk Desktop\neodesk.exe", &own, &pf));
        assert!(spares_process(r"c:\program files\neodesk desktop\RuntimeBroker_neodesk.exe", &own, &pf));
        assert!(spares_process(r"C:\Program Files (x86)\Fernhill Support\neodesk.exe", &own, &pf));
        // The app's own, under its name now and before the rename
        assert!(!spares_process(r"C:\Program Files\NeoDesk Companion\neodesk.exe", &own, &pf));
        assert!(!spares_process(r"C:\PROGRAM FILES\NEODESK COMPANION\NEODESK.EXE", &own, &pf));
        assert!(!spares_process(r"C:\Program Files\NeoDesk Support Agent\neodesk.exe", &own, &pf));
        // Started from elsewhere: a download, the update's copy
        assert!(!spares_process(r"C:\Users\ana\Downloads\neodesk.exe", &own, &pf));
        assert!(!spares_process(r"C:\Windows\Temp\neodesk.exe", &own, &pf));
        assert!(!spares_process(r"C:\Program Files.old\neodesk.exe", &own, &pf));
        assert!(!spares_process("neodesk.exe", &own, &pf));
        assert!(!spares_process(r"C:\Program Files\NeoDesk Desktop\neodesk.exe", &own, &[]));
    }

    #[test]
    fn the_spared_processes_become_taskkill_filters() {
        assert_eq!(spare_filter(&[]), "");
        let line = kill_processes("neodesk", &format!(" /FI \"PID ne 42\"{}", spare_filter(&[7, 9])));
        assert_eq!(
            line,
            r#"taskkill /F /IM "neodesk.exe" /FI "PID ne 42" /FI "PID ne 7" /FI "PID ne 9""#
        );
    }

    #[test]
    fn taskkill_names_the_executable() {
        let commands = script_commands(&kill_processes("neodesk", " /FI \"PID ne 42\""));
        assert_eq!(
            commands,
            vec![
                vec!["taskkill", "/F", "/IM", "neodesk.exe", "/FI", "PID ne 42"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            ]
        );
    }

    #[test]
    fn app_classes_are_keyed_on_the_whole_name() {
        for name in NAMES {
            let ext = name.to_lowercase();
            let exe = exe_of(name);
            let commands = script_commands(&add_app_classes(&ext, &exe));
            assert_only_programs(&commands, &["reg"]);
            for args in &commands {
                let key = &args[2];
                assert!(
                    key.starts_with(&format!("HKEY_CLASSES_ROOT\\.{ext}"))
                        || key.starts_with(&format!("HKEY_CLASSES_ROOT\\{ext}")),
                    "{args:?}"
                );
            }
            let open = find(
                &commands,
                &[
                    "reg",
                    "add",
                    &format!("HKEY_CLASSES_ROOT\\{ext}\\shell\\open\\command"),
                    "/f",
                    "/ve",
                ],
            );
            assert_eq!(open.last().unwrap(), &format!("\"{exe}\" \"%1\""));
            let option = script_commands(&add_install_option(&ext, "PRINTER", "1"));
            assert_eq!(option[0][2], format!("HKEY_CLASSES_ROOT\\.{ext}"));
            assert_eq!(option[0].last().unwrap(), "1");
            let delete = script_commands(&delete_app_classes(&ext));
            let file_class = format!("HKEY_CLASSES_ROOT\\.{ext}");
            let link_class = format!("HKEY_CLASSES_ROOT\\{ext}");
            assert_eq!(delete[0][..3], ["reg", "delete", file_class.as_str()]);
            assert_eq!(delete[1][..3], ["reg", "delete", link_class.as_str()]);
        }
    }

    /// The script with the variables the elevated runner sets filled in.
    fn expand(script: &str) -> String {
        script
            .replace("%~f0", r"C:\Temp\install.bat")
            .replace("%RUSTDESK_OUTPUT_DIR%", r"C:\Temp\install.bat.dir")
            .replace("%WINDIR%", r"C:\Windows")
    }

    /// Each command with the file its `if exist` waits for.
    fn conditional_commands(script: &str) -> Vec<(Option<String>, Vec<String>)> {
        script_commands(&expand(script))
            .into_iter()
            .map(|args| {
                if args.len() > 3 && args[0] == "if" && args[1] == "exist" {
                    (Some(args[2].clone()), args[3..].to_vec())
                } else {
                    (None, args)
                }
            })
            .collect()
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    const INSTALLED_FONT: &str = r"C:\Windows\Fonts\NeoDeskMarker.ttf";
    const STAGED_FONT: &str = r"C:\Windows\Temp\neodesk-install-1.stage\neodesk-install-1.ttf";

    #[test]
    fn the_install_puts_the_marker_font_into_the_fonts_folder_and_registers_it() {
        let commands = conditional_commands(&add_marker_font(STAGED_FONT));
        for (_, args) in &commands {
            assert!(
                ["copy", "reg"].contains(&args[0].as_str()),
                "unexpected command {args:?}, the font must not end the install"
            );
        }
        assert!(
            commands.contains(&(
                Some(STAGED_FONT.to_owned()),
                strings(&["copy", "/Y", STAGED_FONT, INSTALLED_FONT])
            )),
            "{commands:?}"
        );
        assert!(
            commands.contains(&(
                Some(INSTALLED_FONT.to_owned()),
                strings(&[
                    "reg",
                    "add",
                    r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts",
                    "/f",
                    "/v",
                    "NeoDesk Marker Regular (TrueType)",
                    "/t",
                    "REG_SZ",
                    "/d",
                    "NeoDeskMarker.ttf",
                ])
            )),
            "{commands:?}"
        );
        let copy = commands.iter().position(|(_, args)| args[0] == "copy");
        let register = commands.iter().position(|(_, args)| args[0] == "reg");
        assert!(copy < register, "the font is registered before it is there");
    }

    #[test]
    fn the_uninstall_unregisters_the_marker_font_and_deletes_it() {
        let commands = conditional_commands(&remove_marker_font());
        assert_eq!(
            commands,
            vec![
                (
                    None,
                    strings(&[
                        "reg",
                        "delete",
                        r"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts",
                        "/f",
                        "/v",
                        "NeoDesk Marker Regular (TrueType)",
                    ])
                ),
                (
                    Some(INSTALLED_FONT.to_owned()),
                    strings(&["del", "/f", "/q", INSTALLED_FONT])
                ),
            ]
        );
    }

    #[test]
    fn only_an_uninstall_takes_the_consoles_resources_away() {
        let exe = r"C:\Program Files\NeoDesk Desktop\neodesk.exe";
        let script = remove_fleet_resources(exe, false);
        let line = r#""C:\Program Files\NeoDesk Desktop\neodesk.exe" --remove-fleet-resources"#;
        assert!(script.lines().any(|l| l.trim() == line), "{script}");
        assert_eq!(remove_fleet_resources(exe, true), "");
    }

    #[test]
    fn an_install_under_the_new_name_removes_the_one_under_the_old_name() {
        let script = remove_renamed_install(
            "NeoDesk Client",
            r"C:\Program Files\NeoDesk Client\",
            r"C:\Program Files\NeoDesk Desktop",
            "neodesk",
            "",
        );
        let lines: Vec<&str> = script.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let at = |line: &str| {
            lines
                .iter()
                .position(|l| *l == line)
                .unwrap_or_else(|| panic!("no line {line:?} in {lines:#?}"))
        };
        let stop = at(r#"sc stop "NeoDesk Client""#);
        let delete = at(r#"sc delete "NeoDesk Client""#);
        let carry = at(r#"if exist "C:\Program Files\NeoDesk Client\neodesk-install.txt" if not exist "C:\Program Files\NeoDesk Desktop\neodesk-install.txt" copy /Y "C:\Program Files\NeoDesk Client\neodesk-install.txt" "C:\Program Files\NeoDesk Desktop\neodesk-install.txt""#);
        let folder = at(r#"if exist "C:\Program Files\NeoDesk Client" rd /s /q "C:\Program Files\NeoDesk Client""#);
        at(r#"taskkill /F /IM "neodesk.exe""#);
        at(r#"reg delete "HKEY_LOCAL_MACHINE\Software\Microsoft\Windows\CurrentVersion\Uninstall\NeoDesk Client" /f"#);
        at(r#"reg delete "HKEY_LOCAL_MACHINE\Software\Wow6432Node\Microsoft\Windows\CurrentVersion\Uninstall\NeoDesk Client" /f"#);
        at(r#"reg delete "HKEY_LOCAL_MACHINE\Software\NeoDesk Client" /f"#);
        at(r#"reg delete "HKEY_CLASSES_ROOT\.neodesk client" /f"#);
        at(r#"netsh advfirewall firewall delete rule name="NeoDesk Client Service""#);
        at(r#"if exist "%PUBLIC%\Desktop\NeoDesk Client.lnk" del /f /q "%PUBLIC%\Desktop\NeoDesk Client.lnk""#);
        at(r#"if exist "%PROGRAMDATA%\Microsoft\Windows\Start Menu\Programs\Startup\NeoDesk Client Tray.lnk" del /f /q "%PROGRAMDATA%\Microsoft\Windows\Start Menu\Programs\Startup\NeoDesk Client Tray.lnk""#);
        at(r#"if exist "%ProgramData%\Microsoft\Windows\Start Menu\Programs\NeoDesk Client" rd /s /q "%ProgramData%\Microsoft\Windows\Start Menu\Programs\NeoDesk Client""#);
        // The service stops before its folder goes, and the Companion's
        // install-time file comes over before that
        assert!(stop < delete && delete < folder);
        assert!(carry < folder);
        assert!(
            !script.contains(r#"rd /s /q "C:\Program Files\NeoDesk Desktop""#),
            "{script}"
        );

        // An old install in the folder the new one takes keeps the folder
        let script = remove_renamed_install(
            "NeoDesk Support Agent",
            r"D:\Apps\NeoDesk",
            r"d:\apps\neodesk\",
            "neodesk",
            "",
        );
        assert!(!script.contains(r#"rd /s /q "D:\Apps\NeoDesk""#), "{script}");
        assert!(!script.contains(INSTALL_FILE_NAME), "{script}");
        assert!(script.contains("sc delete \"NeoDesk Support Agent\""), "{script}");
    }

    /// The files are compared whatever the version looks like: a version
    /// the script can't take (build metadata) skips only the registry
    /// write, and a copy that failed still fails the script (#1018).
    #[test]
    fn the_files_are_compared_for_any_version() {
        for version in ["1.6.1", "1.6.1+build.5", "1.6.1-rc.1+x", "%TEMP%"] {
            let line = write_version_if_replaced("NeoDesk Desktop", version, r"C:\Temp\nd\neodesk.exe", r"C:\Program Files\NeoDesk Desktop\neodesk.exe", "", true);
            assert!(line.starts_with("set \"ND_PROGRAM_NOT_REPLACED=\" & fc /b "), "{version}: {line}");
            assert!(line.contains("|| set \"ND_PROGRAM_NOT_REPLACED=1\""), "{version}: {line}");
            assert_eq!(line.contains("reg add"), valid_version(version), "{version}: {line}");
            if valid_version(version) {
                assert!(line.contains("\nif not defined ND_PROGRAM_NOT_REPLACED reg add "), "{line}");
            }
            assert!(!line.contains("%TEMP%"), "{line}");
        }
    }

    /// A registry that refuses the version or the firewall choice after a
    /// good copy, as an antivirus does until the next restart, leaves the
    /// install a good one: the service writes both later, the rules are
    /// added and the script doesn't fail (#1276).
    #[test]
    fn a_refused_version_write_does_not_fail_the_script() {
        let write = write_version_if_replaced("NeoDesk Desktop", "1.6.1", r"C:\Temp\nd\neodesk.exe", r"C:\Program Files\NeoDesk Desktop\neodesk.exe", "", true);
        let (_, line) = write.split_once('\n').expect("the compare, then the write");
        assert!(line.starts_with("if not defined ND_PROGRAM_NOT_REPLACED reg add "), "{line}");
        assert!(!line.contains("set "), "{line}");
        let firewall = install_firewall_rules("NeoDesk Desktop", r"C:\Program Files\NeoDesk Desktop\neodesk.exe", true, None, None);
        assert!(firewall.contains("reg add ") && !firewall.contains("set "), "{firewall}");
        // Beside the program instead, so the service can hand it in later
        let file = r#""C:\Program Files\NeoDesk Desktop\firewall-rules.txt""#;
        assert!(firewall.contains(&format!("/d 1 || >{file} echo 1)")), "{firewall}");
        // The person's own "no" is there even when the registry took it
        let no = install_firewall_rules("NeoDesk Desktop", r"C:\Program Files\NeoDesk Desktop\neodesk.exe", false, None, None);
        assert!(no.contains(&format!("/d 0 & >{file} echo 0)")), "{no}");
        let script = update_script(&UpdateSteps {
            stop_service: "STOP",
            kill_processes: "KILL",
            reg_cmd: "REG",
            copy_exe: "XCOPY",
            rename_exe: "MOVE",
            write_version: &write,
            firewall_choice: &save_missing_firewall_choice("NeoDesk Desktop", None),
            install_file: "FILE",
            remove_meta_toml: "META",
            marker_font: "FONT",
            restore_service: "START",
            mark_exe_install: "MARK",
            uninstall_printer: "",
            install_printer: "",
            sleep: "",
        });
        let at = |part: &str| script.find(part).unwrap_or_else(|| panic!("{part} missing"));
        assert!(at("reg add ") < at("START"));
        assert!(at("START") < at("if defined ND_PROGRAM_NOT_REPLACED exit /b 1"));
    }

    /// Nobody writes the version later when no service follows: then the
    /// setup says that it failed, but the steps after it still run.
    #[test]
    fn a_refused_version_fails_the_script_when_no_service_follows() {
        let write = write_version_if_replaced("NeoDesk Desktop", "1.6.1", "new.exe", "old.exe", "", false);
        assert!(write.contains("|| set \"ND_VERSION_REFUSED=1\")"), "{write}");
        assert!(write.contains("\nset \"ND_VERSION_REFUSED=\"\n"), "{write}");
        let end = replaced_check();
        assert!(end.starts_with("if defined ND_VERSION_REFUSED set \"ND_PROGRAM_NOT_REPLACED=1\"\n"), "{end}");
    }

    #[test]
    fn a_firewall_choice_that_says_nothing_stays_unknown() {
        assert_eq!(read_firewall_choice("0\r\n"), Some(false));
        assert_eq!(read_firewall_choice("1 "), Some(true));
        for text in ["", "2", "yes", "01"] {
            assert_eq!(read_firewall_choice(text), None, "{text}");
        }
    }

    /// A reinstall that breaks off must not lose the person's choice.
    #[test]
    fn a_reinstall_removes_only_the_version() {
        assert!(remove_version("NeoDesk Desktop", true).contains("/reg:64 /v Version "));
        assert!(!remove_version("NeoDesk Desktop", false).contains("/v "));
    }

    /// The install spares only the launcher that started this process and
    /// said so, and never a program in the app's own folder (#1018).
    #[test]
    fn the_install_spares_the_launcher_that_waits_for_it() {
        let own = [r"C:\Program Files\NeoDesk Desktop"];
        let launcher = |_| Some(r"C:\Users\me\Downloads\neodesk.exe".to_owned());
        assert_eq!(launcher_to_spare(Some("4242"), Some(4242), launcher, &own), Some(4242));
        assert_eq!(launcher_to_spare(Some(" 4242\r\n"), Some(4242), launcher, &own), Some(4242));
        assert_eq!(launcher_to_spare(None, Some(4242), launcher, &own), None, "not started by a launcher");
        assert_eq!(launcher_to_spare(Some("4242"), Some(77), launcher, &own), None, "inherited from a launcher further up");
        assert_eq!(launcher_to_spare(Some("4242"), None, launcher, &own), None, "parent unknown");
        assert_eq!(launcher_to_spare(Some("0"), Some(0), launcher, &own), None);
        assert_eq!(launcher_to_spare(Some("x"), Some(4242), launcher, &own), None);
        assert_eq!(launcher_to_spare(Some("4242"), Some(4242), |_| None, &own), None, "its program unknown");
        let installed = |_| Some(r"c:/program files/neodesk desktop/neodesk.exe".to_owned());
        assert_eq!(launcher_to_spare(Some("4242"), Some(4242), installed, &own), None, "an installed copy");
    }

    /// A silent install's elevated script is waited for within its limit,
    /// the other elevated commands without one (#1018).
    #[test]
    fn an_elevated_command_is_waited_for_within_its_limit() {
        use std::time::Duration;
        assert_eq!(wait_millis(None), 0xFFFF_FFFF, "INFINITE");
        assert_eq!(wait_millis(Some(Duration::from_secs(600))), 600_000);
        assert_eq!(wait_millis(Some(Duration::from_secs(60 * 60 * 24 * 365))), 0xFFFF_FFFE);
    }

    /// `--elevate --silent-install` on a computer without the app installs
    /// it and ends with its status instead of relaunching the portable app
    /// elevated, which ended with 0 and dropped the install (#1018).
    #[test]
    fn a_silent_install_never_takes_the_portable_elevation() {
        assert!(takes_portable_elevation(false, true, None), "--elevate alone");
        assert!(takes_portable_elevation(false, true, Some("--quick_support")));
        assert!(!takes_portable_elevation(false, true, Some("--silent-install")));
        assert!(!takes_portable_elevation(true, true, None), "installed");
        assert!(!takes_portable_elevation(false, false, None), "no --elevate");
    }

    /// A silent install that installs nothing tells its caller so (#1018).
    #[test]
    fn a_silent_install_that_installs_nothing_fails() {
        assert_eq!(silent_install_status(true, true), 0);
        assert_eq!(silent_install_status(true, false), 1);
        assert_eq!(silent_install_status(false, false), 1, "installing switched off");
    }
}
