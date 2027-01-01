#[cfg(target_os = "windows")]
use crate::client::translate;
#[cfg(not(debug_assertions))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::platform::breakdown_callback;
#[cfg(not(debug_assertions))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::platform::register_breakdown_handler;
use hbb_common::{config, log};
#[cfg(windows)]
use tauri_winrt_notification::{Duration, Sound, Toast};

#[macro_export]
macro_rules! my_println{
    ($($arg:tt)*) => {
        #[cfg(not(windows))]
        println!("{}", format_args!($($arg)*));
        #[cfg(windows)]
        crate::platform::message_box(
            &format!("{}", format_args!($($arg)*)),
            true,
        );
    };
}

pub enum CoreMainAction {
    StartUi(Vec<String>),
    ExitFailure(hbb_common::anyhow::Error),
}

#[cfg(target_os = "macos")]
fn finish_macos_update(result: hbb_common::ResultType<()>) -> Option<CoreMainAction> {
    match result {
        Ok(()) => None,
        Err(err) => Some(CoreMainAction::ExitFailure(err)),
    }
}

/// shared by flutter and sciter main function
///
/// [Note]
/// If it returns [`None`], then the process will terminate, and flutter gui will not be started.
/// If it returns [`Some`], the action determines whether to start the UI or report failure.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn core_main() -> Option<CoreMainAction> {
    // Rust's own main does this, but the desktop program's isn't one: writing to
    // a connection that broke is an error then, and doesn't end the process
    #[cfg(unix)]
    unsafe {
        hbb_common::libc::signal(hbb_common::libc::SIGPIPE, hbb_common::libc::SIG_IGN);
    }
    // The lock probe runs as the signed-in person and prints one word: before
    // anything reads the config or writes a log
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    crate::response::linux_lock::dispatch_probe();
    // Before global_init: with drm its is_x11() can read Config (allow-drm-login-screen), and
    // Config loads from a path named after the custom client's app name. The probe dispatch runs
    // first, because the probe child must not get past it; global_init repeats it.
    #[cfg(all(target_os = "linux", feature = "drm"))]
    crate::platform::linux::dispatch_wayland_display_probe();
    crate::common::init_crypto();
    // A settings command run as root, with the service installed to keep the
    // settings, reads and writes the service's own config, not a borrowed
    // home's (a sudo that keeps the person's HOME), so point this process at
    // root's own home before anything reads the config. The checks the commands
    // run before they write (a missing value, the server shown) read the file
    // too, so it has to be first. If root's home can't be found then, stop
    // rather than fall back to the borrowed one. Without a service (a fresh
    // Mac's `curl ... | sudo sh` join, before the background service) the
    // borrowed home is the right one, so leave it and say nothing.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let root = crate::platform::is_root();
        let cmd: Vec<String> = std::env::args().skip(1).collect();
        // has_service() looks for this app's own installed service, and the
        // home it points at is named after the app, so the app's signed name (a
        // Companion config) must be set first, or the Companion's own service
        // and folder are missed. Set it and ask only for a root settings
        // command, so no other start pays for it; the config load reads no
        // settings.
        let service = if root && needs_root_service_home(&cmd) {
            crate::common::load_signed_client_config();
            has_service()
        } else {
            false
        };
        // The commands of a removal (uses_root_home_always) touch the
        // service's own state and write its logs, so they use root's own home
        // with or without the service: a removal has just taken the service
        // away, and a sudo that kept the person's HOME (sudo -E) would otherwise
        // read and write in the person's folders.
        if (uses_root_service_home(root, &cmd, service) || uses_root_home_always(root, &cmd))
            && !crate::platform::use_root_service_config_home()
        {
            eprintln!(
                "NeoDesk can't find root's own home folder, so it can't save the service's settings. \
                 Check root's account."
            );
            std::process::exit(1);
        }
    }
    // The same for the commands the MSI runs as LocalSystem
    #[cfg(windows)]
    if crate::platform::windows::service_profile::run_with_service_profile() {
        return None;
    }
    #[cfg(target_os = "linux")]
    if let Some(taken) = crate::platform::settings_import::command() {
        return taken.err().map(CoreMainAction::ExitFailure);
    }
    #[cfg(all(target_os = "linux", feature = "drm"))]
    crate::load_custom_client();
    // NeoDesk Headless for Windows is an app of its own name, set before
    // anything reads Config, whose folder is named after the app
    #[cfg(all(windows, feature = "headless"))]
    {
        *config::APP_NAME.write().unwrap() = crate::headless::WINDOWS_APP_NAME.to_owned();
    }
    if !crate::common::global_init() {
        return None;
    }
    #[cfg(not(all(target_os = "linux", feature = "drm")))]
    crate::load_custom_client();
    crate::onboard::init_process_mode();
    #[cfg(windows)]
    let link_handed = crate::platform::windows::app_links::take_handed();
    // Once the client is installed, its service holds the device's secrets
    // and the person's processes do not; set before anything loads or
    // makes a key (L442)
    #[cfg(windows)]
    config::Config::set_holds_secrets(holds_device_secrets());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if !holds_device_secrets() {
        if crate::is_server() {
            if let Err(err) = crate::ipc::protect_session_host() {
                eprintln!("Could not protect the session host: {err}");
                return Some(CoreMainAction::ExitFailure(err.into()));
            }
            config::Config::hold_service_secrets_in_memory();
        } else {
            config::Config::set_holds_secrets(false);
        }
    }
    // The Companion's own ID next to Desktop, before anything registers
    // the device or reads its ID (neodeskapp/neodesk#616)
    crate::onboard::settle_companion_id();
    crate::hbbs_http::neodesk::log_client_identity();
    #[cfg(windows)]
    if !crate::platform::windows::bootstrap() {
        // return None to terminate the process
        return None;
    }
    let mut args = Vec::new();
    let mut flutter_args = Vec::new();
    let mut i = 0;
    let mut _is_elevate = false;
    let mut _is_run_as_system = false;
    let mut _is_quick_support = false;
    let mut _is_flutter_invoke_new_connection = false;
    let mut no_server = false;
    let mut arg_exe = Default::default();
    for arg in std::env::args() {
        if i == 0 {
            arg_exe = arg;
        } else if i > 0 {
            #[cfg(feature = "flutter")]
            if [
                "--connect",
                "--play",
                "--file-transfer",
                "--view-camera",
                "--port-forward",
                "--terminal",
                "--rdp",
            ]
            .contains(&arg.as_str())
            {
                _is_flutter_invoke_new_connection = true;
            }
            if arg == "--elevate" {
                _is_elevate = true;
            } else if arg == "--run-as-system" {
                _is_run_as_system = true;
            } else if arg == "--quick_support" {
                _is_quick_support = true;
            } else if arg == "--no-server" {
                no_server = true;
            } else {
                args.push(arg);
            }
        }
        i += 1;
    }
    #[cfg(windows)]
    let firewall_rules = {
        let silent = args.first().map(String::as_str) == Some("--silent-install")
            && !args.iter().any(|arg| arg == "--noinstall")
            && !_is_flutter_invoke_new_connection;
        let option =
            crate::platform::windows::firewall_rules_override(args.iter().map(String::as_str), silent);
        match option {
            Ok(choice) => choice,
            Err(error) => {
                if silent {
                    eprintln!("{error}");
                } else {
                    crate::platform::message_box(error, false);
                }
                std::process::exit(1);
            }
        }
    };
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    if args.is_empty() {
        #[cfg(target_os = "linux")]
        let should_check_start_tray = crate::check_process("--server", false);
        // We can use `crate::check_process("--server", false)` on Windows.
        // Because `--server` process is the System user's process. We can't get the arguments in `check_process()`.
        // We can assume that self service running means the server is also running on Windows.
        #[cfg(target_os = "windows")]
        let should_check_start_tray = crate::platform::is_self_service_running()
            && crate::platform::is_cur_exe_the_installed();
        if should_check_start_tray && !crate::check_process("--tray", true) {
            #[cfg(target_os = "linux")]
            hbb_common::allow_err!(crate::platform::check_autostart_config());
            hbb_common::allow_err!(crate::run_me(vec!["--tray"]));
        }
    }
    #[cfg(not(debug_assertions))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    register_breakdown_handler(breakdown_callback);
    #[cfg(target_os = "linux")]
    #[cfg(feature = "flutter")]
    {
        let (k, v) = ("LIBGL_ALWAYS_SOFTWARE", "1");
        if config::option2bool(
            "allow-always-software-render",
            &config::Config::get_option("allow-always-software-render"),
        ) {
            std::env::set_var(k, v);
        } else {
            std::env::remove_var(k);
        }
    }
    #[cfg(windows)]
    if args.contains(&"--connect".to_string()) || args.contains(&"--view-camera".to_string()) {
        hbb_common::platform::windows::start_cpu_performance_monitor();
    }
    #[cfg(feature = "flutter")]
    if _is_flutter_invoke_new_connection {
        return core_main_invoke_new_connection(std::env::args()).map(CoreMainAction::StartUi);
    }
    let click_setup = cfg!(windows)
        && args.is_empty()
        && (crate::common::is_setup(&arg_exe) || crate::onboard::is_setup_file(&arg_exe));
    if click_setup && !config::is_disable_installation() {
        args.push("--install".to_owned());
        flutter_args.push("--install".to_string());
    }
    // An exe started next to a client installed from another file opens the
    // installed one when it is the same version, and otherwise the install
    // page, which offers to update an older install (L476).
    #[cfg(windows)]
    if args.is_empty()
        && !click_setup
        && !_is_elevate
        && !_is_run_as_system
        && !is_quick_support_exe(&arg_exe)
        && !config::is_disable_installation()
    {
        match crate::platform::windows::installed_standing() {
            Some((crate::install_standing::Standing::Same, _)) => {
                crate::platform::windows::open_installed();
                return None;
            }
            Some(_) => {
                args.push("--install".to_owned());
                flutter_args.push("--install".to_string());
            }
            None => {}
        }
    }
    if args.contains(&"--noinstall".to_string()) {
        args.clear();
    }
    // The portable wrapper injects `--install` when its name ends with `install.exe`,
    // including `no-install.exe`. Drop the argument instead of exiting so disabled
    // clients can continue running as portable applications.
    if config::is_disable_installation() {
        args.retain(|arg| arg != "--install");
        flutter_args.retain(|arg| arg != "--install");
    }
    if args.len() > 0 {
        if args[0] == "--version" {
            println!("{}", crate::VERSION);
            return None;
        } else if args[0] == "--build-date" {
            println!("{}", crate::BUILD_DATE);
            return None;
        }
    }
    #[cfg(windows)]
    {
        // NeoDesk Headless is never quick support: without a command it
        // prints its usage
        _is_quick_support |= !crate::headless::ENABLED
            && !crate::platform::is_installed()
            && args.is_empty()
            && (is_quick_support_exe(&arg_exe)
                || config::LocalConfig::get_option("pre-elevate-service") == "Y"
                || (!click_setup && crate::platform::is_elevated(None).unwrap_or(false)));
        crate::portable_service::client::set_quick_support(_is_quick_support);
    }
    let mut log_name = "".to_owned();
    // Keep portable-service logs under a stable directory name.
    let has_portable_service_shmem_arg = args
        .iter()
        .any(|arg| arg.starts_with("--portable-service-shmem-name="));
    if has_portable_service_shmem_arg {
        log_name = "portable-service".to_owned();
    } else if args.len() > 0 && args[0].starts_with("--") {
        let name = args[0].replace("--", "");
        if !name.is_empty() {
            log_name = name;
        }
    }
    hbb_common::init_log(false, &log_name);
    #[cfg(windows)]
    {
        crate::onboard::update_file::settle();
        crate::onboard::update_file::settle_settings();
    }
    // The renamed app's first start retires the bundle of its old name,
    // once the log is there for what it did
    #[cfg(target_os = "macos")]
    if opens_the_window(&args) && !crate::onboard::is_quick_support() {
        std::thread::spawn(crate::platform::macos::retire_renamed_bundles);
    }
    // NeoDesk Desktop opens neodesk:// links and hands the Companion's on
    // to the installed Companion (neodesk#812)
    #[cfg(windows)]
    if args.len() == 1
        && crate::common::is_supported_uni_link(&args[0])
        && crate::platform::windows::app_links::hand_to_companion(&args[0], link_handed)
    {
        return None;
    }
    // The version before an update watches the new one. First of all: it
    // must do nothing the running service does
    #[cfg(any(target_os = "linux", windows))]
    if crate::headless::ENABLED && args.first().map(String::as_str) == Some(crate::updater::headless::WATCH_ARG) {
        return crate::updater::headless::watch().err().map(CoreMainAction::ExitFailure);
    }
    if let Some(action) = crate::onboard::core_main_hook(&args) {
        return action;
    }

    // linux uni (url) go here.
    #[cfg(all(target_os = "linux", feature = "flutter"))]
    if args.len() > 0 && crate::common::is_supported_uni_link(&args[0]) {
        return try_send_by_dbus(args[0].clone()).map(CoreMainAction::StartUi);
    }

    #[cfg(windows)]
    if !crate::platform::is_installed()
        && args.is_empty()
        && _is_quick_support
        && !_is_elevate
        && !_is_run_as_system
    {
        use crate::portable_service::client;
        if let Err(e) = client::start_portable_service(client::StartPara::Direct) {
            log::error!("Failed to start portable service: {:?}", e);
        }
    }
    // The portable app's own elevation, never a silent install's: that one
    // elevates its script itself, waits for it within its limit and ends
    // with its status, where this relaunch would end with 0 at once and drop
    // the install (#1018)
    #[cfg(windows)]
    if crate::platform::windows::takes_portable_elevation(
        crate::platform::is_installed(),
        _is_elevate || _is_run_as_system,
        args.first().map(String::as_str),
    ) {
        crate::platform::elevate_or_run_as_system(click_setup, _is_elevate, _is_run_as_system);
        return None;
    }
    // NeoDesk Headless without a command prints how to use it and ends:
    // the service runs the server, never a bare start at the prompt
    #[cfg(feature = "headless")]
    if args.is_empty() {
        println!("{}", crate::headless::USAGE);
        return None;
    }
    if args.is_empty() || crate::common::is_empty_uni_link(&args[0]) {
        #[cfg(target_os = "macos")]
        {
            crate::platform::macos::try_remove_temp_update_dir(None);
        }

        #[cfg(windows)]
        {
            crate::platform::try_remove_temp_update_files();
            hbb_common::config::PeerConfig::preload_peers();
        }
        std::thread::spawn(move || crate::start_server(false, no_server));
        crate::onboard::start_pending();
    } else {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        // Root CLI management commands must talk to the user `--server` main IPC.
        // Example: `sudo rustdesk --option custom-rendezvous-server` should query the
        // user's IPC instead of root's `/tmp/<app>-0/ipc`; `connect()` still limits this
        // routing to empty-postfix main IPC only.
        let _user_main_ipc_scope = if by_administrator() && is_service_settings_command(&args) {
            Some(crate::ipc::UserMainIpcScope::new())
        } else {
            None
        };
        #[cfg(windows)]
        if crate::platform::is_installed() && is_root() && is_service_settings_command(&args) {
            crate::ipc::command::wait_for_server();
        }

        #[cfg(windows)]
        {
            use crate::platform;
            if args[0] == "--uninstall" {
                // The Companion's policy keeps the app on this computer
                // (onboard/companion_policy.rs); an administrator can still
                // run the MSI's msiexec /x
                if crate::onboard::is_installed_companion() && platform::windows::companion_uninstall_blocked() {
                    log::warn!("Removing the app is blocked by the server's policy");
                    return None;
                }
                if let Err(err) = platform::uninstall_me(true) {
                    log::error!("Failed to uninstall: {}", err);
                }
                return None;
            } else if args[0] == "--update" {
                // The elevated updater cannot delete its running verified copy.
                if let Err(err) = platform::schedule_current_verified_update_file_cleanup() {
                    log::warn!("Failed to schedule verified update file cleanup: {}", err);
                }
                if config::is_disable_installation() {
                    return None;
                }

                let text = match crate::platform::prepare_custom_client_update() {
                    Err(e) => {
                        log::error!("Error preparing custom client update: {}", e);
                        "Update failed!".to_string()
                    }
                    Ok(false) => "Update failed!".to_string(),
                    Ok(true) => match platform::update_me(false) {
                        Ok(_) => "Updated successfully!".to_string(),
                        Err(err) => {
                            log::error!("Failed with error: {err}");
                            "Update failed!".to_string()
                        }
                    },
                };
                Toast::new(Toast::POWERSHELL_APP_ID)
                    .title(&config::APP_NAME.read().unwrap())
                    .text1(&translate(text))
                    .sound(Some(Sound::Default))
                    .duration(Duration::Short)
                    .show()
                    .ok();
                return None;
            } else if args[0] == "--after-install" {
                if let Err(err) = platform::run_after_install() {
                    log::error!("Failed to after-install: {}", err);
                }
                return None;
            } else if args[0] == "--before-uninstall" {
                if let Err(err) = platform::run_before_uninstall() {
                    log::error!("Failed to before-uninstall: {}", err);
                }
                return None;
            } else if args[0] == "--silent-install" {
                // Roll-out tools read the exit status of a silent install
                if config::is_disable_installation() {
                    println!("Installing is switched off for this app");
                    std::process::exit(platform::windows::silent_install_status(false, false));
                }
                let (printer_override, debug) = parse_silent_install_args(&args);
                let options = platform::get_silent_install_options(printer_override);
                let res = platform::install_me(options, "".to_owned(), true, debug, firewall_rules);
                let status = platform::windows::silent_install_status(true, res.is_ok());
                let text = match res {
                    Ok(_) => translate("Installation Successful!".to_string()),
                    Err(err) => {
                        println!("Failed with error: {err}");
                        translate("Installation failed!".to_string())
                    }
                };
                Toast::new(Toast::POWERSHELL_APP_ID)
                    .title(&config::APP_NAME.read().unwrap())
                    .text1(&text)
                    .sound(Some(Sound::Default))
                    .duration(Duration::Short)
                    .show()
                    .ok();
                if status != 0 {
                    std::process::exit(status);
                }
                return None;
            } else if args[0] == "--uninstall-cert" {
                #[cfg(windows)]
                hbb_common::allow_err!(crate::platform::windows::uninstall_cert());
                return None;
            } else if args[0] == "--claim-rustdesk-scheme" {
                hbb_common::allow_err!(platform::claim_rustdesk_scheme_for_machine());
                return None;
            } else if args[0] == "--release-rustdesk-scheme" {
                hbb_common::allow_err!(platform::release_rustdesk_scheme_of_machine());
                return None;
            } else if args[0] == "--lift-resource-rules" {
                // The uninstallers run this: the isolation rules of the
                // device's IT go too (response/mod.rs)
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                crate::response::release_offline();
                // The uninstaller: USB storage and optical drives as they
                // were before the server's rules (resource_control)
                crate::resource_control::lift_command(&args[1..]);
                return None;
            } else if args[0] == "--purge-data-protection" {
                // The uninstaller removes the kept Data protection rules and the
                // event queue, from the admin-only place and the profile both
                // (#1464).
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                crate::hbbs_http::data_protection::purge();
                return None;
            } else if args[0] == "--settle-links" {
                // The MSI's install: neodesk:// and the marker font next to
                // the other NeoDesk app (neodesk#812)
                #[cfg(windows)]
                crate::platform::windows::app_links::settle_installed();
                return None;
            } else if args[0] == "--settle-links-leaving" {
                #[cfg(windows)]
                crate::platform::windows::app_links::settle_leaving();
                return None;
            } else if args[0] == "--release-user-uri-schemes" {
                platform::remove_own_user_uri_schemes();
                return None;
            } else if args[0] == "--install-idd" {
                #[cfg(windows)]
                if crate::virtual_display_manager::is_virtual_display_supported() {
                    hbb_common::allow_err!(
                        crate::virtual_display_manager::rustdesk_idd::install_update_driver()
                    );
                }
                return None;
            } else if args[0] == "--portable-service" {
                crate::platform::elevate_or_run_as_system(
                    click_setup,
                    _is_elevate,
                    _is_run_as_system,
                );
                return None;
            } else if args[0] == "--uninstall-amyuni-idd" {
                #[cfg(windows)]
                hbb_common::allow_err!(
                    crate::virtual_display_manager::amyuni_idd::uninstall_driver()
                );
                return None;
            } else if args[0] == "--install-remote-printer" {
                #[cfg(windows)]
                {
                    // The printer of the app's name before the rename goes
                    // first: the two share the driver
                    remove_renamed_app_printer();
                    match remote_printer::install_update_printer(&crate::get_app_name()) {
                        Ok(_) => {
                            log::info!("Remote printer installed/updated successfully");
                        }
                        Err(e) => {
                            log::error!("Failed to install/update the remote printer: {}", e);
                        }
                    }
                }
                return None;
            } else if args[0] == "--uninstall-remote-printer" {
                #[cfg(windows)]
                {
                    remote_printer::uninstall_printer(&crate::get_app_name());
                    remove_renamed_app_printer();
                    log::info!("Remote printer uninstalled");
                }
                return None;
            }
        }
        #[cfg(target_os = "macos")]
        {
            if args[0] == "--update" {
                return finish_macos_update(crate::manual_update::execute_macos_update(&args));
            }
            if args[0] == crate::resource_control::monitors::macos::ARG {
                // The root service reads and changes the screens through
                // this, started in the signed-in session (#707)
                std::process::exit(crate::resource_control::monitors::macos::helper(&args[1..]));
            }
        }
        if args[0] == "--remove" {
            if args.len() == 2 {
                // sleep a while so that process of removed exe exit
                std::thread::sleep(std::time::Duration::from_secs(1));
                std::fs::remove_file(&args[1]).ok();
                return None;
            }
        } else if args[0] == "--uninstall" {
            // Linux only: remove an install no package manager owns (the
            // one-line Companion archive unpacked under /). Windows handles
            // --uninstall in its own block above; macOS and others ignore it.
            #[cfg(target_os = "linux")]
            {
                let purge = args[1..].iter().any(|a| a == "--purge");
                let assume_yes = args[1..].iter().any(|a| a == "--yes" || a == "-y");
                crate::uninstall_linux::run(purge, assume_yes);
            }
            #[cfg(not(target_os = "linux"))]
            return None;
        } else if args[0] == "--tray" {
            if !crate::check_process("--tray", true) {
                crate::tray::start_tray();
            }
            return None;
        } else if args[0] == "--install-service" {
            log::info!("start --install-service");
            // macOS: installs the LaunchDaemon and waits for it, without a
            // password prompt when run as root (an MDM's script). Root also
            // names the server that may manage this Mac:
            // server=... key=... api=...
            #[cfg(target_os = "macos")]
            {
                let managed = match crate::onboard::install_file::from_arguments(&args[1..]) {
                    None => None,
                    Some(_) if !is_root() => cli_refuse(CLI_NEEDS_ADMIN),
                    Some(Err(why)) => cli_refuse(why),
                    Some(Ok(file)) => match crate::onboard::mac_managed_plain(file) {
                        Ok(file) => Some(file),
                        Err(why) => cli_refuse(why),
                    },
                };
                if !crate::platform::macos::install_service_and_wait(managed) {
                    log::error!("The background service was not installed");
                    std::process::exit(1);
                }
            }
            #[cfg(not(target_os = "macos"))]
            crate::platform::install_service();
            return None;
        } else if args[0] == "--start-service" {
            // Home's "Start the service" runs this elevated when the person
            // may not start the service (L486)
            #[cfg(windows)]
            if let Err(err) = crate::platform::windows::start_self_service() {
                log::error!("Failed to start the service: {err}");
            }
            return None;
        } else if args[0] == "--lift-resource-rules" {
            // The uninstallers run this: the isolation rules of the
            // device's IT go too (response/mod.rs)
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            crate::response::release_offline();
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            crate::resource_control::lift_command(&args[1..]);
            return None;
        } else if args[0] == "--remove-fleet-resources" {
            // The uninstallers alone run this, while a service that is only
            // switched off and an install over the app keep the resources
            // (fleet/mod.rs remove_resources_command)
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            crate::fleet::remove_resources_command();
            return None;
        } else if args[0] == "--purge-data-protection" {
            // The uninstaller removes the kept Data protection rules and the
            // event queue, from the admin-only place and the profile both
            // (#1464).
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            crate::hbbs_http::data_protection::purge();
            return None;
        } else if args[0] == "--leave-server" {
            // Root's way back from a managed Desktop on Linux: the file and
            // key go, the service starts without a server (onboard/mod.rs).
            // In the cross-platform chain, not the Windows one, so it runs
            // here before the GUI starts.
            #[cfg(target_os = "linux")]
            crate::onboard::cli_leave_server();
            #[cfg(not(target_os = "linux"))]
            return None;
        } else if args[0] == "--service-key" {
            // Prints the fingerprint of the key the service has now, in the
            // console's form, so an administrator can compare it with the
            // approval without joining again (root_channel.rs).
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                if !is_root() {
                    eprintln!("Run it with sudo: the service's key is root's to read.");
                    std::process::exit(1);
                }
                match crate::root_channel::service_key_fingerprint_now() {
                    Some(fp) => println!(
                        "The service's key fingerprint is {fp}. The console shows the same next to \
                         this computer's approval."
                    ),
                    None => println!(
                        "The service has no key yet; it makes one once a server manages this computer."
                    ),
                }
            }
            return None;
        } else if args[0] == "--uninstall-service" {
            log::info!("start --uninstall-service");
            crate::platform::uninstall_service(false, true);
            return None;
        } else if args[0] == "--service" {
            log::info!("start --service");
            crate::start_os_service();
            return None;
        } else if args[0] == "--server" {
            log::info!("start --server with user {}", crate::username());
            // NeoDesk Headless has no tray: nobody sits at the computer
            #[cfg(target_os = "linux")]
            if !crate::headless::ENABLED {
                hbb_common::allow_err!(crate::platform::check_autostart_config());
                std::process::Command::new("pkill")
                    .arg("-f")
                    .arg(&format!("{} --tray", crate::get_exe_name()))
                    .status()
                    .ok();
                hbb_common::allow_err!(crate::run_me(vec!["--tray"]));
            }
            #[cfg(windows)]
            crate::privacy_mode::restore_reg_connectivity(true, false);
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            {
                crate::start_server(true, false);
            }
            #[cfg(target_os = "macos")]
            {
                let handler = std::thread::spawn(move || crate::start_server(true, false));
                crate::tray::start_tray();
                // prevent server exit when encountering errors from tray
                hbb_common::allow_err!(handler.join());
            }
            return None;
        } else if args[0] == "--release-response" {
            // An administrator of the device releases the block and the
            // isolation of the device's IT (response/mod.rs); the device
            // reports it as released_by local_admin
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            {
                if !(crate::platform::is_installed() && is_root()) {
                    cli_refuse(CLI_NEEDS_ADMIN);
                }
                let answer = match crate::ipc::response_release() {
                    Ok(answer) => answer,
                    // The service doesn't run: release here
                    Err(_) if cfg!(not(windows)) => {
                        if crate::response::release_offline() { "released" } else { "none" }.to_owned()
                    }
                    Err(err) => cli_refuse(&format!("The NeoDesk service did not answer: {err}")),
                };
                match answer.as_str() {
                    "released" => println!("Released: new sessions and the network are open again."),
                    "none" => println!("Nothing was blocked or isolated."),
                    _ => cli_refuse(CLI_NEEDS_ADMIN),
                }
            }
            return None;
        } else if args[0] == "--allow-server" {
            // An administrator allows the server of this computer to use the
            // service's full rights (server_rights.rs)
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                if !by_administrator() {
                    cli_refuse(CLI_NEEDS_ADMIN);
                }
                // The Server page of a Mac names the server its prompt showed
                #[cfg(target_os = "macos")]
                let shown = match args.get(1) {
                    Some(text) => crate::server_rights::Shown::from_text(text),
                    None => crate::server_rights::Shown::of(&crate::ipc::get_options()),
                };
                #[cfg(not(target_os = "macos"))]
                let shown = crate::server_rights::Shown::of(&crate::ipc::get_options());
                // The Server page starts this elevated: the administrator
                // sees here which server it is, in a window that nobody
                // without rights can answer
                #[cfg(windows)]
                let agreed = |hosts: &str, key: &str, confirmed: bool| {
                    if !confirmed {
                        println!("NeoDesk couldn't confirm over HTTPS that this server has this key.");
                    }
                    args.get(1).map(String::as_str) != Some("--ask")
                        || crate::platform::windows::ask_to_allow_server(hosts, key, confirmed, None)
                };
                #[cfg(not(windows))]
                let agreed = |_: &str, _: &str, confirmed: bool| {
                    if !confirmed {
                        println!("NeoDesk couldn't confirm over HTTPS that this server has this key.");
                    }
                    true
                };
                // Only the button of the Server page says so, on a Mac by the server
                use crate::server_rights_audit::Way;
                let from_page = if cfg!(target_os = "macos") {
                    args.len() > 1
                } else {
                    args.iter().any(|arg| arg == FROM_SERVER_PAGE)
                };
                let way = if from_page { Way::ServerPage } else { Way::CommandLine };
                match allow_server(shown, way, agreed) {
                    Ok(true) => {}
                    Ok(false) => std::process::exit(1),
                    Err(err) => cli_refuse(&err),
                }
            }
            return None;
        } else if args[0] == "--clear-unattended-access" {
            // An administrator of the device clears the server's
            // unattended access decision, for a device that left NeoDesk
            // (onboard/unattended_off.rs, #1017); a NeoDesk server's next
            // sealed answer sets it again
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            {
                if !(crate::platform::is_installed() && is_root()) {
                    cli_refuse(CLI_NEEDS_ADMIN);
                }
                let none = crate::ipc::get_options()
                    .get(crate::onboard::unattended_off::OPTION)
                    .map_or(true, |decision| decision.is_empty());
                match crate::ipc::command::hand_over(crate::ipc::command::Change::ClearUnattended) {
                    Ok(_) if none => println!("There was no decision of a server to clear."),
                    Ok(_) => println!("Cleared: the permanent password works as set until a NeoDesk server decides again."),
                    Err(err) => cli_refuse(&err.to_string()),
                }
            }
            return None;
        } else if args[0] == "--unlock-settings" {
            // Unlock with administrator rights: the window starts this
            // elevated with its process ID, and the service lets that
            // window change the locked settings once it sees this process
            // is elevated (neodeskapp/neodesk#439)
            let pid = args.get(1).and_then(|pid| pid.parse::<u32>().ok());
            let unlocked = pid.map_or(false, |pid| {
                matches!(crate::ipc::unlock_process(pid), Ok(true))
            });
            std::process::exit(if unlocked { 0 } else { 1 });
        } else if args[0] == "--import-config" {
            let administrator = args.get(2).map(String::as_str) == Some("--by-administrator");
            if args.len() == 2 || administrator {
                if let Err(refusal) = import_config_command(&args[1], is_root(), administrator) {
                    cli_refuse(refusal);
                }
            }
            return None;
        } else if args[0] == "--password" {
            if is_cli_setting_change_disabled() {
                cli_refuse("Changing settings is turned off for this app.");
            }
            if config::Config::is_disable_change_permanent_password() {
                cli_refuse("Changing the permanent password is turned off.");
            }
            if args.len() != 2 {
                cli_refuse("Add the password: --password <password>");
            }
            if !(crate::platform::is_installed() && is_root()) {
                cli_refuse(CLI_NEEDS_ADMIN);
            }
            if let Some(warning) = cli_password_warning(&args[1]) {
                println!("{warning}");
            }
            cli_hand_over(crate::ipc::command::Change::Password(args[1].to_owned()));
            // The server's decision about unattended access holds over a
            // password set here (#1017)
            // The service's value, as this build reads it: never on
            // NeoDesk Headless (onboard permanent_password_refused)
            let service = crate::ipc::get_options();
            if crate::onboard::unattended_off::permanent_refused_for(
                service
                    .get(crate::onboard::unattended_off::OPTION)
                    .map_or("", String::as_str),
                crate::headless::ENABLED,
            ) {
                println!("{}", crate::onboard::unattended_off::CLI_NOTE);
            }
            return None;
        } else if args[0] == "--set-unlock-pin" {
            if config::Config::is_disable_unlock_pin() {
                cli_refuse("The unlock PIN is turned off.");
            }
            #[cfg(feature = "flutter")]
            {
                if args.len() != 2 {
                    cli_refuse("Add the PIN: --set-unlock-pin <PIN>");
                }
                if !(crate::platform::is_installed() && is_root()) {
                    cli_refuse(CLI_NEEDS_ADMIN);
                }
                match crate::ipc::checked_unlock_pin(args[1].to_owned(), false) {
                    Ok(pin) => cli_hand_over(crate::ipc::command::Change::UnlockPin(pin)),
                    Err(err) => cli_refuse(&err.to_string()),
                }
            }
            return None;
        } else if args[0] == "--get-id" {
            println!("{}", crate::ipc::get_id());
            return None;
        } else if args[0] == "--set-id" {
            if is_cli_setting_change_disabled() {
                cli_refuse("Changing settings is turned off for this app.");
            }
            if config::Config::is_disable_change_id() {
                cli_refuse("Changing the ID is turned off.");
            }
            if args.len() != 2 {
                cli_refuse("Add the new ID: --set-id <ID>");
            }
            if !(crate::platform::is_installed() && is_root()) {
                cli_refuse(CLI_NEEDS_ADMIN);
            }
            let old_id = crate::ipc::get_id();
            let res = crate::ui_interface::change_id_shared(args[1].to_owned(), old_id);
            let text = set_id_result_text(&res, crate::lang::translate);
            if !res.is_empty() {
                cli_refuse(&text);
            }
            println!("{text}");
            return None;
        } else if args[0] == "--config" {
            if args.len() != 2 {
                cli_refuse("Add the configuration string: --config <string>");
            }
            if !(crate::platform::is_installed() && is_root()) {
                cli_refuse(CLI_NEEDS_ADMIN);
            }
            // encrypted string used in renaming exe.
            let name = if args[1].ends_with(".exe") {
                args[1].to_owned()
            } else {
                format!("{}.exe", args[1])
            };
            match crate::custom_server::get_custom_server_from_string(&name) {
                Ok(lic) if !lic.host.is_empty() => {
                    cli_hand_over(crate::ipc::command::Change::Options(vec![
                        ("key".into(), lic.key),
                        ("custom-rendezvous-server".into(), lic.host),
                        ("api-server".into(), lic.api),
                        ("relay-server".into(), lic.relay),
                    ]));
                }
                _ => cli_refuse("This is not a configuration string NeoDesk can read."),
            }
            return None;
        } else if args[0] == "--option" {
            if is_cli_setting_change_disabled() {
                cli_refuse("Changing settings is turned off for this app.");
            }
            if !(crate::platform::is_installed() && is_root()) {
                cli_refuse(CLI_NEEDS_ADMIN);
            }
            if args.len() == 2 {
                let options = crate::ipc::get_options();
                println!("{}", options.get(&args[1]).unwrap_or(&"".to_owned()));
            } else if args.len() == 3 {
                if let Some(refusal) = cli_option_refusal(&crate::ipc::get_options(), &args[1]) {
                    cli_refuse(&refusal);
                }
                cli_hand_over(crate::ipc::command::Change::Options(vec![(
                    args[1].to_owned(),
                    args[2].to_owned(),
                )]));
            } else {
                cli_refuse("Add the option, and a value to set it: --option <name> [<value>]");
            }
            return None;
        } else if args[0] == "--assign" {
            if config::Config::no_register_device() {
                println!("This computer can't be assigned: it doesn't join a server.");
            } else if crate::platform::is_installed() && is_root() {
                let max = args.len() - 1;
                let pos = args.iter().position(|x| x == "--token").unwrap_or(max);
                if pos < max {
                    let token = args[pos + 1].to_owned();
                    let assignments = match crate::cli_assign::assignments(&args) {
                        Ok(list) => list,
                        Err(message) => cli_refuse(&message),
                    };
                    let url = crate::cli_assign::url(
                        &crate::ui_interface::get_api_server(),
                        &crate::ipc::get_id(),
                    );
                    let header = "Authorization: Bearer ".to_owned() + &token;
                    for (kind, value) in assignments {
                        let body = serde_json::json!({ "type": kind, "value": value });
                        // An operator's call, not the computer's: sent as it
                        // is, without the device envelope
                        match crate::common::post_request_with_status_sync(
                            url.clone(),
                            body.to_string(),
                            &header,
                        ) {
                            Ok((200, _)) => {}
                            Ok((status, text)) => {
                                let error = serde_json::from_str::<serde_json::Value>(&text)
                                    .ok()
                                    .and_then(|v| v["error"].as_str().map(str::to_owned))
                                    .unwrap_or(text);
                                cli_refuse(&format!(
                                    "{kind}: the server answered {status}: {error}"
                                ));
                            }
                            Err(err) => cli_refuse(&format!("{kind}: {err}")),
                        }
                    }
                    println!("Done.");
                } else {
                    println!("Add --token <token>.");
                }
            } else {
                println!("Installation and administrative privileges required!");
            }
            return None;
        } else if args[0] == "--deploy" {
            if config::Config::no_register_device() {
                println!("This computer can't be deployed: it doesn't join a server.");
            } else if config::is_outgoing_only() {
                println!("An outgoing-only app can't be deployed.");
            } else if crate::platform::is_installed() && is_root() {
                let max = args.len() - 1;
                let pos = args.iter().position(|x| x == "--token").unwrap_or(max);
                if pos >= max {
                    println!("Add --token <token>.");
                    return None;
                }
                let token = args[pos + 1].to_owned();
                let get_value = |c: &str| {
                    let pos = args.iter().position(|x| x == c).unwrap_or(max);
                    if pos < max {
                        Some(args[pos + 1].to_owned())
                    } else {
                        None
                    }
                };
                // An empty --id (e.g. an unset var) would deploy a blank id; the Android flow guards this too (#15146).
                let new_id = get_value("--id").filter(|s| !s.is_empty());
                match crate::ui_interface::deploy_device(token, new_id) {
                    crate::ui_interface::DeployResult::Ok => {
                        println!("Device deployed.");
                    }
                    crate::ui_interface::DeployResult::NotEnabled => {
                        println!("Server does not require deployment.");
                        std::process::exit(3);
                    }
                    crate::ui_interface::DeployResult::InvalidInput => {
                        println!("Invalid input.");
                        std::process::exit(5);
                    }
                    crate::ui_interface::DeployResult::IdTaken(id) => {
                        println!(
                            "Id `{}` is already used by another machine on the server.",
                            id
                        );
                        std::process::exit(6);
                    }
                    crate::ui_interface::DeployResult::Error(err) => {
                        println!("{}", err);
                        std::process::exit(1);
                    }
                }
            } else {
                println!("Installation and administrative privileges required!");
            }
            return None;
        } else if args[0] == "--check-hwcodec-config" {
            #[cfg(feature = "hwcodec")]
            crate::ipc::hwcodec_process();
            return None;
        } else if args[0] == "--enroll" {
            // NeoDesk Headless: join with an enrollment or rollout token
            #[cfg(any(target_os = "linux", windows))]
            if crate::headless::ENABLED {
                std::process::exit(crate::headless::enroll_command(&args[1..]));
            }
            println!("--enroll is part of NeoDesk Headless");
            return None;
        } else if args[0] == "--file-helper" {
            // NeoDesk Headless: a file session's helper, already running as
            // the shell account (server/file_helper.rs)
            #[cfg(any(target_os = "linux", windows))]
            crate::server::file_helper::run(&args[1..]);
            return None;
        } else if args[0] == "--terminal-helper" {
            // Terminal helper process - runs as user to create ConPTY
            // This is needed because ConPTY has compatibility issues with CreateProcessAsUserW
            #[cfg(target_os = "windows")]
            {
                let helper_args: Vec<String> = args[1..].to_vec();
                if let Err(e) = crate::server::terminal_helper::run_terminal_helper(&helper_args) {
                    log::error!("Terminal helper failed: {}", e);
                }
            }
            return None;
        } else if args[0] == "--cm" {
            // call connection manager to establish connections
            // meanwhile, return true to call flutter window to show control panel
            crate::ui_interface::start_option_status_sync();
        } else if args[0] == "--whiteboard" {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                crate::whiteboard::run();
            }
            return None;
        } else if args[0] == "-gtk-sudo" {
            // rustdesk service kill `rustdesk --` processes
            #[cfg(target_os = "linux")]
            if args.len() > 2 {
                crate::platform::gtk_sudo::exec();
            }
            return None;
        }
    }
    //_async_logger_holder.map(|x| x.flush());
    go_on(args, flutter_args)
}

