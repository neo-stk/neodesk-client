pub(super) mod directory;

use super::{
    install_commands::{self, validate_app_name},
    installer_files::ProtectedInstallFile,
    installer_shell::{
        get_system_executable, launch_elevated, path_for_cmd_environment,
        trusted_install_environment, BATCH_SHORTCUT_COPY_FAILURE_EXIT_CODE, CMD_RELATIVE_PATH,
        ELEVATED_MAX_PARAMETER_CHARS,
    },
    ResultType,
};
use hbb_common::{bail, log};
use std::{fs, io, path::Path};
use windows::Win32::Foundation::ERROR_CANCELLED;

const CHCP_RELATIVE_PATH: &str = "chcp.com";
const UTF8_CODE_PAGE: u32 = 65001;
const BATCH_CODE_PAGE_FAILURE_EXIT_CODE: u32 = 0x5253_0005;

pub(super) struct InstallCommands {
    pub script: String,
    pub files: Vec<ProtectedInstallFile>,
}

impl From<String> for InstallCommands {
    fn from(script: String) -> Self {
        Self {
            script,
            files: Vec::new(),
        }
    }
}

/// Whether the program `exe` is inside `folder`, however the two are written.
pub(super) fn runs_from(exe: &Path, folder: &Path) -> bool {
    match (exe.canonicalize(), folder.canonicalize()) {
        (Ok(exe), Ok(folder)) => exe.starts_with(folder),
        _ => false,
    }
}

struct InstallCommandScript {
    file: ProtectedInstallFile,
    _files: Vec<ProtectedInstallFile>,
}

impl InstallCommandScript {
    fn release_files(&mut self) {
        self.file.release();
        for file in &mut self._files {
            file.release();
        }
    }
}

/// The administrator said no to the question about the server.
#[derive(Debug)]
pub(super) struct ServerDeclined;

impl std::fmt::Display for ServerDeclined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the administrator didn't allow the server")
    }
}

impl std::error::Error for ServerDeclined {}

/// Whether the person said no to Windows' prompt.
fn is_declined(err: &hbb_common::anyhow::Error) -> bool {
    err.downcast_ref::<windows::core::Error>()
        .is_some_and(|err| err.code() == ERROR_CANCELLED.to_hresult())
}

fn prepare_install_commands(cmds: &InstallCommands) -> ResultType<String> {
    let commands = cmds.script.replace("\r\n", "\n").replace('\n', "\r\n");
    let chcp_path = get_system_executable(CHCP_RELATIVE_PATH)?;
    let chcp = path_for_cmd_environment(&chcp_path)?;
    let files = cmds
        .files
        .iter()
        .map(|file| path_for_cmd_environment(file.path()).map(|path| format!("\"{path}\"")))
        .collect::<ResultType<Vec<_>>>()?
        .join(" ");
    // While the owner is alive, guards defer directory removal to Rust's Drop.
    // CMD removes them if uninstall has already terminated the owner.
    let directories = cmds
        .files
        .iter()
        .map(|file| {
            path_for_cmd_environment(file.directory())
                .map(|path| format!(" & rd \"{path}\" > nul 2>&1"))
        })
        .collect::<ResultType<Vec<_>>>()?
        .join("");
    // Call a fixed label so early EXIT /B still reaches cleanup, without reparsing a path.
    // Exit the dedicated cmd after self-deletion; EXIT /B would reopen the missing BAT.
    Ok(format!(
        "@echo off\r\nsetlocal EnableExtensions DisableDelayedExpansion\r\n\
         set \"ERRORLEVEL=\"\r\n\
         call :rustdesk_install\r\n\
         set \"RUSTDESK_INSTALL_EXIT_CODE=%ERRORLEVEL%\"\r\n\
         rd /s /q \"%~f0.dir\" > nul 2>&1\r\n\
         (del /q \"%~f0\" {files} > nul 2>&1{directories} & rd \"%~dp0\" > nul 2>&1 & exit %RUSTDESK_INSTALL_EXIT_CODE%)\r\n\
         :rustdesk_install\r\n\
         \"{chcp}\" {UTF8_CODE_PAGE} > nul || exit /b \
         {BATCH_CODE_PAGE_FAILURE_EXIT_CODE}\r\n\
         {}\r\n\
         set \"RUSTDESK_OUTPUT_DIR=%~f0.dir\"\r\n{first}\r\n{commands}\r\n{last}\r\n",
        trusted_install_environment()?,
        first = install_commands::service_error_first(),
        last = install_commands::service_error_last().replace('\n', "\r\n"),
    ))
}

