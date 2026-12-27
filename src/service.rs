use librustdesk::*;

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    // launchd starts the service through this, and the app in each session
    // through the next one. Nothing before them: they only become it
    if let [_, start, service] = args.as_slice() {
        if start == "--start" {
            std::process::exit(librustdesk::platform::macos::run_starter(service));
        }
    }
    if args.get(1).map(String::as_str) == Some("--agent") {
        std::process::exit(librustdesk::platform::macos::run_agent());
    }
    // The install takes over a person's profile, before anything reads it
    if let [_, take, key, settings, new @ ..] = args.as_slice() {
        let new_install = matches!(new, [new] if new == "--new-install");
        if take == "--take-settings" && (new.is_empty() || new_install) {
            let [key, settings] = [key, settings].map(std::path::Path::new);
            if let Err(err) = librustdesk::platform::settings_import::take(key, settings, new_install) {
                eprintln!("Failed to take over the settings: {err}");
                std::process::exit(1);
            }
            std::process::exit(0);
        }
    }
    // The monitor rule's screen helper, which the root service starts in
    // the person's session
    if let Some(code) = librustdesk::resource_screens(&args[1..]) {
        std::process::exit(code);
    }
    // The screen lock, which the root service starts there too
    if args.get(1).map(String::as_str) == Some(librustdesk::platform::macos::LOCK_SESSION_ARG) {
        std::process::exit(librustdesk::platform::macos::lock_session_helper());
    }
    // A session while nobody is signed in, which the app at the login window
    // starts, and its file helper once root's rights are gone
    if args.get(1).map(String::as_str) == Some(librustdesk::platform::macos::as_account::ARG) {
        std::process::exit(librustdesk::platform::macos::as_account::run(&args[2..]));
    }
    if args.get(1).map(String::as_str) == Some(librustdesk::platform::macos::as_account::FILES_ARG) {
        librustdesk::platform::macos::as_account::run_files(&args[2..]);
        return;
    }
    crate::common::init_crypto();
    crate::common::load_custom_client();
    if args.len() > 1 && args[1] == "--write-plists" {
        if let Err(e) = librustdesk::platform::write_plists() {
            eprintln!("Failed to write plists: {}", e);
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    if args.len() > 1 && args[1] == "--write-own-plists" {
        if let Err(e) = librustdesk::platform::macos::write_own_plists() {
            eprintln!("Failed to write plists: {}", e);
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    hbb_common::init_log(false, "service");
    crate::start_os_service();
}