/// The commands of [`core_main`]: the program ends once their work is done. The
/// installers and uninstallers wait for that.
const COMMANDS: &[&str] = &[
    "--after-install",
    "--allow-server",
    "--assign",
    "--before-uninstall",
    "--build-date",
    "--check-hwcodec-config",
    "--claim-rustdesk-scheme",
    "--clear-unattended-access",
    "--config",
    "--deploy",
    "--enroll",
    "--file-helper",
    "--get-id",
    "--import-config",
    "--install-idd",
    "--install-remote-printer",
    "--install-service",
    "--leave-server",
    "--lift-resource-rules",
    "--option",
    "--password",
    "--portable-service",
    "--purge-data-protection",
    "--release-response",
    "--release-rustdesk-scheme",
    "--release-user-uri-schemes",
    "--remove",
    "--remove-fleet-resources",
    "--server",
    "--service",
    "--service-key",
    "--set-id",
    "--set-unlock-pin",
    "--settle-links",
    "--settle-links-leaving",
    "--silent-install",
    "--start-service",
    "--terminal-helper",
    "--tray",
    "--uninstall",
    "--uninstall-amyuni-idd",
    "--uninstall-cert",
    "--uninstall-remote-printer",
    "--uninstall-service",
    "--unlock-settings",
    "--update",
    "--version",
    "--whiteboard",
    "-gtk-sudo",
];