fn write_install_script(cmds: InstallCommands, path: &Path) -> ResultType<InstallCommandScript> {
    let commands = prepare_install_commands(&cmds)?;
    Ok(InstallCommandScript {
        file: ProtectedInstallFile::new(path, commands.as_bytes())?,
        _files: cmds.files,
    })
}

fn protected_install_parameters(script: &InstallCommandScript) -> ResultType<String> {
    let path = path_for_cmd_environment(script.file.path())?;
    let parameters = format!("/D /E:ON /V:OFF /C \"\"{path}\"\"");
    let length = parameters.encode_utf16().count();
    if length >= ELEVATED_MAX_PARAMETER_CHARS {
        bail!("Elevated command is too long: {length} UTF-16 characters");
    }
    Ok(parameters)
}

pub(super) fn run_cmds(cmds: impl Into<InstallCommands>, show: bool, tip: &str) -> ResultType<()> {
    run_cmds_within(cmds, show, tip, None)
}

/// [`run_cmds`] that fails once the script runs longer than `limit`.
pub(super) fn run_cmds_within(
    cmds: impl Into<InstallCommands>,
    show: bool,
    tip: &str,
    limit: Option<std::time::Duration>,
) -> ResultType<()> {
    if let Err(err) = validate_app_name(&crate::get_app_name()) {
        bail!(err);
    }
    let path = directory::path()?.with_extension("bat");
    let mut script = write_install_script(cmds.into(), &path)?;
    let directory = script.file.path().with_extension("bat.dir");
    let cmd_path = get_system_executable(CMD_RELATIVE_PATH)?;
    let parameters = protected_install_parameters(&script)?;
    directory::create(&directory)?;
    // Close file DELETE handles before cmd opens the BAT or copies its inputs.
    // Waiting on a named pipe failed under F-Secure (#16840, #16842).
    // Directory guards protect paths only while their handles remain open.
    // They survive this release, but cannot protect against an attacker who can
    // control or terminate this process.
    script.release_files();
    let process = match launch_elevated(&cmd_path, &parameters, show) {
        Ok(process) => process,
        Err(err) => {
            log::warn!("The elevated installer didn't start: {err:#}");
            // Empty, and in the way of the script's folder, which goes with
            // the script. Only an administrator may remove them: after a
            // declined prompt they stay until the service does it
            // (directory::remove_abandoned).
            if let Err(err) = fs::remove_dir(&directory) {
                log::info!("{} stays until the service removes it: {err}", directory.display());
            }
            // As it is: the install page tells a declined prompt by it
            if is_declined(&err) {
                return Err(err);
            }
            bail!(failure_text(&format!("{tip}: {err:#}")));
        }
    };
    let Some(exit_code) = process.wait(limit)? else {
        // The script goes on and reads its file line by line. It removes its
        // files itself at the end; dropping them here would end it halfway.
        std::mem::forget(script);
        bail!(
            "The elevated command did not finish within {} seconds",
            limit.unwrap_or_default().as_secs()
        );
    };
    // Cleanup must not change the result of an installation that already ran.
    match fs::symlink_metadata(&directory) {
        Ok(_) => log::warn!(
            "Protected installer directory may remain at {}",
            directory.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => log::warn!(
            "Protected installer directory may remain at {}: {err}",
            directory.display()
        ),
    }
    // The reason has to be in the log: nothing else shows that the program
    // can't do it on this computer, the script did it all the same.
    if let Some(by_script) = install_commands::by_script(exit_code) {
        let reason = match by_script.error {
            Some(install_commands::PROGRAM_NOT_THERE) => "the program was gone when the script called it".to_owned(),
            Some(code) => io::Error::from_raw_os_error(code as i32).to_string(),
            None => "it ended without a Windows error".to_owned(),
        };
        log::warn!(
            "{tip}: {} couldn't set up its service itself ({reason}), the script {}",
            crate::get_app_name(),
            if by_script.done { "did it" } else { "couldn't either" },
        );
        if by_script.done {
            return Ok(());
        }
        bail!(failure_text(&reason));
    }
    if exit_code == install_commands::SERVER_DECLINED {
        return Err(ServerDeclined.into());
    }
    if exit_code != 0 {
        bail!(failure_text(&format!(
            "{tip}, exit code {exit_code}: {}",
            elevated_install_failure_reason(exit_code)
        )));
    }
    Ok(())
}

/// What the person reads when a setup step failed: the words first, `detail`
/// for a report after them (the install page shows it as "Installation
/// failed: …").
pub(super) fn failure_text(detail: &str) -> String {
    let text = |key: &str| crate::lang::translate(key.to_owned());
    format!("{}. {} ({detail})", text("nd-install-error-setup"), text("nd-install-error-antivirus"))
}

fn elevated_install_failure_reason(exit_code: u32) -> &'static str {
    match exit_code {
        BATCH_CODE_PAGE_FAILURE_EXIT_CODE => "failed to set the installer code page",
        BATCH_SHORTCUT_COPY_FAILURE_EXIT_CODE => "failed to copy a prepared file",
        _ => "installer command failed",
    }
}