/// The options after which the app starts all the same.
#[cfg(test)]
const STARTS_THE_APP: &[&str] = &["--cm"];

/// Whether the program ends after the work for its first argument.
fn ends_after(option: &str) -> bool {
    COMMANDS.contains(&option)
}

/// What comes after the work for `args`: the end for a command, else the app.
/// The only way from [`core_main`]'s commands into the app, so one whose branch
/// doesn't return ends here.
fn go_on(
    args: Vec<String>,
    #[cfg_attr(not(feature = "flutter"), allow(unused_variables))] flutter_args: Vec<String>,
) -> Option<CoreMainAction> {
    if args.first().is_some_and(|option| ends_after(option)) {
        return None;
    }
    #[cfg(windows)]
    if !crate::onboard::is_quick_support() {
        crate::platform::ensure_user_uri_schemes();
    }
    #[cfg(target_os = "macos")]
    crate::platform::macos::ensure_marker_font();
    #[cfg(feature = "headless")]
    {
        println!("{}", crate::headless::USAGE);
        return None;
    }
    #[cfg(feature = "flutter")]
    return Some(CoreMainAction::StartUi(flutter_args));
    #[cfg(not(feature = "flutter"))]
    return Some(CoreMainAction::StartUi(args));
}

/// `--import-config <path>`, which an install runs once as the service
/// (LocalSystem) on Windows. It writes the config files of the account that
/// runs it. Like `--option` and `--config` it needs administrator rights,
/// so it can't stand in for the settings the Server and Security pages
/// keep under Unlock.
/// `administrator`: the settings are those of an administrator's account.
fn import_config_command(path: &str, is_root: bool, administrator: bool) -> Result<(), &'static str> {
    if !is_root {
        return Err(CLI_NEEDS_ADMIN);
    }
    release_for_import();
    let path = std::path::Path::new(path);
    let filepath = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap().join(path)
    };
    import_config(&filepath.to_string_lossy(), administrator);
    Ok(())
}

/// A new configuration can change the servers: an administrator's import
/// releases the block and the isolation of the device's IT first.
pub(crate) fn release_for_import() {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if crate::ipc::response_release().is_err() {
        crate::response::release_offline();
    }
}

/// `--import-config`, run as the service by an install, or by the service
/// itself (platform/windows.rs take_over_settings): see
/// [`config::Config::import_profile`].
pub(crate) fn import_config(path: &str, administrator: bool) {
    log::info!("import config from {path:?}");
    let outcome = config::Config::import_profile(std::path::Path::new(path));
    log::info!("import config: {outcome:?}");
    // Before anything here reads the settings that were taken over
    if matches!(outcome, config::ProfileImport::Imported { config2: true, .. }) && !administrator {
        if let Err(err) = crate::ipc::leave_imported_pin() {
            log::error!("The unlock PIN of the profile can't be taken out of the settings file: {err}");
            config::Config::set_unlock_pin("");
        }
    }
    if outcome != config::ProfileImport::KeptServiceConfig {
        let taken = matches!(outcome, config::ProfileImport::Imported { config2: true, .. });
        crate::server_rights::note_import(administrator, taken);
    }
    // A run before the install sealed requests with the profile's key; the
    // service that holds that key now continues above its numbers, or the
    // server reads its heartbeats as replays until it catches up
    crate::telemetry::carry_sequence_from_profile(std::path::Path::new(path));
    // The service's config takes the server of Desktop's install-time file
    // before the service starts, also over a kept config: the window the
    // install starts then sees it (neodeskapp/neodesk#437)
    #[cfg(windows)]
    crate::onboard::companion::apply_server_preset();
}