#[cfg(test)]
mod tests {
    use super::super::installer_shell::shortcut_bytes;
    use super::*;
    use std::{os::windows::process::CommandExt, process::Stdio};

    /// The installed program, which runs from the folder the install replaces,
    /// is known by any way to write its path. A setup file runs from elsewhere.
    #[test]
    fn a_program_is_known_to_run_from_the_folder_it_is_in() {
        let root = std::env::temp_dir().join(format!("nd-runs-from-{}", uuid::Uuid::new_v4()));
        let (installed, setup) = (root.join("NeoDesk Desktop"), root.join("NeoDesk Desktop 2"));
        for folder in [&installed, &setup] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("neodesk.exe"), "").unwrap();
        }
        let written = installed.to_str().unwrap().to_uppercase();
        for folder in [installed.clone(), written.clone().into(), format!("{written}\\.").into()] {
            assert!(runs_from(&installed.join("neodesk.exe"), &folder), "{folder:?}");
            assert!(!runs_from(&setup.join("neodesk.exe"), &folder), "{folder:?}");
        }
        assert!(!runs_from(&setup.join("neodesk.exe"), &root.join("not there")));
        fs::remove_dir_all(root).unwrap();
    }

    /// The setup file's name and quick-support flag go on only to the program it unpacked.
    #[test]
    fn the_installed_client_starts_without_the_setup_files_name() {
        for key in [
            crate::common::PORTABLE_APPNAME_RUNTIME_ENV_KEY,
            crate::onboard::QUICK_SUPPORT_ENV,
        ] {
            let key = std::ffi::OsStr::new(key);
            let takes_it_out = |exe: &str| {
                super::super::direct_command(exe, &["--tray"], false)
                    .get_envs()
                    .any(|(name, value)| name == key && value.is_none())
            };
            assert!(takes_it_out(r"C:\Program Files\NeoDesk Companion\neodesk.exe"));
            assert!(!takes_it_out(std::env::current_exe().unwrap().to_str().unwrap()));
        }
    }

    #[test]
    fn protected_handoff_preserves_shortcuts_failures_and_cleanup() {
        const COMMAND_FAILURE: u32 = 77;
        for exit_code in [0, COMMAND_FAILURE] {
            let root =
                std::env::temp_dir().join(format!("rustdesk-handoff-{}", uuid::Uuid::new_v4()));
            let source = root.join("source 中文 !&^@().bat");
            fs::create_dir(&root).unwrap();
            let bytes = shortcut_bytes(r"C:\RustDesk.exe", Some("--tray"), None).unwrap();
            let shortcut =
                ProtectedInstallFile::new(&root.join("shortcut !&^@().tmp"), &bytes).unwrap();
            let marker = root.join("copied.lnk");
            let commands = InstallCommands {
                script: format!(
                    "copy /B /Y \"{}\" \"{}\" > nul\r\nexit /b {exit_code}",
                    shortcut.path().display(),
                    marker.display()
                ),
                files: vec![shortcut],
            };
            let mut script = write_install_script(commands, &source).unwrap();
            let runner = script.file.path().with_extension("bat.dir");
            fs::create_dir(&runner).unwrap();
            for file in std::iter::once(&mut script.file).chain(&mut script._files) {
                super::super::installer_files::tests::release_copy_fixture(file);
            }
            let output = run_script(&mut script);
            let copied = fs::read(&marker).unwrap();
            let cleaned = !runner.exists()
                && !script.file.path().exists()
                && script._files.iter().all(|file| !file.path().exists());
            drop(script);
            let directories_cleaned = fs::read_dir(&root).unwrap().count() == 1;
            fs::remove_dir_all(&root).unwrap();
            assert_eq!(
                output.status.code().map(|code| code as u32),
                Some(exit_code),
                "{output:?}"
            );
            assert_eq!(copied, bytes);
            assert!(
                cleaned && directories_cleaned,
                "The staged inputs must be removed"
            );
        }
    }

    /// Through cmd.exe: a program that can't do the service step leaves it to
    /// the script, and the exit code carries its error to the log unchanged.
    #[test]
    fn the_script_does_the_service_step_the_program_refuses() {
        use install_commands::{by_script, replaced_check, service_step, ByScript, ServiceStep};
        let root = std::env::temp_dir().join(format!("neodesk-step-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let marker = root.join("by-script");
        let sc_does_it = format!("echo done> \"{}\"", marker.display());
        let sc_cannot = "set \"ND_PROGRAM_NOT_REPLACED=1\"";
        let cmd = get_system_executable(CMD_RELATIVE_PATH).unwrap();
        let gone = root.join("gone.exe");
        let run = |program: &str, script: &str| {
            let step = service_step(ServiceStep::Start, "NeoDesk Test", gone.to_str().unwrap(), script);
            let call = format!("\"{}\" --service-control start \"NeoDesk Test\"", gone.display());
            assert!(step.contains(&call), "{step}");
            let commands = format!("{}\n{}", step.replace(&call, program), replaced_check());
            let path = root.join(format!("{}.bat", uuid::Uuid::new_v4()));
            let mut script = write_install_script(commands.into(), &path).unwrap();
            super::super::installer_files::tests::release_copy_fixture(&mut script.file);
            let code = run_script(&mut script).status.code().unwrap() as u32;
            (by_script(code), code, fs::remove_file(&marker).is_ok())
        };
        let ends_with = |code: i32| format!("\"{}\" /d /c exit {code}", cmd.display());
        let mut results = vec![(run(&ends_with(0), &sc_does_it), (None, false))];
        // A Windows error, and what a crash ends with
        for (code, error) in [(2, Some(2)), (5, Some(5)), (1072, Some(1072)), (-1073741819, None)] {
            results.push((run(&ends_with(code), &sc_does_it), (Some(ByScript { done: true, error }), true)));
            results.push((run(&ends_with(code), sc_cannot), (Some(ByScript { done: false, error }), false)));
        }
        // A program an antivirus removed: an error like any other, no message box
        let started = std::time::Instant::now();
        let gone = run(&format!("\"{}\" --service-control start x", gone.display()), &sc_does_it);
        let waited = started.elapsed();
        fs::remove_dir_all(&root).ok();
        for ((by_script, code, ran), expected) in results {
            assert_eq!((by_script, ran), expected, "exit code {code:#x}");
        }
        let missing = ByScript { done: true, error: Some(install_commands::PROGRAM_NOT_THERE) };
        assert_eq!((gone.0, gone.2), (Some(missing), true), "exit code {:#x}", gone.1);
        assert!(waited.as_secs() < 20, "waited {waited:?} for a program that is gone");
    }

    /// Through cmd.exe: only a yes about the server lets the install begin.
    #[test]
    fn an_install_begins_after_a_yes_about_its_server() {
        use install_commands::{ask_about_server, by_script, SERVER_DECLINED};
        let root = std::env::temp_dir().join(format!("neodesk-ask-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let marker = root.join("installed");
        let cmd = get_system_executable(CMD_RELATIVE_PATH).unwrap();
        let step = ask_about_server(r"C:\Some Folder\neodesk.exe", r"C:\Other Folder\file.tmp");
        let call = r#""C:\Some Folder\neodesk.exe" --ask-about-server "C:\Other Folder\file.tmp""#;
        assert!(step.starts_with(call), "{step}");
        let run = |program: &str| {
            let commands = format!("{}echo done> \"{}\"", step.replace(call, program), marker.display());
            let path = root.join(format!("{}.bat", uuid::Uuid::new_v4()));
            let mut script = write_install_script(commands.into(), &path).unwrap();
            super::super::installer_files::tests::release_copy_fixture(&mut script.file);
            let code = run_script(&mut script).status.code().unwrap() as u32;
            (code, fs::remove_file(&marker).is_ok())
        };
        let answers = |code: i32| format!("\"{}\" /d /c exit {code}", cmd.display());
        // No, a crash, and a program that is gone
        let gone = format!("\"{}\"", root.join("gone.exe").display());
        let refused = [answers(1), answers(-1073741819), gone].map(|program| run(&program));
        let agreed = run(&answers(0));
        fs::remove_dir_all(&root).ok();
        assert_eq!(refused, [(SERVER_DECLINED, false); 3]);
        assert_eq!(agreed, (0, true));
        assert_eq!(by_script(SERVER_DECLINED), None);
        // The windows tell the two questions apart by their errors
        use super::super::install_progress::{is_cancelled, is_server_declined};
        let windows = windows::core::Error::from(ERROR_CANCELLED).to_string();
        let server = hbb_common::anyhow::Error::from(ServerDeclined).to_string();
        assert!(is_cancelled(&windows) && !is_server_declined(&windows), "{windows}");
        assert!(is_server_declined(&server) && !is_cancelled(&server), "{server}");
    }

    /// A silent install stops waiting after its limit while the script goes on.
    /// cmd.exe reads the script line by line, so it has to stay until the end.
    #[test]
    fn a_script_past_its_limit_runs_to_its_end() {
        if !crate::platform::is_elevated(None).unwrap_or(false) {
            return; // would ask for administrator rights
        }
        let marker = std::env::temp_dir().join(format!("neodesk-limit-{}", uuid::Uuid::new_v4()));
        let script = format!("ping -n 5 127.0.0.1 > nul\r\necho done> \"{}\"", marker.display());
        let started = std::time::Instant::now();
        let result = run_cmds_within(script, false, "test", Some(std::time::Duration::from_secs(1)));
        assert!(result.is_err() && started.elapsed().as_secs() < 4, "{result:?}");
        let ended = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(200));
            marker.exists()
        });
        fs::remove_file(&marker).ok();
        assert!(ended, "the script was cut off");
    }

    // Mirrors run_cmds without UAC: the files are released before cmd starts and nothing
    // reaches cmd's stdin.
    fn run_script(script: &mut InstallCommandScript) -> std::process::Output {
        let parameters = protected_install_parameters(script).unwrap();
        script.release_files();
        std::process::Command::new(get_system_executable(CMD_RELATIVE_PATH).unwrap())
            .raw_arg(parameters)
            .creation_flags(::windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}