/// invoke a new connection
///
/// [Note]
/// this is for invoke new connection from dbus.
/// If it returns [`None`], then the process will terminate, and flutter gui will not be started.
/// If it returns [`Some`], then the process will continue, and flutter gui will be started.
#[cfg(feature = "flutter")]
fn core_main_invoke_new_connection(mut args: std::env::Args) -> Option<Vec<String>> {
    let mut authority = None;
    let mut id = None;
    let mut param_array = vec![];
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--connect" | "--play" | "--file-transfer" | "--view-camera" | "--port-forward"
            | "--terminal" | "--rdp" => {
                authority = Some((&arg.to_string()[2..]).to_owned());
                id = args.next();
            }
            "--password" => {
                if let Some(password) = args.next() {
                    param_array.push(format!("password={password}"));
                }
            }
            "--relay" => {
                param_array.push(format!("relay=true"));
            }
            // inner
            "--switch_uuid" => {
                if let Some(switch_uuid) = args.next() {
                    param_array.push(format!("switch_uuid={switch_uuid}"));
                }
            }
            _ => {}
        }
    }
    let mut uni_links = Default::default();
    if let Some(authority) = authority {
        if let Some(mut id) = id {
            let app_name = crate::get_app_name();
            let ext = format!(".{}", app_name.to_lowercase());
            if id.ends_with(&ext) {
                id = id.replace(&ext, "");
            }
            let params = param_array.join("&");
            let params_flag = if params.is_empty() { "" } else { "?" };
            uni_links = format!(
                "{}{}/{}{}{}",
                crate::get_uri_prefix(),
                authority,
                id,
                params_flag,
                params
            );
        }
    }
    if uni_links.is_empty() {
        return None;
    }

    #[cfg(target_os = "linux")]
    return try_send_by_dbus(uni_links);

    #[cfg(windows)]
    {
        use winapi::um::winuser::WM_USER;
        let res = crate::platform::send_message_to_hnwd(
            &crate::platform::FLUTTER_RUNNER_WIN32_WINDOW_CLASS,
            &crate::get_app_name(),
            (WM_USER + 2) as _, // referred from unilinks desktop pub
            uni_links.as_str(),
            false,
        );
        return if res { None } else { Some(Vec::new()) };
    }
    #[cfg(target_os = "macos")]
    {
        return if let Err(_) = crate::ipc::send_url_scheme(uni_links) {
            Some(Vec::new())
        } else {
            None
        };
    }
}

#[cfg(all(target_os = "linux", feature = "flutter"))]
fn try_send_by_dbus(uni_links: String) -> Option<Vec<String>> {
    use crate::dbus::invoke_new_connection;

    match invoke_new_connection(uni_links) {
        Ok(()) => {
            return None;
        }
        Err(err) => {
            log::error!("{}", err.as_ref());
            // return Some to invoke this url by self
            return Some(Vec::new());
        }
    }
}

/// Whether this process keeps the device's secrets: its key pair, the
/// stored permanent password and the 2FA secret (L442). Once the client is
/// installed, the service's processes (LocalSystem) hold them, and the
/// person's processes ask them for the public key, for proofs and for
/// whether a password or 2FA is set. A quick support process keeps its own
/// throwaway identity, and a client without an installed service (portable,
/// outgoing only) runs the server itself.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn holds_device_secrets() -> bool {
    crate::onboard::is_quick_support()
        || config::is_outgoing_only()
        || crate::platform::is_root()
        || !has_service()
}

/// Whether the client is installed with its service, which also keeps what an
/// administrator decides (server_rights.rs). A Mac's app has none before its
/// background service is installed.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) fn has_service() -> bool {
    #[cfg(target_os = "macos")]
    return crate::platform::is_installed() && crate::platform::macos::is_installed_daemon(false);
    #[cfg(target_os = "linux")]
    return crate::platform::linux::has_installed_service();
    #[cfg(windows)]
    return crate::platform::is_installed();
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn is_root() -> bool {
    #[cfg(windows)]
    {
        return crate::platform::is_elevated(None).unwrap_or_default()
            || crate::platform::is_root();
    }
    #[allow(unreachable_code)]
    crate::platform::is_root()
}

/// Whether an administrator gives this command: with administrator rights
/// where NeoDesk is installed, and as root for NeoDesk Headless on Linux
/// wherever the program lies, as in a container that holds nothing else.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn by_administrator() -> bool {
    #[cfg(test)]
    if TEST_ADMINISTRATOR.with(|cell| cell.get()) {
        return true;
    }
    is_administrators(
        is_root(),
        crate::platform::is_installed(),
        cfg!(target_os = "linux") && crate::headless::ENABLED,
    )
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn is_administrators(root: bool, installed: bool, headless: bool) -> bool {
    root && (installed || headless)
}

#[cfg(test)]
thread_local! {
    static TEST_ADMINISTRATOR: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Has an administrator give the commands of this thread's test, until the guard
/// drops.
#[cfg(test)]
pub(crate) fn test_administrator() -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_ADMINISTRATOR.with(|cell| cell.set(false));
        }
    }
    TEST_ADMINISTRATOR.with(|cell| cell.set(true));
    Reset
}

/// Whether an administrator's command reads or changes the settings of the
/// service.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn is_service_settings_command(args: &[String]) -> bool {
    matches!(
        args.first().map(String::as_str),
        Some("--password")
            | Some("--set-unlock-pin")
            | Some("--unlock-settings")
            | Some("--get-id")
            | Some("--set-id")
            | Some("--config")
            | Some("--option")
            | Some("--assign")
            | Some("--deploy")
            | Some("--clear-unattended-access")
            | Some("--allow-server")
            | Some("--leave-server")
    )
}

/// The commands that write the service's own config from the command line, so
/// a root one must read and write root's own home, not a borrowed one. It is
/// the settings commands plus `--join` and `--import-config`, which also reach
/// the config through hand_over and fall to the file. It is its own list, not
/// `is_service_settings_command`, which also drives the IPC scope and the
/// installed-and-root check that these two do not take.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn needs_root_service_home(args: &[String]) -> bool {
    is_service_settings_command(args)
        || matches!(
            args.first().map(String::as_str),
            Some("--join") | Some("--import-config")
        )
}

/// Whether this process reads and writes the service's own root home instead of
/// a borrowed one (a sudo that kept the person's HOME): only root, only a
/// command that saves the service's settings, and only with the service
/// installed to keep them. A fresh Mac runs the console's `sudo sh` join before
/// any service, and there the person's own file is the right one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn uses_root_service_home(root: bool, args: &[String], service_installed: bool) -> bool {
    root && service_installed && needs_root_service_home(args)
}

/// Whether a root command uses the service's own root home even without the
/// service installed: `--lift-resource-rules`, `--remove-fleet-resources` and
/// `--release-response` run during a removal, after the prerm has taken the
/// service away, and `--uninstall` does the same in its own process. They must
/// still read the service's state and write its logs in root's own home, not a
/// borrowed one. [`uses_root_service_home`] can't cover them, as it needs the
/// service to still be there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn uses_root_home_always(root: bool, args: &[String]) -> bool {
    root && matches!(
        args.first().map(String::as_str),
        Some("--lift-resource-rules")
            | Some("--remove-fleet-resources")
            | Some("--release-response")
            | Some("--uninstall")
    )
}

/// The warning `--password` prints for a password shorter than the Set
/// Password dialog takes. The command line still sets it: deployment
/// scripts written before the minimum keep working.
fn cli_password_warning(password: &str) -> Option<String> {
    if config::is_permanent_password_long_enough(password) {
        return None;
    }
    Some(format!(
        "Warning: the password is shorter than {} characters. It is set anyway, but the Set Password dialog asks for at least {}.",
        config::PERMANENT_PASSWORD_MIN_LEN,
        config::PERMANENT_PASSWORD_MIN_LEN
    ))
}

const CLI_NEEDS_ADMIN: &str = "Installation and administrative privileges required!";

/// Ends a settings command that changed nothing: says why and exits with 1,
/// so a deployment script sees that it failed.
fn cli_refuse(message: &str) -> ! {
    println!("{message}");
    std::process::exit(1);
}

/// Behind `--allow-server --ask` when the Server page's button starts it.
pub(crate) const FROM_SERVER_PAGE: &str = "--from-server-page";

/// Shows an administrator the server in `shown` with its key, and allows it
/// when `agreed` says so for its hosts, its key and whether it proved the key.
/// Err says why it can't be allowed.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn allow_server(
    shown: Option<crate::server_rights::Shown>,
    way: crate::server_rights_audit::Way,
    agreed: impl FnOnce(&str, &str, bool) -> bool,
) -> Result<bool, String> {
    let (shown, hosts) = shown
        .and_then(|shown| shown.hosts().map(|hosts| (shown, hosts)))
        .ok_or("This computer has no server to allow, or its address or key isn't a plain one. Check the server's address and key first.")?;
    let confirmed = shown.confirmed();
    println!("Server: {hosts}\nKey: {}", shown.key);
    if !agreed(&hosts, &shown.key, confirmed) {
        return Ok(false);
    }
    let by = crate::server_rights_audit::By::this_process(way);
    crate::ipc::command::hand_over(crate::ipc::command::Change::AllowServer(by.beside(&shown.to_text())))
        .map_err(|err| err.to_string())?;
    println!("{}", if crate::onboard::works_as_person() {
        "Allowed. The server may run tasks on this computer as the person who is signed in, and set its password and settings."
    } else {
        "Allowed. This server may run tasks with full rights on this computer."
    });
    Ok(true)
}

/// Hands a change to what runs or writes the file (ipc/command.rs), and says
/// which of the two; ends the command when neither has the change.
fn cli_hand_over(change: crate::ipc::command::Change) {
    match crate::ipc::command::hand_over(change) {
        Ok(crate::ipc::command::Taken::Running) => println!("Done."),
        Ok(crate::ipc::command::Taken::File) => {
            println!("Saved. The NeoDesk service isn't running and takes it at its next start.")
        }
        Err(err) => cli_refuse(&err.to_string()),
    }
}

/// Why `--option <key> <value>` changes nothing, by the service's
/// `options`: the server's strategy manages `key` (A267), and the service
/// keeps the server's value whatever it is sent.
fn cli_option_refusal(
    options: &std::collections::HashMap<String, String>,
    key: &str,
) -> Option<String> {
    crate::hbbs_http::sync::is_server_managed(options, key).then(|| {
        format!("{key} is managed by the server of this computer and keeps the server's value.")
    })
}

#[inline]
fn is_cli_setting_change_disabled() -> bool {
    let option = config::keys::OPTION_ALLOW_COMMAND_LINE_SETTINGS_WHEN_SETTINGS_DISABLED;
    let allow_command_line_settings =
        config::option2bool(option, &crate::get_builtin_option(option));
    config::is_disable_settings() && !allow_command_line_settings
}

#[cfg(windows)]
fn parse_silent_install_args(args: &[String]) -> (Option<bool>, bool) {
    let mut printer_override = None;
    let mut debug = false;

    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "printer=1" => printer_override = Some(true),
            "printer=0" => printer_override = Some(false),
            "debug" => debug = true,
            _ => {}
        }
    }

    (printer_override, debug)
}

/// What `--set-id` prints for a result of change_id_shared: "Done." for
/// none, else the result's words, since some results are language keys
/// ("server_not_support") that would show as they are.
fn set_id_result_text(res: &str, translate: impl Fn(String) -> String) -> String {
    if res.is_empty() {
        "Done.".to_owned()
    } else {
        translate(res.to_owned())
    }
}

/// Whether a start with `args` opens the app's window. A click on the app
/// while its agent runs reaches the agent, which starts the window with one
/// empty argument (handle_url_scheme("")).
#[cfg(any(target_os = "macos", test))]
fn opens_the_window(args: &[String]) -> bool {
    args.iter().all(String::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_through_the_agent_opens_the_window() {
        assert!(opens_the_window(&args(&[])));
        assert!(opens_the_window(&args(&[""])));
        assert!(!opens_the_window(&args(&["--server"])));
        assert!(!opens_the_window(&args(&["neodesk://settings"])));
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// The uninstallers wait for these. One that went on into the app would hold
    /// the removal until somebody ends it.
    #[test]
    fn a_command_ends_and_never_starts_the_app() {
        for command in COMMANDS {
            assert!(go_on(args(&[command]), args(&[])).is_none(), "{command}");
            assert!(go_on(args(&[command, "more"]), args(&[])).is_none(), "{command} more");
        }
        // Headless has no app
        #[cfg(all(target_os = "linux", not(feature = "headless")))]
        for starts in [&[][..], STARTS_THE_APP, &["--install"]] {
            assert!(matches!(go_on(args(starts), args(&[])), Some(CoreMainAction::StartUi(_))), "{starts:?}");
        }
    }

    /// Whoever adds an option says whether the program ends after it.
    #[test]
    fn every_option_of_core_main_says_whether_it_ends() {
        let source = include_str!("core_main.rs").replace("\r\n", "\n");
        let start = source.find("pub fn core_main()").unwrap();
        let dispatch = &source[start..start + source[start..].find("\n}\n").unwrap()];
        let options: Vec<_> = dispatch.split("args[0] == \"").skip(1).filter_map(|rest| rest.split('"').next()).collect();
        assert!(options.contains(&"--remove-fleet-resources") && options.contains(&"--cm"));
        for option in &options {
            assert_ne!(ends_after(option), STARTS_THE_APP.contains(option), "{option}");
        }
        for command in COMMANDS {
            assert!(options.contains(command), "core_main has no {command}");
        }
    }

    /// What the packages, the MSI and the Mac's uninstaller run ends.
    #[test]
    fn the_installers_run_only_commands_that_end() {
        fn files(folder: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    files(&path, found);
                } else {
                    found.push(path);
                }
            }
        }
        // They end before the commands: platform/settings_import.rs
        const EARLIER: &[&str] = &["--new-install", "--take-settings"];
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut found = Vec::new();
        files(&root.join("res"), &mut found);
        files(&root.join("packaging/headless/windows"), &mut found);
        files(&root.join("src/platform/privileges_scripts"), &mut found);
        let mut seen = Vec::new();
        for path in found {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for call in ["/usr/bin/neodesk --", "ExeCommand=\"--", "\\\"$program\\\" --", "& $exe --"] {
                for rest in text.split(call).skip(1) {
                    let name = rest.split(|c: char| !c.is_ascii_lowercase() && c != '-').next().unwrap_or_default();
                    let option = format!("--{name}");
                    assert!(ends_after(&option) || EARLIER.contains(&option.as_str()), "{}: {option}", path.display());
                    seen.push(option);
                }
            }
        }
        for option in ["--remove-fleet-resources", "--lift-resource-rules", "--purge-data-protection", "--settle-links"] {
            assert!(seen.iter().any(|one| one == option), "no installer runs {option}");
        }
    }

    /// Root is the administrator of an installed client, and of NeoDesk
    /// Headless without an install too. Nobody else is, and root isn't for
    /// another build that isn't installed.
    #[test]
    fn root_is_the_administrator_of_headless_without_an_install() {
        assert!(is_administrators(true, true, false));
        assert!(is_administrators(true, false, true));
        assert!(!is_administrators(true, false, false));
        for (installed, headless) in [(true, false), (false, true), (true, true), (false, false)] {
            assert!(!is_administrators(false, installed, headless), "{installed} {headless}");
        }
    }

    /// `--option allow-auto-update N` on a computer whose server manages it
    /// printed nothing and ended with 0, while the service kept the
    /// server's value.
    #[test]
    fn option_says_when_the_server_manages_it() {
        let options: std::collections::HashMap<String, String> = [
            ("nd-server-managed", "allow-auto-update"),
            ("allow-auto-update", "Y"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        assert_eq!(
            cli_option_refusal(&options, "allow-auto-update").as_deref(),
            Some("allow-auto-update is managed by the server of this computer and keeps the server's value.")
        );
        assert_eq!(cli_option_refusal(&options, "update-channel"), None);
        assert_eq!(cli_option_refusal(&options, "enable-keyboard"), None);
        assert_eq!(
            cli_option_refusal(&std::collections::HashMap::new(), "allow-auto-update"),
            None
        );
    }

    #[test]
    fn set_id_prints_words_not_language_keys() {
        let en = |key: String| crate::lang::translate_locale(key, "en");
        assert_eq!(set_id_result_text("", en), "Done.");
        assert_eq!(
            set_id_result_text("server_not_support", en),
            "Not yet supported by the server"
        );
        assert_eq!(
            set_id_result_text("Failed to connect to rendezvous server", en),
            "Can't reach the ID server"
        );
    }

    // An installed computer's settings commands need administrator rights;
    // --import-config refused nobody and wrote the caller's config (#436)
    #[test]
    fn import_config_needs_administrator_rights() {
        let profile = std::env::temp_dir().join("neodesk-import-config-test.toml");
        std::fs::write(&profile, "").unwrap();
        let path = profile.to_string_lossy();
        assert_eq!(import_config_command(&path, false, true), Err(CLI_NEEDS_ADMIN));
        // An empty profile changes nothing, so the test runs it as the
        // service would
        assert_eq!(import_config_command(&path, true, false), Ok(()));
        std::fs::remove_file(&profile).ok();
    }

    // A deployment script's short password is set with a warning, not
    // refused
    #[test]
    fn cli_password_warns_about_a_short_password_only() {
        let warning = cli_password_warning("1234567").expect("a warning for 7 characters");
        assert!(warning.contains("shorter than 8 characters"), "{warning}");
        assert!(warning.contains("set anyway"), "{warning}");
        assert_eq!(cli_password_warning("12345678"), None);
        assert_eq!(cli_password_warning("a long deployment password"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn user_main_ipc_scope_cli_command_matches_management_commands_only() {
        for command in [
            "--password",
            "--set-unlock-pin",
            "--unlock-settings",
            "--get-id",
            "--set-id",
            "--config",
            "--option",
            "--assign",
            "--deploy",
            "--allow-server",
            "--leave-server",
        ] {
            assert!(is_service_settings_command(&args(&[command])));
        }

        for command in [
            "--service",
            "--server",
            "--tray",
            "--cm",
            "--check-hwcodec-config",
            "--connect",
            "--service-key",
        ] {
            assert!(!is_service_settings_command(&args(&[command])));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn root_uses_the_service_home_only_with_a_service_installed() {
        let settings = args(&["--option"]); // saves the service's settings
        let other = args(&["--connect"]); // not a settings command
        // Root, a settings command, service installed: root's own home.
        assert!(uses_root_service_home(true, &settings, true));
        // No service yet (a fresh Mac's `sudo sh` join): the borrowed home stays.
        assert!(!uses_root_service_home(true, &settings, false));
        // A command that doesn't save the service's settings never does.
        assert!(!uses_root_service_home(true, &other, true));
        // Not root never does.
        assert!(!uses_root_service_home(false, &settings, true));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn lift_and_release_use_root_home_even_without_the_service() {
        let lift = args(&["--lift-resource-rules"]);
        let release = args(&["--release-response"]);
        let other = args(&["--connect"]);
        // They run during a removal, after the service is gone, and still use
        // root's own home.
        assert!(uses_root_home_always(true, &lift));
        assert!(uses_root_home_always(true, &release));
        for command in ["--remove-fleet-resources", "--uninstall"] {
            assert!(uses_root_home_always(true, &args(&[command])), "{command}");
        }
        // Not as a normal account, and not for another command.
        assert!(!uses_root_home_always(false, &lift));
        assert!(!uses_root_home_always(true, &other));
        // Without this path a sudo -E removal would borrow the person's home,
        // because uses_root_service_home needs the service installed.
        assert!(!uses_root_service_home(true, &lift, false));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_manual_update_result_preserves_failure() {
        let failure =
            finish_macos_update(Err(hbb_common::anyhow::anyhow!("administrator canceled")))
                .expect("failure action");

        match failure {
            CoreMainAction::ExitFailure(err) => {
                assert_eq!("administrator canceled", err.to_string());
            }
            CoreMainAction::StartUi(_) => panic!("update failure started the UI"),
        }
        assert!(finish_macos_update(Ok(())).is_none());
    }
}

/// Removes the remote printer of the app's name before the rename
/// ("NeoDesk Client Printer"), which an update under the new name leaves.
#[cfg(windows)]
fn remove_renamed_app_printer() {
    let Some(old) = hbb_common::config::app_rename::old_app_name(&crate::get_app_name()) else {
        return;
    };
    if remote_printer::is_rd_printer_installed(old).unwrap_or(false) {
        remote_printer::uninstall_printer(old);
        log::info!("Removed the remote printer of {old}");
    }
}

/// Check if the executable is a quick support version.
/// Note: This function must be kept in sync with `libs/portable/src/main.rs`.
#[cfg(windows)]
#[inline]
fn is_quick_support_exe(exe: &str) -> bool {
    let exe = exe.to_lowercase();
    exe.contains("-qs-") || exe.contains("-qs.exe") || exe.contains("_qs.exe")
}
