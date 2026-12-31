// https://developer.apple.com/documentation/appkit/nscursor
// https://github.com/servo/core-foundation-rs
// https://github.com/rust-windowing/winit

pub mod app_link;
mod bundle_layout;
mod console_lock;
pub mod job_names;
mod leftover_mount;
mod managed_file;
pub mod peer_code;
mod renamed_bundle;
mod run_copy;
pub mod as_account;
mod session_mark;
mod sign_in_allowed;
pub mod service_copy;
mod update_temp;
mod verified_dmg;

#[cfg(test)]
#[path = "macos/verified_dmg_tests.rs"]
mod verified_dmg_tests;

use super::{validate_install_app_name, CursorData, ResultType};
use cocoa::{
    appkit::{NSApp, NSApplication, NSApplicationActivationPolicy::*},
    base::{id, nil, BOOL, NO, YES},
    foundation::{NSDictionary, NSPoint, NSSize, NSString},
};
use core_foundation::{
    array::{CFArrayGetCount, CFArrayGetValueAtIndex},
    dictionary::CFDictionaryRef,
    string::CFStringRef,
};
use core_graphics::{
    display::{kCGNullWindowID, kCGWindowListOptionOnScreenOnly, CGWindowListCopyWindowInfo},
    window::{kCGWindowName, kCGWindowOwnerPID},
};
use hbb_common::{
    anyhow::anyhow,
    bail, log,
    message_proto::{DisplayInfo, Resolution},
    sysinfo::{Pid, Process, ProcessRefreshKind, System},
};
use include_dir::{include_dir, Dir};
use objc::rc::autoreleasepool;
use objc::{class, msg_send, sel, sel_impl};
use scrap::{libc::c_void, quartz::ffi::*};
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};
pub use run_copy::{app_is_there, holds_updates, needs_install as service_needs_install, run_agent, run_starter};
pub use update_temp::try_remove_temp_update_dir;
pub use verified_dmg::unmount_leftover_images;
use verified_dmg::{
    copy_and_verify_dmg_file, extract_dmg_inner, verified_dmg_path, verify_stored_dmg,
    VerifiedDmg,
};

// macOS boolean_t is defined as `int` in <mach/boolean.h>
type BooleanT = hbb_common::libc::c_int;

static PRIVILEGES_SCRIPTS_DIR: Dir =
    include_dir!("$CARGO_MANIFEST_DIR/src/platform/privileges_scripts");
static mut LATEST_SEED: i32 = 0;
const UPDATE_CLEANUP_FAILED_AFTER_COMMIT: &str = "UPDATE_CLEANUP_FAILED_AFTER_COMMIT";
const UPDATE_DMG_FALLBACK: &str = "UPDATE_DMG_FALLBACK";
// Keep the app-only and launchd transactions on the same attach and eject commands.
const PRIVILEGED_DMG_TOOLS: &str = r#"
    set detach_dmg to "/usr/bin/hdiutil detach \"$dmg_mount\" -force >/dev/null"
    set attach_dmg to "/usr/bin/hdiutil attach -readonly -nobrowse -mountpoint \"$dmg_mount\" \"$verified_dmg\" >/dev/null"
    if expected_sha256 is not "" then
        -- macOS 27.0 deprecates hdiutil; this is not diskutil's minimum supported version.
        -- Source: hdiutil(1), WHAT'S NEW: https://keith.github.io/xcode-man-pages/hdiutil.1.html
        set hdiutil_deprecated_macos_version to 27
        set macos_major to do shell script "set -e; macos_version=$(/usr/bin/sw_vers -productVersion); printf '%s' \"${macos_version%%.*}\""
        if (macos_major as integer) >= hdiutil_deprecated_macos_version then
            -- Preserve command-not-found status despite the parent shell's set -e.
            set detach_dmg to "( set +e; if /usr/sbin/diskutil eject force \"$dmg_mount\" >/dev/null; then exit 0; else detach_status=$?; fi; command_not_found=127; if [ \"$detach_status\" -eq \"$command_not_found\" ] && [ ! -e /usr/sbin/diskutil ]; then echo 'UPDATE_DMG_FALLBACK'; " & detach_dmg & "; else exit \"$detach_status\"; fi )"
            set attach_dmg to "( set +e; if /usr/sbin/diskutil image attach --readOnly --nobrowse --mountPoint \"$dmg_mount\" \"$verified_dmg\" >/dev/null; then exit 0; else attach_status=$?; fi; command_not_found=127; if [ \"$attach_status\" -eq \"$command_not_found\" ] && [ ! -e /usr/sbin/diskutil ]; then echo 'UPDATE_DMG_FALLBACK'; " & attach_dmg & "; else exit \"$attach_status\"; fi )"
        end if
    end if
    set validate_candidate to "validate_candidate() { for part in \"$1\" \"$1/Contents\" \"$1/Contents/MacOS\"; do if [ -L \"$part\" ] || [ ! -d \"$part\" ]; then echo \"Update app has no directory of its own at $part\" >&2; return 1; fi; done; for part in \"$1/Contents/Info.plist\" \"$1/Contents/MacOS/\"" & quoted form of expected_app_name & "; do if [ -L \"$part\" ] || [ ! -f \"$part\" ]; then echo \"Update app has no file of its own at $part\" >&2; return 1; fi; done; if [ -L \"$1/Contents/MacOS/service\" ]; then echo 'Update app service is a link' >&2; return 1; fi; candidate_executable=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' \"$1/Contents/Info.plist\") || return 1; if [ \"$candidate_executable\" != " & quoted form of expected_app_name & " ]; then echo 'Update app is another product' >&2; return 1; fi; candidate_bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' \"$1/Contents/Info.plist\") || return 1; if [ -z \"$expected_bundle_id\" ] || [ \"$candidate_bundle_id\" != \"$expected_bundle_id\" ]; then echo 'Update app bundle identifier mismatch' >&2; return 1; fi; };"
    -- signer: what the installed app is signed with, as codesign takes it, or nothing
    set check_signer to "signer=" & quoted form of signer & "; if [ -n \"$signer\" ] && ! /usr/bin/codesign --verify --deep --strict -R \"$signer\" \"$verified_app\" >&2; then echo 'The update is not signed by the maker of the installed app' >&2; exit 1; fi; if [ -n \"$signer\" ]; then " & ND_SERVICE_CHECK & " fi;"
    set cleanup_verified to "if [ \"${dmg_attached:-0}\" -eq 1 ]; then " & detach_dmg & " || cleanup_status=1; fi; if [ -n \"${temp_bundle:-}\" ]; then rm -rf \"$temp_bundle\" || cleanup_status=1; fi; if [ -n \"${verified_dir:-}\" ]; then if [ -n \"${dmg_mount:-}\" ] && [ -e \"$dmg_mount\" ] && { ! mount_dev=$(/usr/bin/stat -f %d \"$dmg_mount\") || ! staging_dev=$(/usr/bin/stat -f %d \"$verified_dir\") || [ \"$mount_dev\" != \"$staging_dev\" ]; }; then printf 'Update image may still be mounted at %s\\n' \"$dmg_mount\" >&2; cleanup_status=1; else rm -rf \"$verified_dir\" || cleanup_status=1; fi; fi;"
"#;

// `kill -9` may not work without administrator privileges.
// App-only update transaction used when launchd jobs are absent or intentionally stopped.
// Keep its verification, staging, bundle rollback, and cleanup aligned with update.scpt.
const PRIVILEGED_UPDATE_BODY: &str = r#"
	on run {app_name, cur_pid, source_path, user_name, restore_owner, expected_sha256, expected_bundle_id, signer}
	    set app_bundle to "/Applications/" & app_name & ".app"
	    set expected_app_name to app_name
	    set app_bundle_q to quoted form of app_bundle
	    set installed_info_q to quoted form of (app_bundle & "/Contents/Info.plist")
	    set source_path_q to quoted form of source_path
	    set user_name_q to quoted form of user_name
	    set expected_sha256_q to quoted form of expected_sha256
	    set expected_bundle_id_q to quoted form of expected_bundle_id

	    ND_DMG_TOOLS

	    set check_source to "if [ -n " & expected_sha256_q & " ]; then test -f " & source_path_q & "; else test -d " & source_path_q & "; fi;"
	    set kill_others to "pids=$(pgrep -x '" & app_name & "' | grep -vx " & cur_pid & " || true); if [ -n \"$pids\" ]; then echo \"$pids\" | xargs kill -9 || true; fi;"
	    -- Rehash the root-owned copy in a clean environment before staging bytes.
	    set prepare_verified to validate_candidate & "expected_bundle_id=" & expected_bundle_id_q & "; verified_dir=$(/usr/bin/mktemp -d /tmp/.rustdeskupdate-verified.XXXXXX); /bin/chmod 0700 \"$verified_dir\"; verified_app=\"$verified_dir/" & app_name & ".app\"; dmg_attached=0; if [ -n " & expected_sha256_q & " ]; then verified_dmg=\"$verified_dir/update.dmg\"; /bin/cp " & source_path_q & " \"$verified_dmg\"; /usr/sbin/chown root:wheel \"$verified_dmg\"; /bin/chmod 0400 \"$verified_dmg\"; actual_sha256=$(/usr/bin/env -i /usr/bin/shasum -a 256 \"$verified_dmg\"); actual_sha256=${actual_sha256%% *}; if [ \"$actual_sha256\" != " & expected_sha256_q & " ]; then echo 'Update DMG SHA256 mismatch' >&2; exit 1; fi; dmg_mount=\"$verified_dir/mount\"; /bin/mkdir \"$dmg_mount\"; dmg_attached=1; " & attach_dmg & "; mounted_app=\"$dmg_mount/" & app_name & ".app\"; validate_candidate \"$mounted_app\"; /usr/bin/ditto \"$mounted_app\" \"$verified_app\"; " & detach_dmg & "; dmg_attached=0; /bin/rm -f \"$verified_dmg\"; else validate_candidate " & source_path_q & "; /usr/bin/ditto --noacl " & source_path_q & " \"$verified_app\"; fi; /bin/chmod -RN \"$verified_app\"; /usr/sbin/chown -hR root:wheel \"$verified_app\"; /bin/chmod -R go-w \"$verified_app\";"
	    set validate_verified_app to check_signer & "validate_candidate \"$verified_app\"; if [ -e " & app_bundle_q & " ]; then installed_bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' " & installed_info_q & "); if [ \"$installed_bundle_id\" != " & expected_bundle_id_q & " ]; then echo 'Installed app bundle identifier mismatch' >&2; exit 1; fi; fi;"
	    set prepare_swap_paths to "temp_bundle=" & app_bundle_q & ".new.$$; old_bundle=" & app_bundle_q & ".old.$$;"
	    set cleanup_swap_paths to "rm -rf \"$temp_bundle\" \"$old_bundle\";"
	    set stage_bundle to "ditto \"$verified_app\" \"$temp_bundle\";"
	    set protect_staged_bundle to "chown -R root:wheel \"$temp_bundle\"; chmod -R go-w \"$temp_bundle\"; (xattr -r -d com.apple.quarantine \"$temp_bundle\" || true);"
	    set move_current_bundle to "if [ -e " & app_bundle_q & " ]; then mv " & app_bundle_q & " \"$old_bundle\"; bundle_backed_up=1; fi;"
	    set install_staged_bundle to "mv \"$temp_bundle\" " & app_bundle_q & "; bundle_swapped=1;"
	    set restore_installed_owner to "if [ " & quoted form of restore_owner & " = '1' ]; then chown -R " & user_name_q & ":staff " & app_bundle_q & "; fi;"
	    set rollback_bundle to "if [ \"${bundle_backed_up:-0}\" -eq 1 ]; then if [ ! -e \"$old_bundle\" ]; then rollback_status=1; elif ! rm -rf " & app_bundle_q & "; then rollback_status=1; elif ! mv \"$old_bundle\" " & app_bundle_q & "; then rollback_status=1; fi; elif [ \"${bundle_swapped:-0}\" -eq 1 ]; then rm -rf " & app_bundle_q & " || rollback_status=1; fi;"
	    set rollback_update to "status=$?; trap - EXIT; set +e; cleanup_status=0; if [ \"${transaction_started:-0}\" -eq 1 ] && [ \"${transaction_committed:-0}\" -ne 1 ]; then rollback_status=0;" & rollback_bundle & "if [ \"$rollback_status\" -ne 0 ]; then status=1; fi; fi; if [ \"${rollback_status:-0}\" -eq 0 ]; then " & cleanup_verified & "fi; if [ \"$cleanup_status\" -ne 0 ] && [ \"${transaction_committed:-0}\" -ne 1 ]; then status=1; elif [ \"$cleanup_status\" -ne 0 ]; then echo 'UPDATE_CLEANUP_FAILED_AFTER_COMMIT'; fi; exit \"$status\";"
	    set commit_update to "transaction_committed=1; if ! rm -rf \"$old_bundle\"; then echo 'UPDATE_CLEANUP_FAILED_AFTER_COMMIT'; fi;"
	    set copy_files to prepare_swap_paths & cleanup_swap_paths & stage_bundle & protect_staged_bundle & "transaction_started=1;" & move_current_bundle & install_staged_bundle & restore_installed_owner & commit_update
	    set sh to "set -e; transaction_started=0; transaction_committed=0; bundle_backed_up=0; bundle_swapped=0; trap " & quoted form of rollback_update & " EXIT;" & check_source & prepare_verified & validate_verified_app & kill_others & copy_files

	    do shell script sh with prompt "ND_ADMIN_PROMPT" with administrator privileges
	end run
	        "#;

/// Global mutex to serialize CoreGraphics cursor operations.
/// This prevents race conditions between cursor visibility (hide depth tracking)
/// and cursor positioning/clipping operations.
static CG_CURSOR_MUTEX: Mutex<()> = Mutex::new(());

extern "C" {
    fn CGSCurrentCursorSeed() -> i32;
    fn CGEventCreate(r: *const c_void) -> *const c_void;
    fn CGEventGetLocation(e: *const c_void) -> CGPoint;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> BOOL;
    fn InputMonitoringAuthStatus(_: BOOL) -> BOOL;
    fn IsCanScreenRecording(_: BOOL) -> BOOL;
    fn CanUseNewApiForScreenCaptureCheck() -> BOOL;
    fn MacCheckAdminAuthorization() -> BOOL;
    fn MacGetModeNum(display: u32, numModes: *mut u32) -> BOOL;
    fn MacGetModes(
        display: u32,
        widths: *mut u32,
        heights: *mut u32,
        hidpis: *mut BOOL,
        max: u32,
        numModes: *mut u32,
    ) -> BOOL;
    fn majorVersion() -> u32;
    fn MacShowNotification(
        title: *const std::os::raw::c_char,
        body: *const std::os::raw::c_char,
        click: u64,
        clicked: extern "C" fn(u64),
    ) -> BOOL;
    fn MacGetMode(display: u32, width: *mut u32, height: *mut u32) -> BOOL;
    fn MacSetMode(display: u32, width: u32, height: u32, tryHiDPI: bool) -> BOOL;
    fn CGWarpMouseCursorPosition(newCursorPosition: CGPoint) -> CGError;
    fn CGAssociateMouseAndMouseCursorPosition(connected: BooleanT) -> CGError;
}

/// Shows an OS notification through the notification center, which asks
/// the person for the permission the first time. `clicked` gets `click`
/// when the person clicks it. False when this process can show none: it
/// does not run from the app bundle.
pub fn show_notification(title: &str, body: &str, click: u64, clicked: extern "C" fn(u64)) -> bool {
    let text = |s: &str| std::ffi::CString::new(s.replace('\0', "")).unwrap_or_default();
    let (title, body) = (text(title), text(body));
    unsafe { MacShowNotification(title.as_ptr(), body.as_ptr(), click, clicked) == YES }
}

pub fn major_version() -> u32 {
    unsafe { majorVersion() }
}

pub(crate) fn is_host_unreachable_error(error: &hbb_common::anyhow::Error) -> bool {
    fn is_unreachable(cause: &(dyn std::error::Error + 'static)) -> bool {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.raw_os_error() == Some(hbb_common::libc::EHOSTUNREACH))
    }

    error.chain().any(|cause| {
        is_unreachable(cause)
            || cause
                .downcast_ref::<hbb_common::tcp::TcpConnectError>()
                .is_some_and(|error| {
                    error.attempts().iter().any(|(_, cause)| cause.chain().any(is_unreachable))
                })
    })
}

pub fn is_process_trusted(prompt: bool) -> bool {
    autoreleasepool(|| unsafe_is_process_trusted(prompt))
}

fn unsafe_is_process_trusted(prompt: bool) -> bool {
    unsafe {
        let value = if prompt { YES } else { NO };
        let value: id = msg_send![class!(NSNumber), numberWithBool: value];
        let options = NSDictionary::dictionaryWithObject_forKey_(
            nil,
            value,
            kAXTrustedCheckOptionPrompt as _,
        );
        AXIsProcessTrustedWithOptions(options as _) == YES
    }
}

pub fn is_can_input_monitoring(prompt: bool) -> bool {
    unsafe {
        let value = if prompt { YES } else { NO };
        InputMonitoringAuthStatus(value) == YES
    }
}

pub fn is_can_screen_recording(prompt: bool) -> bool {
    autoreleasepool(|| unsafe_is_can_screen_recording(prompt))
}

// macOS >= 10.15
// https://stackoverflow.com/questions/56597221/detecting-screen-recording-settings-on-macos-catalina/
// remove just one app from all the permissions: tccutil reset All com.carriez.rustdesk
fn unsafe_is_can_screen_recording(prompt: bool) -> bool {
    // we got some report that we show no permission even after set it, so we try to use new api for screen recording check
    // the new api is only available on macOS >= 10.15, but on stackoverflow, some people said it works on >= 10.16 (crash on 10.15),
    // but also some said it has bug on 10.16, so we just use it on 11.0.
    unsafe {
        if CanUseNewApiForScreenCaptureCheck() == YES {
            return IsCanScreenRecording(if prompt { YES } else { NO }) == YES;
        }
    }
    let mut can_record_screen: bool = false;
    unsafe {
        let our_pid: i32 = std::process::id() as _;
        let our_pid: id = msg_send![class!(NSNumber), numberWithInteger: our_pid];
        let window_list =
            CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly, kCGNullWindowID);
        let n = CFArrayGetCount(window_list);
        let dock = NSString::alloc(nil).init_str("Dock");
        for i in 0..n {
            let w: id = CFArrayGetValueAtIndex(window_list, i) as _;
            let name: id = msg_send![w, valueForKey: kCGWindowName as id];
            if name.is_null() {
                continue;
            }
            let pid: id = msg_send![w, valueForKey: kCGWindowOwnerPID as id];
            let is_me: BOOL = msg_send![pid, isEqual: our_pid];
            if is_me == YES {
                continue;
            }
            let pid: i32 = msg_send![pid, intValue];
            let p: id = msg_send![
                class!(NSRunningApplication),
                runningApplicationWithProcessIdentifier: pid
            ];
            if p.is_null() {
                // ignore processes we don't have access to, such as WindowServer, which manages the windows named "Menubar" and "Backstop Menubar"
                continue;
            }
            let url: id = msg_send![p, executableURL];
            let exe_name: id = msg_send![url, lastPathComponent];
            if exe_name.is_null() {
                continue;
            }
            let is_dock: BOOL = msg_send![exe_name, isEqual: dock];
            if is_dock == YES {
                // ignore the Dock, which provides the desktop picture
                continue;
            }
            can_record_screen = true;
            break;
        }
    }
    if !can_record_screen && prompt {
        use scrap::{Capturer, Display};
        if let Ok(d) = Display::primary() {
            Capturer::new(d).ok();
        }
    }
    can_record_screen
}

pub fn install_service() -> bool {
    is_installed_daemon(false)
}

// Remember to check if `update_daemon_agent()` need to be changed if changing `is_installed_daemon()`.
// No need to merge the existing dup code, because the code in these two functions are too critical.
// New code should be written in a common function.
pub fn is_installed_daemon(prompt: bool) -> bool {
    let daemon = format!("{}_service.plist", crate::get_full_name());
    let agent = format!("{}_server.plist", crate::get_full_name());
    let agent_plist_file = format!("/Library/LaunchAgents/{}", agent);
    let daemon_plist_file = format!("/Library/LaunchDaemons/{}", daemon);
    let own_bundle = renamed_bundle::bundle_of(&crate::get_app_name());
    if !prompt {
        // in macos 13, there is new way to check if they are running or enabled, https://developer.apple.com/documentation/servicemanagement/updating-helper-executables-from-earlier-versions-of-macos#Respond-to-changes-in-System-Settings
        let (Ok(daemon_body), Ok(agent_body)) = (
            std::fs::read_to_string(&daemon_plist_file),
            std::fs::read_to_string(&agent_plist_file),
        ) else {
            return false;
        };
        // The jobs of the app's bundle before the rename (the same labels)
        // are not this app's: the install writes them for this bundle
        return renamed_bundle::plists_start(&[daemon_body.as_str(), agent_body.as_str()], &own_bundle);
    }
    install_daemon(false, None)
}

/// The install-time file of the installed Companion, when only root can
/// change it (managed_file.rs).
pub fn companion_install_file_text() -> Option<String> {
    if !is_installed()
        || !(crate::common::is_generic_support_client()
            || crate::common::has_embedded_support_config())
    {
        return None;
    }
    let path = managed_file::path(&crate::get_app_name());
    match managed_file::read(&path) {
        Ok(text) => text,
        Err(why) => {
            log::warn!("Ignored {}: {why}", path.display());
            None
        }
    }
}

/// The part of this program's path that someone other than root can change;
/// None when there is none. The service runs from a copy that root alone can
/// change (service_copy.rs).
pub fn program_changeable() -> Option<String> {
    let changeable = std::env::current_exe()
        .and_then(|exe| managed_file::writable_by_others(&exe, std::path::Path::new("/")));
    match changeable {
        Ok(None) => None,
        Ok(Some(part)) => Some(part.display().to_string()),
        Err(err) => Some(format!("this program ({err})")),
    }
}

/// The file with the key the service signs its requests with.
pub fn service_key_path() -> std::path::PathBuf {
    managed_file::key_path(&crate::get_app_name())
}

/// The file with the service's wrapped Secure Enclave key.
pub fn attest_key_path() -> std::path::PathBuf {
    managed_file::attest_key_path(&crate::get_app_name())
}

/// The shared, root-owned copy of the data protection rules, beside the
/// install-time file, that both the service and the session read (#1464).
pub fn data_protection_kept_path() -> std::path::PathBuf {
    managed_file::folder(&crate::get_app_name()).join("neodesk-dataprotection.json")
}

pub use managed_file::is_private_to_root;
pub use managed_file::read as read_managed;

/// The model, the serial number and the macOS version of this Mac.
pub fn model_serial_system() -> (String, String, String) {
    lazy_static::lazy_static! {
        static ref FACTS: (String, String, String) = {
            let run = |program: &str, args: &[&str]| {
                std::process::Command::new(program)
                    .args(args)
                    .output()
                    .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
                    .unwrap_or_default()
            };
            let registry = run("/usr/sbin/ioreg", &["-rd1", "-c", "IOPlatformExpertDevice"]);
            let serial = registry
                .lines()
                .find_map(|line| line.trim().strip_prefix("\"IOPlatformSerialNumber\" = "))
                .map(|value| value.trim_matches('"').to_owned())
                .unwrap_or_default();
            (
                run("/usr/sbin/sysctl", &["-n", "hw.model"]),
                serial,
                format!("macOS {}", run("/usr/bin/sw_vers", &["-productVersion"])),
            )
        };
    }
    FACTS.clone()
}

/// Whether the Companion's service runs while no administrator has let the
/// Companion's server manage this Mac yet: the app offers it.
pub fn waits_for_manager() -> bool {
    let Some(wanted) = crate::onboard::mac_managed_file(false) else {
        return false;
    };
    let same = crate::onboard::companion::install_file().map_or(false, |file| {
        file.companion && file.server == wanted.server && file.key == wanted.key
    });
    !same && is_installed_daemon(false)
}

/// Stops the launchd job `target` and waits, up to 30 seconds, until launchd
/// has removed it: a job of the same label doesn't start before that.
fn stop_launchd_job(target: &str) {
    let launchctl = |verb: &str| {
        std::process::Command::new("launchctl")
            .args([verb, target])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_or(false, |status| status.success())
    };
    if !launchctl("print") {
        return;
    }
    launchctl("bootout");
    for _ in 0..60 {
        if !launchctl("print") {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    log::warn!("launchd still has {target} after 30 seconds");
}

/// Installs the background service with the app's install script, which
/// asks for an administrator's password unless this runs as root. `wait`
/// runs it here and answers whether the service runs and the jobs start
/// this app; otherwise it runs in the background and the answer is false.
///
/// The administrator also lets the Companion's server manage the computer:
/// `given`, or the one the app is set up for (onboard mac_managed_file).
/// The password prompt names that server.
fn install_daemon(wait: bool, given: Option<crate::onboard::install_file::InstallFile>) -> bool {
    let daemon = format!("{}_service.plist", crate::get_full_name());
    let agent = format!("{}_server.plist", crate::get_full_name());
    let agent_plist_file = format!("/Library/LaunchAgents/{}", agent);
    let daemon_plist_file = format!("/Library/LaunchDaemons/{}", daemon);
    let own = crate::onboard::is_companion_package();
    let exe = hbb_common::config::EXE_NAME;
    let shared = job_names::daemon_plist(&job_names::stem(exe, false));
    let plists = [
        daemon_plist_file,
        job_names::daemon_plist(&job_names::stem(exe, own)),
        shared.clone(),
    ];
    let app = crate::get_app_name();
    let old_name = hbb_common::config::app_rename::old_app_name(&app);
    let old_agent = job_names::old_support_agent(&plists);
    let started = old_agent.filter(|_| old_name == Some("NeoDesk Support Agent"));
    let mut old_bundles = renamed_bundle::renamed_bundles(&app, old_name, started);
    if !own && old_agent.is_some() {
        old_bundles.retain(|b| b != job_names::CLIENT);
    }
    let cleanup = get_bundle_id()
        .map(|bundle_id| renamed_bundle::root_cleanup_script(&old_bundles, &bundle_id))
        .unwrap_or_default();
    // The Companion installs its own jobs, also over the ones it shared
    // with Desktop, which go (neodesk#812)
    let cleanup = if own {
        let shared_agent = started.is_some() && job_names::old_support_agent(&[shared]).is_some();
        format!("{cleanup}{}", leave_shared_jobs_commands(shared_agent))
    } else {
        cleanup
    };
    // An install from the app keeps what an administrator said there about
    // sessions while nobody is signed in; a command says everything itself
    let managed = given.or_else(|| {
        let file = crate::onboard::mac_managed_file(is_root())?;
        let before = companion_install_file_text().map(|text| crate::onboard::install_file::InstallFile::parse(&text));
        Some(before.map_or_else(|| file.clone(), |before| file.clone().with_shell_of(&before)))
    });
    let cleanup = match &managed {
        Some(file) => format!(
            "{cleanup}{}",
            managed_file::write_commands(&crate::get_app_name(), &file.render())
        ),
        None => cleanup,
    };
    // Whether a service of this app is there already, under its own jobs or the
    // ones the Companion shared with Desktop, also of the app's old name
    let own_bundle = std::iter::once(renamed_bundle::bundle_of(&crate::get_app_name()));
    let bundles = own_bundle.chain(old_bundles.iter().cloned()).collect::<Vec<_>>();
    let look_for_service = job_names::new_install_commands(&plists, &bundles);
    let note = job_names::is_new_install(&plists, &bundles)
        .then(super::settings_import::before_install)
        .flatten();
    // The person's settings folder, which the script copies to root's
    let prefs_dir = hbb_common::config::Config::file()
        .parent()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();

    let Some(install_script) = PRIVILEGES_SCRIPTS_DIR.get_file("install.scpt") else {
        return false;
    };
    let Some(install_script_body) = install_script
        .contents_utf8()
        .map(|s| correct_app_name_for(s, own))
        .map(|s| match &managed {
            Some(file) => with_admin_prompt_of(
                &s,
                "nd-mac-prompt-manage",
                &[
                    crate::get_app_name().as_str(),
                    crate::onboard::mac_managed_hosts(file).unwrap_or_default().as_str(),
                ],
                note.as_deref(),
            ),
            None => with_admin_prompt_of(
                &s,
                "nd-mac-prompt-install",
                &[crate::get_app_name().as_str()],
                note.as_deref(),
            ),
        })
    else {
        return false;
    };
    // Root checks the app and takes a copy of it before anything of it runs
    // as root (service_copy.rs)
    let place_copy = service_copy::install_commands(
        &crate::get_app_name(),
        run_copy::own_requirement().as_deref(),
        "--write-own-plists",
    );
    if is_root() && !run_copy::signed_by_neodesk() {
        println!("{}", crate::lang::translate("nd-mac-prompt-unsigned".to_owned()));
    }

    let job = move || {
        match std::process::Command::new("osascript")
            .arg("-e")
            .arg(install_script_body)
            .arg(&look_for_service)
            .arg(&place_copy)
            .arg(&cleanup)
            .arg(&prefs_dir)
            .status()
        {
            Err(e) => {
                log::error!("run osascript failed: {}", e);
                false
            }
            Ok(status) => {
                if !status.success() {
                    log::error!("The background service was not installed or did not start: {status}");
                }
                let installed = std::path::Path::new(&agent_plist_file).exists();
                log::info!("Agent file {} installed: {}", agent_plist_file, installed);
                if installed {
                    log::info!("launch server");
                    // An agent of the old bundle still loaded under the same
                    // label goes first. Run as root (--install-service), the
                    // agent goes to the signed-in person's session; launchd
                    // loads it at the next sign-in when nobody is there.
                    let uid = unsafe { hbb_common::libc::getuid() };
                    let label = agent.trim_end_matches(".plist").to_owned();
                    if uid == 0 {
                        let console = get_active_userid();
                        if console.is_empty() || console == "0" {
                            // The app at the login window runs as root, still
                            // the one before
                            let commands = service_copy::login_window_commands(&crate::get_app_name(), &agent_plist_file);
                            std::process::Command::new("/bin/sh").args(["-c", &commands]).status().ok();
                        } else {
                            stop_launchd_job(&format!("gui/{console}/{label}"));
                            std::process::Command::new("launchctl")
                                .args(&["bootstrap", &format!("gui/{console}"), &agent_plist_file])
                                .status()
                                .ok();
                        }
                    } else {
                        stop_launchd_job(&format!("gui/{uid}/{label}"));
                        std::process::Command::new("launchctl")
                            .args(&["load", "-w", &agent_plist_file])
                            .status()
                            .ok();
                    }
                }
                status.success()
            }
        }
    };
    let job = move || {
        let done = job();
        // This process, too, is now the Companion of that server
        crate::onboard::companion::load_install_file();
        done
    };
    if wait {
        // launchd also says that a service runs which ends again and again
        return job()
            && is_installed_daemon(false)
            && run_copy::runs_for(std::time::Duration::from_secs(10))
            && !run_copy::went_back();
    }
    std::thread::spawn(job);
    false
}

/// `--install-service`: installs the background service (the LaunchDaemon
/// and the LaunchAgent) and waits for it. Run as root, as an MDM's script
/// does, macOS asks for no password; otherwise it asks for an
/// administrator's. True when the jobs start this app afterwards and the
/// service runs. `managed` is the server root names on the command line to
/// manage the computer.
pub fn install_service_and_wait(managed: Option<crate::onboard::install_file::InstallFile>) -> bool {
    if managed.is_none() && is_installed_daemon(false) && run_copy::jobs_start_copy() && run_copy::service_is_steady() {
        return true;
    }
    install_daemon(true, managed)
}

enum UpdateSource {
    AppDir(String),
    VerifiedDmg {
        path: String,
        expected_sha256: String,
    },
}

fn log_update_cleanup_warning(output: &std::process::Output) {
    if String::from_utf8_lossy(&output.stdout).contains(UPDATE_CLEANUP_FAILED_AFTER_COMMIT) {
        log::warn!("Update committed, but temporary update cleanup failed");
    }
    if String::from_utf8_lossy(&output.stdout).contains(UPDATE_DMG_FALLBACK) {
        log::warn!("/usr/sbin/diskutil not found; fell back to hdiutil for DMG operations");
    }
}

impl UpdateSource {
    fn into_script_args(self) -> (String, String) {
        match self {
            Self::AppDir(path) => (path, String::new()),
            Self::VerifiedDmg {
                path,
                expected_sha256,
            } => (path, expected_sha256),
        }
    }
}

fn update_daemon_agent(agent_plist_file: String, update_source: UpdateSource) -> ResultType<()> {
    let update_script_file = "update.scpt";
    let Some(update_script) = PRIVILEGES_SCRIPTS_DIR.get_file(update_script_file) else {
        bail!("Failed to find {}", update_script_file);
    };
    let Some(update_script_body) = update_script
        .contents_utf8()
        .map(correct_app_name)
        .map(|s| prepare_privileged_update_script(&s))
    else {
        bail!("Failed to read {}", update_script_file);
    };

    let current_pid = std::process::id().to_string();
    let (update_source_path, expected_sha256) = update_source.into_script_args();
    let signer = run_copy::installed_requirement().unwrap_or_default();
    let func = move || -> ResultType<()> {
        let mut binding = std::process::Command::new("osascript");
        let cmd = binding
            .arg("-e")
            .arg(update_script_body)
            .arg(&get_active_username())
            .arg(&current_pid)
            .arg(update_source_path)
            .arg(expected_sha256)
            .arg(signer)
            .arg(service_copy::restore_commands(&crate::get_app_name()))
            .arg(service_copy::settle_commands(&crate::get_app_name()));
        match cmd.output() {
            Err(e) => {
                log::error!("run osascript failed: {}", e);
                bail!("run osascript failed: {}", e);
            }
            Ok(output) if !output.status.success() => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                log::warn!(
                    "run osascript failed with status: {}, stderr: {}",
                    output.status,
                    stderr.trim()
                );
                bail!(
                    "run osascript failed with status: {}, stderr: {}",
                    output.status,
                    stderr.trim()
                );
            }
            Ok(output) => {
                log_update_cleanup_warning(&output);
                let installed = std::path::Path::new(&agent_plist_file).exists();
                log::info!("Agent file {} installed: {}", &agent_plist_file, installed);
            }
        }
        Ok(())
    };
    func()
}

fn prepare_privileged_update_script(script: &str) -> String {
    with_admin_prompt(
        &script
            .replace("ND_DMG_TOOLS", PRIVILEGED_DMG_TOOLS)
            .replace("ND_SERVICE_CHECK", &applescript_string(&service_copy::service_check("verified_app"))),
        "nd-mac-prompt-update",
    )
}

/// The placeholder of the password prompt in the privileged scripts:
/// `with prompt "ND_ADMIN_PROMPT"`.
const ADMIN_PROMPT_PLACEHOLDER: &str = "\"ND_ADMIN_PROMPT\"";

/// `script` with the text macOS shows above its password field, in the
/// app's language, in place of the placeholder.
fn with_admin_prompt(script: &str, key: &str) -> String {
    with_admin_prompt_of(script, key, &[crate::get_app_name().as_str()], None)
}

/// [`with_admin_prompt`] with `values` in the text, and `note` after it.
fn with_admin_prompt_of(script: &str, key: &str, values: &[&str], note: Option<&str>) -> String {
    let mut text = crate::lang::translate_with(key, values);
    if let Some(note) = note {
        text = format!("{text} {note}");
    }
    // An administrator who makes root run this app has to know when it is
    // somebody else's build, or a changed one
    if key != "nd-mac-prompt-uninstall" && !run_copy::signed_by_neodesk() {
        text = format!("{text} {}", crate::lang::translate("nd-mac-prompt-unsigned".to_owned()));
    }
    script.replace(ADMIN_PROMPT_PLACEHOLDER, &applescript_string(&text))
}

/// `text` as an AppleScript string literal.
fn applescript_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn correct_app_name(s: &str) -> String {
    correct_app_name_for(s, uses_own_jobs())
}

/// [`correct_app_name`] with the jobs and sockets the Companion owns when
/// `own` is set (job_names.rs), Desktop's otherwise.
fn correct_app_name_for(s: &str, own: bool) -> String {
    let mut s = s.to_owned();
    if own {
        s = job_names::own_names_in(&s, hbb_common::config::EXE_NAME);
    }
    if let Some(bundleid) = get_bundle_id() {
        s = s.replace("com.carriez.rustdesk", &bundleid);
    }
    s = s.replace("rustdesk", &crate::get_app_name().to_lowercase());
    s = s.replace("RustDesk", &crate::get_app_name());
    s
}

fn write_plist_atomically(path: &str, body: &str) -> ResultType<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let temporary = format!("{}.tmp.{}", path, std::process::id());
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok::<(), std::io::Error>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(Into::into)
}

pub fn write_plists() -> ResultType<()> {
    write_plists_named(uses_own_jobs())
}

/// `--write-own-plists`: the Companion's own plists, for its move off the
/// jobs it shared with Desktop (job_names.rs move_script).
pub fn write_own_plists() -> ResultType<()> {
    write_plists_named(crate::onboard::is_companion_package())
}

/// The launchd files this version writes, by their paths.
fn plists_named(own: bool) -> ResultType<[(String, String); 2]> {
    let stem = job_names::stem(hbb_common::config::EXE_NAME, own);
    let body = |name: &str| {
        PRIVILEGES_SCRIPTS_DIR
            .get_file(name)
            .and_then(|file| file.contents_utf8())
            .map(|text| correct_app_name_for(text, own))
            .ok_or_else(|| anyhow!("{name} not found in embedded resources"))
    };
    Ok([
        (job_names::daemon_plist(&stem), body("daemon.plist")?),
        (job_names::agent_plist(&stem), body("agent.plist")?),
    ])
}

/// Whether the launchd files in place are the ones this version writes.
fn plists_are_own() -> bool {
    plists_named(uses_own_jobs()).map_or(false, |plists| {
        plists.iter().all(|(path, body)| std::fs::read_to_string(path).map_or(false, |found| found == *body))
    })
}

fn write_plists_named(own: bool) -> ResultType<()> {
    let plists = plists_named(own)?;
    // They start the copy that runs as root, so it comes first
    run_copy::place_own()?;
    for (path, body) in &plists {
        write_plist_atomically(path, body)?;
    }
    log::info!("[write-plists] Wrote daemon and agent plists");
    Ok(())
}

pub fn uninstall_service(show_new_window: bool, sync: bool) -> bool {
    // to-do: do together with win/linux about refactory start/stop service
    if !is_installed_daemon(false) {
        return false;
    }

    let Some(script_file) = PRIVILEGES_SCRIPTS_DIR.get_file("uninstall.scpt") else {
        return false;
    };
    let Some(script_body) = script_file
        .contents_utf8()
        .map(correct_app_name)
        .map(|s| {
            s.replace(
                "\"ND_REMOVE_MANAGED_FILE\"",
                &applescript_string(&managed_file::remove_command(&crate::get_app_name())),
            )
        })
        .map(|s| with_admin_prompt(&s, "nd-mac-prompt-uninstall"))
    else {
        return false;
    };

    let func = move || {
        match std::process::Command::new("osascript")
            .arg("-e")
            .arg(script_body)
            .status()
        {
            Err(e) => {
                log::error!("run osascript failed: {}", e);
            }
            _ => {
                let agent = format!("{}_server.plist", crate::get_full_name());
                let agent_plist_file = format!("/Library/LaunchAgents/{}", agent);
                let uninstalled = !std::path::Path::new(&agent_plist_file).exists();
                log::info!(
                    "Agent file {} uninstalled: {}",
                    agent_plist_file,
                    uninstalled
                );
                if uninstalled {
                    if !show_new_window {
                        let _ = crate::ipc::close_all_instances();
                        // leave ipc a little time
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    crate::ipc::set_option("stop-service", "Y");
                    std::process::Command::new("launchctl")
                        .args(&["remove", &format!("{}_server", crate::get_full_name())])
                        .status()
                        .ok();
                    if show_new_window {
                        std::process::Command::new("open")
                            .arg("-n")
                            .arg(&format!("/Applications/{}.app", crate::get_app_name()))
                            .spawn()
                            .ok();
                        // leave open a little time
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    quit_gui();
                }
            }
        }
    };
    if sync {
        func();
    } else {
        std::thread::spawn(func);
    }
    true
}

pub fn get_cursor_pos() -> Option<(i32, i32)> {
    unsafe {
        let e = CGEventCreate(0 as _);
        let point = CGEventGetLocation(e);
        CFRelease(e);
        Some((point.x as _, point.y as _))
    }
    /*
    let mut pt: NSPoint = unsafe { msg_send![class!(NSEvent), mouseLocation] };
    let screen: id = unsafe { msg_send![class!(NSScreen), currentScreenForMouseLocation] };
    let frame: NSRect = unsafe { msg_send![screen, frame] };
    pt.x -= frame.origin.x;
    pt.y -= frame.origin.y;
    Some((pt.x as _, pt.y as _))
    */
}

/// Warp the mouse cursor to the specified screen position.
///
/// # Thread Safety
/// This function affects global cursor state and acquires `CG_CURSOR_MUTEX`.
/// Callers must ensure no nested calls occur while the mutex is held.
///
/// # Arguments
/// * `x` - X coordinate in screen points (macOS uses points, not pixels)
/// * `y` - Y coordinate in screen points
pub fn set_cursor_pos(x: i32, y: i32) -> bool {
    // Acquire lock with deadlock detection in debug builds.
    // In debug builds, try_lock detects re-entrant calls early; on failure we return immediately.
    // In release builds, we use blocking lock() which will wait if contended.
    #[cfg(debug_assertions)]
    let _guard = match CG_CURSOR_MUTEX.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => {
            log::error!(
                "[BUG] set_cursor_pos: CG_CURSOR_MUTEX is already held - potential deadlock!"
            );
            debug_assert!(false, "Re-entrant call to set_cursor_pos detected");
            return false;
        }
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
    };
    #[cfg(not(debug_assertions))]
    let _guard = CG_CURSOR_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let result = CGWarpMouseCursorPosition(CGPoint {
            x: x as f64,
            y: y as f64,
        });
        if result != CGError::Success {
            log::error!(
                "CGWarpMouseCursorPosition({}, {}) returned error: {:?}",
                x,
                y,
                result
            );
        }
        result == CGError::Success
    }
}

/// Toggle pointer lock (dissociate/associate mouse from cursor position).
///
/// On macOS, cursor clipping is not supported directly like Windows ClipCursor.
/// Instead, we use CGAssociateMouseAndMouseCursorPosition to dissociate mouse
/// movement from cursor position, achieving a "pointer lock" effect.
///
/// # Thread Safety
/// This function affects global cursor state and acquires `CG_CURSOR_MUTEX`.
/// Callers must ensure only one owner toggles pointer lock at a time;
/// nested Some/None transitions from different call sites may cause unexpected behavior.
///
/// # Arguments
/// * `rect` - When `Some(_)`, dissociates mouse from cursor (enables pointer lock).
///            When `None`, re-associates mouse with cursor (disables pointer lock).
///            The rect coordinate values are ignored on macOS; only `Some`/`None` matters.
///            The parameter signature matches Windows for API consistency.
pub fn clip_cursor(rect: Option<(i32, i32, i32, i32)>) -> bool {
    // Acquire lock with deadlock detection in debug builds.
    // In debug builds, try_lock detects re-entrant calls early; on failure we return immediately.
    // In release builds, we use blocking lock() which will wait if contended.
    #[cfg(debug_assertions)]
    let _guard = match CG_CURSOR_MUTEX.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::WouldBlock) => {
            log::error!("[BUG] clip_cursor: CG_CURSOR_MUTEX is already held - potential deadlock!");
            debug_assert!(false, "Re-entrant call to clip_cursor detected");
            return false;
        }
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
    };
    #[cfg(not(debug_assertions))]
    let _guard = CG_CURSOR_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    // CGAssociateMouseAndMouseCursorPosition takes a boolean_t:
    //   1 (true)  = associate mouse with cursor position (normal mode)
    //   0 (false) = dissociate mouse from cursor position (pointer lock mode)
    // When rect is Some, we want pointer lock (dissociate), so associate = false (0).
    // When rect is None, we want normal mode (associate), so associate = true (1).
    let associate: BooleanT = if rect.is_some() { 0 } else { 1 };
    unsafe {
        let result = CGAssociateMouseAndMouseCursorPosition(associate);
        if result != CGError::Success {
            log::warn!(
                "CGAssociateMouseAndMouseCursorPosition({}) returned error: {:?}",
                associate,
                result
            );
        }
        result == CGError::Success
    }
}

pub fn get_focused_display(displays: Vec<DisplayInfo>) -> Option<usize> {
    autoreleasepool(|| unsafe_get_focused_display(displays))
}

fn unsafe_get_focused_display(displays: Vec<DisplayInfo>) -> Option<usize> {
    unsafe {
        let main_screen: id = msg_send![class!(NSScreen), mainScreen];
        let screen: id = msg_send![main_screen, deviceDescription];
        let id: id =
            msg_send![screen, objectForKey: NSString::alloc(nil).init_str("NSScreenNumber")];
        let display_name: u32 = msg_send![id, unsignedIntValue];

        displays
            .iter()
            .position(|d| d.name == display_name.to_string())
    }
}

pub fn get_cursor() -> ResultType<Option<u64>> {
    autoreleasepool(|| unsafe_get_cursor())
}

fn unsafe_get_cursor() -> ResultType<Option<u64>> {
    unsafe {
        let seed = CGSCurrentCursorSeed();
        if seed == LATEST_SEED {
            return Ok(None);
        }
        LATEST_SEED = seed;
    }
    let c = get_cursor_id()?;
    Ok(Some(c.1))
}

pub fn reset_input_cache() {
    unsafe {
        LATEST_SEED = 0;
    }
}

fn get_cursor_id() -> ResultType<(id, u64)> {
    unsafe {
        let c: id = msg_send![class!(NSCursor), currentSystemCursor];
        if c == nil {
            bail!("Failed to call [NSCursor currentSystemCursor]");
        }
        let hotspot: NSPoint = msg_send![c, hotSpot];
        let img: id = msg_send![c, image];
        if img == nil {
            bail!("Failed to call [NSCursor image]");
        }
        let size: NSSize = msg_send![img, size];
        let tif: id = msg_send![img, TIFFRepresentation];
        if tif == nil {
            bail!("Failed to call [NSImage TIFFRepresentation]");
        }
        let rep: id = msg_send![class!(NSBitmapImageRep), imageRepWithData: tif];
        if rep == nil {
            bail!("Failed to call [NSBitmapImageRep imageRepWithData]");
        }
        let rep_size: NSSize = msg_send![rep, size];
        let mut hcursor =
            size.width + size.height + hotspot.x + hotspot.y + rep_size.width + rep_size.height;
        let x = (rep_size.width * hotspot.x / size.width) as usize;
        let y = (rep_size.height * hotspot.y / size.height) as usize;
        for i in 0..2 {
            let mut x2 = x + i;
            if x2 >= rep_size.width as usize {
                x2 = rep_size.width as usize - 1;
            }
            let mut y2 = y + i;
            if y2 >= rep_size.height as usize {
                y2 = rep_size.height as usize - 1;
            }
            let color: id = msg_send![rep, colorAtX:x2 y:y2];
            if color != nil {
                let r: f64 = msg_send![color, redComponent];
                let g: f64 = msg_send![color, greenComponent];
                let b: f64 = msg_send![color, blueComponent];
                let a: f64 = msg_send![color, alphaComponent];
                hcursor += (r + g + b + a) * (255 << i) as f64;
            }
        }
        Ok((c, hcursor as _))
    }
}

pub fn get_cursor_data(hcursor: u64) -> ResultType<CursorData> {
    autoreleasepool(|| unsafe_get_cursor_data(hcursor))
}

// https://github.com/stweil/OSXvnc/blob/master/OSXvnc-server/mousecursor.c
fn unsafe_get_cursor_data(hcursor: u64) -> ResultType<CursorData> {
    unsafe {
        let (c, hcursor2) = get_cursor_id()?;
        if hcursor != hcursor2 {
            bail!("cursor changed");
        }
        let hotspot: NSPoint = msg_send![c, hotSpot];
        let img: id = msg_send![c, image];
        let size: NSSize = msg_send![img, size];
        let reps: id = msg_send![img, representations];
        if reps == nil {
            bail!("Failed to call [NSImage representations]");
        }
        let nreps: usize = msg_send![reps, count];
        if nreps == 0 {
            bail!("Get empty [NSImage representations]");
        }
        let rep: id = msg_send![reps, objectAtIndex: 0];
        /*
        let n: id = msg_send![class!(NSNumber), numberWithFloat:1.0];
        let props: id = msg_send![class!(NSDictionary), dictionaryWithObject:n forKey:NSString::alloc(nil).init_str("NSImageCompressionFactor")];
        let image_data: id = msg_send![rep, representationUsingType:2 properties:props];
        let () = msg_send![image_data, writeToFile:NSString::alloc(nil).init_str("cursor.jpg") atomically:0];
        */
        let mut colors: Vec<u8> = Vec::new();
        colors.reserve((size.height * size.width) as usize * 4);
        // TIFF is rgb colorspace, no need to convert
        // let cs: id = msg_send![class!(NSColorSpace), sRGBColorSpace];
        for y in 0..(size.height as _) {
            for x in 0..(size.width as _) {
                let color: id = msg_send![rep, colorAtX:x as cocoa::foundation::NSInteger y:y as cocoa::foundation::NSInteger];
                // let color: id = msg_send![color, colorUsingColorSpace: cs];
                if color == nil {
                    continue;
                }
                let r: f64 = msg_send![color, redComponent];
                let g: f64 = msg_send![color, greenComponent];
                let b: f64 = msg_send![color, blueComponent];
                let a: f64 = msg_send![color, alphaComponent];
                colors.push((r * 255.) as _);
                colors.push((g * 255.) as _);
                colors.push((b * 255.) as _);
                colors.push((a * 255.) as _);
            }
        }
        Ok(CursorData {
            id: hcursor,
            colors: colors.into(),
            hotx: hotspot.x as _,
            hoty: hotspot.y as _,
            width: size.width as _,
            height: size.height as _,
            ..Default::default()
        })
    }
}

fn get_active_user(t: &str) -> String {
    if let Some((name, uid)) = console_user_behind_root_owner() {
        return if t == "-n" { uid.to_string() } else { name };
    }
    if let Ok(output) = std::process::Command::new("ls")
        .args(vec![t, "/dev/console"])
        .output()
    {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(n) = line.split_whitespace().nth(2) {
                return n.to_owned();
            }
        }
    }
    "".to_owned()
}

/// `/dev/console` can stay owned by root while a user is back at the console, until a reboot
/// (#17489). Only in that state, return the user that loginwindow's session record names.
/// `None` whenever the owner is not root, so every other state keeps the owner.
pub(crate) fn console_user_behind_root_owner() -> Option<(String, u32)> {
    use std::{os::unix::fs::MetadataExt, time::Duration};
    const LOG_INTERVAL: Duration = Duration::from_secs(600);
    let owner = || match std::fs::metadata("/dev/console") {
        Ok(metadata) => Some(metadata.uid()),
        Err(err) => {
            hbb_common::throttled_log!(
                LOG_INTERVAL,
                warn,
                "Failed to read /dev/console owner: {err}"
            );
            None
        }
    };
    let (name, uid) = user_behind_root_owner(owner, console_session_user)?;
    hbb_common::throttled_log!(
        LOG_INTERVAL,
        warn,
        "/dev/console is owned by root but {name} (uid {uid}) is at the console; using {name}"
    );
    Some((name, uid))
}

/// The owner is read again after the session lookup: if the console was handed to a user in
/// between, the session record may still name the previous one, and the new owner must win.
fn user_behind_root_owner(
    owner: impl Fn() -> Option<u32>,
    session: impl FnOnce() -> Option<(String, u32)>,
) -> Option<(String, u32)> {
    if owner()? != 0 {
        return None;
    }
    let user = session().and_then(|(name, uid)| real_console_user(name, uid))?;
    (owner()? == 0).then_some(user)
}

fn console_session_user() -> Option<(String, u32)> {
    use core_foundation::{base::TCFType, string::CFString};
    #[link(name = "SystemConfiguration", kind = "framework")]
    extern "C" {
        fn SCDynamicStoreCopyConsoleUser(
            store: *const c_void,
            uid: *mut u32,
            gid: *mut u32,
        ) -> CFStringRef;
    }
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: a null store makes a one-off configd read; the out-pointers are valid locals.
    let name = unsafe { SCDynamicStoreCopyConsoleUser(std::ptr::null(), &mut uid, &mut gid) };
    if name.is_null() {
        return None;
    }
    // SAFETY: a Copy function returns a +1 reference, which the wrapper releases on drop.
    let name = unsafe { CFString::wrap_under_create_rule(name) }.to_string();
    real_console_user(name, uid)
}

/// Whether somebody is signed in at the console. While macOS doesn't say who
/// owns it, somebody is.
pub fn somebody_is_signed_in() -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata("/dev/console") {
        Ok(console) if console.uid() == 0 => console_session_user().is_some(),
        _ => true,
    }
}

/// Whether anybody has a session on this Mac, at the screen, behind it after
/// fast user switching, or one that never was on it, as macOS's own remote
/// management opens. Asks other programs, so not every moment. What can't be
/// told counts as a session.
pub fn anybody_has_a_session() -> bool {
    if somebody_is_signed_in() {
        return true;
    }
    // The window server's own list, which names sessions `who` may not
    let Some(ioreg) = window_servers_list() else { return true };
    if console_lock::names_an_account(&ioreg) {
        return true;
    }
    let who = std::process::Command::new("/usr/bin/who").output();
    let Some(names) = who.ok().filter(|out| out.status.success()).map(|out| names_in_who(&String::from_utf8_lossy(&out.stdout)))
    else {
        return true;
    };
    names.iter().any(|name| {
        // Somebody who came over SSH alone has none. Any other answer than
        // that counts
        let Some(account) = as_account::uid_of(name) else { return true };
        std::process::Command::new("/bin/launchctl")
            .args(["print", &format!("gui/{account}")])
            .output()
            .map_or(true, |out| out.status.success() || !console_lock::says_no_session(&String::from_utf8_lossy(&out.stderr), &ioreg))
    })
}

fn window_servers_list() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/ioreg").args(["-n", "Root", "-d1"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The audit session and the user ID of everybody at the screen or behind it,
/// the login window included. None when that can't be told.
pub(crate) fn sessions_at_screen() -> Option<Vec<(i32, u32)>> {
    console_lock::audit_sessions(&window_servers_list()?)
}

/// The accounts in what `who` prints, each once.
fn names_in_who(text: &str) -> std::collections::BTreeSet<String> {
    text.lines().filter_map(|line| line.split_whitespace().next()).map(str::to_owned).collect()
}

/// The login window records itself as `loginwindow` with uid 0, or as the
/// window server's own account.
fn real_console_user(name: String, uid: u32) -> Option<(String, u32)> {
    (uid != 0 && uid != console_lock::WINDOW_SERVER && !name.is_empty() && name != "loginwindow").then_some((name, uid))
}

pub fn get_active_username() -> String {
    get_active_user("-l")
}

pub fn get_active_userid() -> String {
    get_active_user("-n")
}

/// Return every UID with a login-window/session entry. Fast user switching
/// can leave several GUI bootstrap domains alive at once, so updating only
/// the console user can leave another user's agent on the old bundle.
pub(crate) fn get_logged_in_uids() -> Vec<u32> {
    let mut uids = std::collections::BTreeSet::new();
    if let Ok(output) = std::process::Command::new("/usr/bin/who").output() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(username) = line.split_whitespace().next() else {
                continue;
            };
            let Ok(output) = std::process::Command::new("/usr/bin/id")
                .args(["-u", username])
                .output()
            else {
                continue;
            };
            let Ok(uid) = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<u32>()
            else {
                continue;
            };
            let gui_domain = format!("gui/{}", uid);
            if std::process::Command::new("/bin/launchctl")
                .args(["print", &gui_domain])
                .output()
                .is_ok_and(|output| output.status.success())
            {
                uids.insert(uid);
            }
        }
    }
    if let Ok(active_uid) = get_active_userid().parse::<u32>() {
        if active_uid == 0 {
            // UID 0 owns /dev/console while the LoginWindow session is active.
            // Query that server even when fast-switched GUI domains also exist.
            uids.insert(0);
        } else {
            let gui_domain = format!("gui/{}", active_uid);
            if std::process::Command::new("/bin/launchctl")
                .args(["print", &gui_domain])
                .output()
                .is_ok_and(|output| output.status.success())
            {
                uids.insert(active_uid);
            }
        }
    }
    if uids.is_empty() {
        // The login window has no ordinary gui/0 bootstrap domain.
        uids.insert(0);
    }
    uids.into_iter().collect()
}

pub fn get_active_user_home() -> Option<PathBuf> {
    let username = get_active_username();
    if !username.is_empty() {
        let home = PathBuf::from(format!("/Users/{}", username));
        if home.exists() {
            return Some(home);
        }
    }
    None
}

/// Root's home from the account database (`getpwuid(0)`, normally `/var/root`),
/// the folder the root daemon keeps its config in, not `$HOME`, which a `sudo`
/// leaves as the person's. None when the lookup finds nothing.
pub fn root_home_from_account_db() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // Safe: single-threaded command start-up; the returned pointer is read
    // at once and not kept.
    unsafe {
        let pw = hbb_common::libc::getpwuid(0);
        if pw.is_null() {
            return None;
        }
        let dir = (*pw).pw_dir;
        if dir.is_null() {
            return None;
        }
        let bytes = std::ffi::CStr::from_ptr(dir).to_bytes();
        (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
}

pub fn is_prelogin() -> bool {
    get_active_userid() == "0"
}

// https://stackoverflow.com/questions/11505255/osx-check-if-the-screen-is-locked
// No "CGSSessionScreenIsLocked" can be found when macOS is not locked.
//
// `ioreg -n Root -d1` returns `"CGSSessionScreenIsLocked"=Yes`
// `ioreg -n Root -d1 -a` returns
// ```
// ...
//    <key>CGSSessionScreenIsLocked</key>
//    <true/>
// ...
// ```
pub fn is_locked() -> bool {
    match std::process::Command::new("ioreg")
        .arg("-n")
        .arg("Root")
        .arg("-d1")
        .output()
    {
        Ok(output) => {
            console_lock::is_locked(&String::from_utf8_lossy(&output.stdout))
        }
        Err(e) => {
            log::error!("Failed to query ioreg for the lock state: {}", e);
            false
        }
    }
}

/// Whether the console is at its sign-in or lock screen.
pub fn is_logon_screen() -> bool {
    is_prelogin() || is_locked()
}

pub fn is_root() -> bool {
    crate::username() == "root"
}

pub fn run_as_user(arg: Vec<&str>) -> ResultType<Option<std::process::Child>> {
    let uid = get_active_userid();
    let cmd = std::env::current_exe()?;
    let mut args = vec!["asuser", &uid, cmd.to_str().unwrap_or("")];
    args.append(&mut arg.clone());
    let task = std::process::Command::new("launchctl").args(args).spawn()?;
    Ok(Some(task))
}

/// The argument that makes the service's program lock the screen of the
/// session it runs in and end ([`lock_console_session`]).
pub const LOCK_SESSION_ARG: &str = "--lock-session";

/// From root: locks the session at the screen. The lock belongs to the
/// session, so this program runs once more in it, as the person.
pub fn lock_console_session() -> Result<(), String> {
    let uid = get_active_userid();
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let mut command = std::process::Command::new("/bin/launchctl");
    command
        .args(["asuser", &uid, "/usr/bin/sudo", "-n", "-u", &format!("#{uid}"), "--"])
        .arg(exe)
        .arg(LOCK_SESSION_ARG);
    // A session that hangs must not keep the service from its work
    let out = crate::fleet::process::run(command, std::time::Duration::from_secs(10))
        .map_err(|err| format!("launchctl: {err}"))?;
    match out.exit_code {
        Some(0) => Ok(()),
        None if out.timed_out => Err("the session doesn't answer".to_owned()),
        _ => Err(out.output.trim().to_owned()),
    }
}

/// [`LOCK_SESSION_ARG`]: the exit code says whether macOS took the lock.
pub fn lock_session_helper() -> i32 {
    use hbb_common::libc;
    let library = b"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login\0";
    let name = b"SACLockScreenImmediate\0";
    unsafe {
        let handle = libc::dlopen(library.as_ptr() as _, libc::RTLD_LAZY);
        let lock = if handle.is_null() {
            std::ptr::null_mut()
        } else {
            libc::dlsym(handle, name.as_ptr() as _)
        };
        if lock.is_null() {
            eprintln!("macOS has no SACLockScreenImmediate here");
            return 1;
        }
        let lock: extern "C" fn() -> i32 = std::mem::transmute(lock);
        match lock() {
            0 => 0,
            err => {
                eprintln!("SACLockScreenImmediate: {err}");
                1
            }
        }
    }
}

pub fn lock_screen() {
    std::process::Command::new(
        "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession",
    )
    .arg("-suspend")
    .output()
    .ok();
}

/// The PID launchd lists for the installed host in this user's GUI session.
pub(crate) fn is_login_agent(uid: u32, pid: u32) -> bool {
    let job = format!("gui/{uid}/{}_server", crate::get_full_name());
    let Ok(result) = std::process::Command::new("/bin/launchctl")
        .args(["print", &job])
        .output()
    else {
        return false;
    };
    let output = String::from_utf8_lossy(&result.stdout);
    let path = format!(
        "\tpath = /Library/LaunchAgents/{}_server.plist",
        crate::get_full_name()
    );
    result.status.success()
        && output.lines().any(|line| line == path)
        && output
            .lines()
            .find_map(|line| line.strip_prefix("\tpid = ")?.trim().parse::<u32>().ok())
            == Some(pid)
}

/// Starts the macOS system service IPC listener and the background
/// silent auto-update thread.
pub fn start_os_service() {
    log::info!("Username: {}", crate::username());
    if !crate::headless::ENABLED {
        // Root's own trusted list counts nowhere here while a person's process
        // runs, so empty once whatever an older version left in it; the floor
        // is left as it is, so a person's own trusts are not touched (#1298).
        let root_trusts: Vec<_> = hbb_common::config::Config::get_trusted_devices()
            .into_iter()
            .map(|d| d.key)
            .collect();
        if !root_trusts.is_empty() {
            hbb_common::config::Config::remove_trusted_devices(&root_trusts);
        }
    }
    move_to_own_jobs_later();
    run_copy::watch();
    // Silent auto-update — runs as root via LaunchDaemon, no osascript dialog needed
    crate::updater::start_auto_update_macos();
    crate::hbbs_http::resource_policy::start_root_service();
    crate::hbbs_http::attestation::start_root_service();
    // The root service also keeps the Data protection rules and sends their
    // events, so a person without administrator rights can't drop them (#1464).
    crate::hbbs_http::data_protection::start_root_service();
    crate::root_channel::start_root_service();
    crate::signed_out::start_in_service();
    crate::device_audit::stop_on_sigterm();
    crate::device_audit::start(true);
    crate::device_audit::service_started();
    if let Err(err) = crate::ipc::start("_service") {
        log::error!("Failed to start ipc_service: {}", err);
    }

    /* // mouse/keyboard works in prelogin now with launchctl asuser.
       // below can avoid multi-users logged in problem, but having its own below problem.
       // Not find a good way to start --cm without root privilege (affect file transfer).
       // one way is to start with `launchctl asuser <uid> open -n -a /Applications/RustDesk.app/ --args --cm`,
       // this way --cm is started with the user privilege, but we will have problem to start another RustDesk.app
       // with open in explorer.
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let running = Arc::new(AtomicBool::new(true));
        let r = running.clone();
        let mut uid = "".to_owned();
        let mut server: Option<std::process::Child> = None;
        if let Err(err) = ctrlc::set_handler(move || {
            r.store(false, Ordering::SeqCst);
        }) {
            println!("Failed to set Ctrl-C handler: {}", err);
        }
        while running.load(Ordering::SeqCst) {
            let tmp = get_active_userid();
            let mut start_new = false;
            if tmp != uid && !tmp.is_empty() {
                uid = tmp;
                log::info!("active uid: {}", uid);
                if let Some(ps) = server.as_mut() {
                    hbb_common::allow_err!(ps.kill());
                }
            }
            if let Some(ps) = server.as_mut() {
                match ps.try_wait() {
                    Ok(Some(_)) => {
                        server = None;
                        start_new = true;
                    }
                    _ => {}
                }
            } else {
                start_new = true;
            }
            if start_new {
                match run_as_user("--server") {
                    Ok(Some(ps)) => server = Some(ps),
                    Err(err) => {
                        log::error!("Failed to start server: {}", err);
                    }
                    _ => { /*no happen*/ }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(super::SERVICE_INTERVAL));
        }

        if let Some(ps) = server.take().as_mut() {
            hbb_common::allow_err!(ps.kill());
        }
        log::info!("Exit");
    */
}

pub fn toggle_blank_screen(_v: bool) {
    // https://unix.stackexchange.com/questions/17115/disable-keyboard-mouse-temporarily
}

pub fn block_input(_v: bool) -> (bool, String) {
    (true, "".to_owned())
}

/// Puts the marker font into ~/Library/Fonts once the app runs from
/// /Applications, so the console's support page can tell that NeoDesk is
/// installed. Never in quick support or as root (the service), and a
/// failure only goes to the log.
pub fn ensure_marker_font() {
    if crate::onboard::is_quick_support() || is_root() || !is_installed() {
        return;
    }
    let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
        return;
    };
    let fonts = std::path::Path::new(&home).join("Library").join("Fonts");
    match super::marker_font::ensure_in(&fonts) {
        Ok(true) => log::info!("Put the marker font into {}", fonts.display()),
        Ok(false) => {}
        Err(err) => log::warn!("Failed to put the marker font into {}: {err}", fonts.display()),
    }
}

pub fn is_installed() -> bool {
    if let Ok(p) = std::env::current_exe() {
        return p
            .to_str()
            .unwrap_or_default()
            .starts_with(&format!("/Applications/{}.app", crate::get_app_name()))
            || run_copy::is_in_copy(&p);
    }
    false
}

pub fn quit_gui() {
    unsafe {
        let () = msg_send!(NSApp(), terminate: nil);
    };
}

pub fn update_me() -> ResultType<()> {
    let cmd = std::env::current_exe()?;
    // RustDesk.app/Contents/MacOS/RustDesk
    let app_dir = cmd
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(|d| d.to_string_lossy().to_string());
    let Some(app_dir) = app_dir else {
        bail!("Unknown app directory of current exe file: {:?}", cmd);
    };
    update_me_from_app_dir(app_dir)
}

fn update_me_from_app_dir(app_dir: String) -> ResultType<()> {
    update_me_from_source(UpdateSource::AppDir(app_dir))
}

fn update_me_from_source(update_source: UpdateSource) -> ResultType<()> {
    let app_name = crate::get_app_name();
    validate_install_app_name(&app_name)?;
    let is_installed_daemon = is_installed_daemon(false);
    let option_stop_service = "stop-service";
    let is_service_stopped = hbb_common::config::option2bool(
        option_stop_service,
        &crate::ui_interface::get_option(option_stop_service),
    );

    // Include launchd jobs in the transaction only while the installed service is enabled.
    if is_installed_daemon && !is_service_stopped {
        let agent = format!("{}_server.plist", crate::get_full_name());
        let agent_plist_file = format!("/Library/LaunchAgents/{}", agent);
        update_daemon_agent(agent_plist_file, update_source)?;
    } else {
        let (update_source_path, expected_sha256) = update_source.into_script_args();
        let expected_bundle_id = get_bundle_id()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("client bundle identifier is missing"))?;
        let output = Command::new("osascript")
            .arg("-e")
            .arg(prepare_privileged_update_script(PRIVILEGED_UPDATE_BODY))
            .arg(app_name.to_string())
            .arg(std::process::id().to_string())
            .arg(update_source_path)
            .arg(get_active_username())
            .arg(if is_installed_daemon { "0" } else { "1" })
            .arg(expected_sha256)
            .arg(expected_bundle_id)
            .arg(run_copy::installed_requirement().unwrap_or_default())
            .output();
        match output {
            Ok(output) if !output.status.success() => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                log::error!(
                    "osascript execution failed with status: {}, stderr: {}",
                    output.status,
                    stderr.trim()
                );
                bail!(
                    "osascript execution failed with status: {}, stderr: {}",
                    output.status,
                    stderr.trim()
                );
            }
            Err(e) => {
                log::error!("run osascript failed: {}", e);
                bail!("run osascript failed: {}", e);
            }
            Ok(output) => log_update_cleanup_warning(&output),
        }
    }
    match Command::new("open")
        .arg("-n")
        .arg(&format!("/Applications/{}.app", app_name))
        .status()
    {
        Ok(status) if !status.success() => {
            log::warn!("Failed to relaunch updated app: {}", status);
        }
        Err(err) => {
            log::warn!("Failed to relaunch updated app: {}", err);
        }
        _ => {}
    }
    // leave open a little time
    std::thread::sleep(std::time::Duration::from_millis(300));
    Ok(())
}

pub fn update_to_verified_dmg(
    file: &str,
    expected_sha256: &str,
    expected_size: Option<u64>,
) -> ResultType<()> {
    let verified_dmg = copy_and_verify_dmg_file(file, expected_sha256, expected_size)?;
    update_from_verified_dmg(&verified_dmg)?;
    // Remove the private DMG copy before this process exits.
    drop(verified_dmg);
    quit_gui();
    Ok(())
}

fn update_from_verified_dmg(verified_dmg: &VerifiedDmg) -> ResultType<()> {
    println!("Starting update from verified DMG");
    update_me_from_source(verified_dmg_update_source(verified_dmg)?)?;
    println!("Update process started");
    Ok(())
}

fn backup_update_plist(source: &str, backup: &str) -> ResultType<()> {
    match std::fs::symlink_metadata(source) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                bail!("[root-update] plist is not a regular file: {}", source);
            }
            std::fs::copy(source, backup)?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("[root-update] required installed plist is missing: {}", source)
        }
        Err(err) => Err(err.into()),
    }
}

fn validate_update_tree(path: &Path, framework_root: Option<&Path>) -> ResultType<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        // Frameworks legitimately use internal symlinks (Resources,
        // Versions/Current), but never allow a link to leave its framework.
        let Some(framework_root) = framework_root else {
            bail!("[root-update] symlink outside framework: {}", path.display());
        };
        let target = std::fs::read_link(path)?;
        let target = if target.is_absolute() {
            target
        } else {
            path.parent().unwrap_or(Path::new("/")).join(target)
        };
        let target = std::fs::canonicalize(target)?;
        let framework_root = std::fs::canonicalize(framework_root)?;
        if target.starts_with(&framework_root) {
            return Ok(());
        }
        bail!("[root-update] symlink in update bundle: {}", path.display());
    }
    if metadata.file_type().is_dir() {
        for entry in std::fs::read_dir(path)? {
            let child = entry?.path();
            let child_framework_root = if child
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".framework"))
                && std::fs::symlink_metadata(&child)?.file_type().is_dir()
            {
                Some(child.as_path())
            } else {
                framework_root
            };
            validate_update_tree(&child, child_framework_root)?;
        }
    } else if !metadata.file_type().is_file() {
        bail!(
            "[root-update] unsupported file in update bundle: {}",
            path.display()
        );
    }
    Ok(())
}

fn read_bundle_plist_value(app: &Path, key: &str) -> ResultType<String> {
    let info_plist = app.join("Contents/Info.plist");
    let plist_command = format!("Print :{key}");
    let output = Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", plist_command.as_str()])
        .arg(info_plist)
        .output()?;
    if !output.status.success() {
        bail!(
            "[root-update] failed to read bundle plist value {key}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let value = String::from_utf8(output.stdout)
        .map_err(|err| anyhow!("[root-update] bundle plist value {key} is not UTF-8: {err}"))?;
    if value.trim().is_empty() {
        bail!("[root-update] bundle plist value {key} is empty");
    }
    Ok(value.trim().to_owned())
}

/// Whether `candidate` may replace `installed`: a bundle of its own files, of
/// the product whose executable is `app_name`, with the installed app's
/// identifier.
fn verify_update_app(installed: &Path, candidate: &Path, app_name: &str) -> ResultType<()> {
    bundle_layout::check(candidate, app_name)
        .map_err(|err| anyhow!("[root-update] refused the update bundle: {err}"))?;
    let executable = read_bundle_plist_value(candidate, "CFBundleExecutable")?;
    if executable != app_name {
        bail!("[root-update] the update is {executable}, not {app_name}");
    }
    let installed_id = read_bundle_plist_value(installed, "CFBundleIdentifier")?;
    let candidate_id = read_bundle_plist_value(candidate, "CFBundleIdentifier")?;
    if installed_id != candidate_id {
        bail!("[root-update] candidate bundle identifier mismatch");
    }
    Ok(())
}

/// The file a root update of this app leaves when it rolled back.
pub(crate) fn update_failure_file() -> String {
    job_names::update_failure(&job_stem())
}

/// Performs a silent update from a DMG file without any osascript dialog.
/// Must be called from a process running as root (e.g. the service binary).
pub fn update_from_dmg_as_root(dmg_path: &str, expected_version: &str) -> ResultType<()> {
    update_as_root(dmg_path, false, Some(expected_version))
}

/// The silent root update of an installed Companion from the package its
/// server handed out: a generic release's dmg, or an embedded build's
/// tar.gz with the .app (`tar_gz`). The signed manifest bound the package to
/// its version already, by its SHA-256; the bundle's own version is
/// Desktop's, so it isn't compared.
pub fn update_companion_as_root(package_path: &str, tar_gz: bool) -> ResultType<()> {
    update_as_root(package_path, tar_gz, None)
}

/// Unpacks an embedded Companion build's tar.gz into `target_dir` (root's
/// own) and moves its `<app_name>.app` to the top of it, where the update
/// takes the staged bundle from.
fn extract_app_tar_gz_into(archive: &str, target_dir: &str, app_name: &str) -> ResultType<()> {
    let unpacked = Path::new(target_dir).join("unpacked");
    std::fs::create_dir(&unpacked)?;
    let status = Command::new("/usr/bin/tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(&unpacked)
        .status()?;
    if !status.success() {
        bail!("[root-update] failed to unpack {}: {}", archive, status);
    }
    let Some(app) = crate::updater::companion::app_in_unpacked(&unpacked, app_name) else {
        bail!("[root-update] {}.app is not in {}", app_name, archive);
    };
    std::fs::rename(&app, Path::new(target_dir).join(format!("{app_name}.app")))?;
    std::fs::remove_dir_all(&unpacked).ok();
    Ok(())
}

struct UpdateStagingDir(String);

impl Drop for UpdateStagingDir {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            if err.kind() != std::io::ErrorKind::NotFound {
                log::warn!("[root-update] Failed to remove temp dir {}: {}", self.0, err);
            }
        }
    }
}

fn update_as_root(package_path: &str, tar_gz: bool, expected_version: Option<&str>) -> ResultType<()> {
    let dmg_path = package_path;
    let app_name = crate::get_app_name();
    validate_install_app_name(&app_name)?;
    let app_bundle = format!("/Applications/{}.app", app_name);
    let tmp_dir_output = std::process::Command::new("/usr/bin/mktemp")
        .args(&["-d", "/tmp/.rustdeskupdate-root-XXXXXX"])
        .output()?;
    if !tmp_dir_output.status.success() {
        bail!("[root-update] Failed to create temp directory: {}", tmp_dir_output.status);
    }
    let tmp_dir = String::from_utf8(tmp_dir_output.stdout)
        .map_err(|e| anyhow!("[root-update] mktemp output error: {}", e))?
        .trim()
        .to_string();
    if tmp_dir.is_empty() {
        bail!("[root-update] Failed to create temp directory");
    }
    let mut staging_dir = UpdateStagingDir(tmp_dir);
    let tmp_dir = staging_dir.0.as_str();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let stem = job_stem();
    let agent_plist = job_names::agent_plist(&stem);
    let daemon_plist = job_names::daemon_plist(&stem);

    // The version before it would be lost, and that is the one that ran well
    if run_copy::holds_updates() == Some(service_copy::Hold::Trial) {
        bail!("[root-update] The version that runs is new here and on trial for some minutes, deferring update.");
    }
    log::info!("[root-update] Starting silent root update from {}", dmg_path);
    // Check sessions before extracting to avoid unnecessary work
    if !crate::updater::has_no_active_conns_ipc() {
        bail!("[root-update] Active session detected, deferring update.");
    }
    // Extract DMG (or a Companion build's tar.gz) to temp dir
    if tar_gz {
        extract_app_tar_gz_into(dmg_path, tmp_dir, &app_name)?;
    } else {
        extract_dmg_inner(dmg_path, tmp_dir, Path::new(&app_bundle))?;
    }
    let src_app = format!("{}/{}.app", tmp_dir, app_name);
    log::info!("[root-update] DMG extracted to {}", tmp_dir);
    validate_update_tree(Path::new(&src_app), None)?;
    verify_update_app(Path::new(&app_bundle), Path::new(&src_app), &app_name)?;
    if let Some(requirement) = run_copy::own_requirement() {
        run_copy::check_signature(Path::new(&src_app), &requirement)
            .and_then(|_| run_copy::check_programs(Path::new(&src_app)))
            .map_err(|err| anyhow!("[root-update] refused the update bundle: {err}"))?;
    }

    // Bind the downloaded asset to the version returned by the update
    // service before changing plists or executing anything from the staged
    // bundle. A release asset with the right filename but the wrong bundle
    // must not be allowed to replace the installed application.
    let info_plist = format!("{}/Contents/Info.plist", src_app);
    let staged_version = read_bundle_plist_value(Path::new(&src_app), "CFBundleShortVersionString")?;
    if expected_version
        .is_some_and(|expected| !crate::updater::release::bundle_version_matches(&staged_version, expected))
    {
        bail!(
            "[root-update] staged bundle version mismatch: expected {:?}, found {:?}",
            expected_version,
            staged_version
        );
    }

    // A leftover backup makes `mv app app.bak` nest the live bundle inside
    // the old directory instead of creating a transaction backup. Never
    // overwrite or guess at recovery state left by an earlier interrupted
    // update; require an administrator to inspect it first.
    let app_backup = format!("{}.bak", app_bundle);
    let failed_bundle = format!("{}.failed-update", app_bundle);
    for recovery_path in [&app_backup, &failed_bundle] {
        match std::fs::symlink_metadata(recovery_path) {
            Ok(_) => {
                bail!(
                    "[root-update] stale application recovery path requires inspection: {}",
                    recovery_path
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err.into());
            }
        }
    }

    // Backup current plists before overwriting — needed for restore on reload failure
    let daemon_plist_bak = format!("{}/daemon_plist.bak", tmp_dir);
    let agent_plist_bak = format!("{}/agent_plist.bak", tmp_dir);
    // Backups are part of the update transaction. Do not allow the new
    // service binary to overwrite either live plist unless both installed
    // definitions have been captured successfully.
    backup_update_plist(&daemon_plist, &daemon_plist_bak)?;
    backup_update_plist(&agent_plist, &agent_plist_bak)?;

    // Ensure the staged release contains the service executable before we
    // proceed. Plist generation itself is done in this already-root process;
    // launching a freshly extracted service binary from /tmp is not required.
    let new_service = format!("{}/Contents/MacOS/service", src_app);
    if !std::path::Path::new(&new_service).is_file() {
        bail!("[root-update] staged service binary is missing: {}", new_service);
    }
    // The new binary writes its own plist definitions after the bundle is
    // moved, and places the copy that runs as root (service_copy.rs). It
    // runs from the staging folder, which is root's alone.

    // Final session check after extraction — minimize race window
    if !crate::updater::has_no_active_conns_ipc() {
        bail!("[root-update] Active session detected after extraction, deferring update.");
    }

    // Let the detached-script launch settle before taking the affected-user
    // snapshot. The final IPC check then happens after the delay and as close
    // as possible to stopping those exact launchd domains.
    std::thread::sleep(std::time::Duration::from_secs(3));
    if !crate::updater::has_no_active_conns_ipc() {
        bail!("[root-update] active session started before update launch");
    }
    let logged_in_uids = get_logged_in_uids();
    // UIDs are parsed as integers before embedding in the root-run shell
    // script, so they cannot alter its command structure.
    let uid_list = logged_in_uids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(" ");

    // Write a shell script that runs detached after this function returns.
    // We cannot directly replace /Applications/RustDesk.app while it is running,
    // so we spawn a script that waits, kills processes, copies, and restarts.
    let daemon_label = job_names::daemon_label(&stem);
    let agent_label = job_names::agent_label(&stem);
    let result_file = job_names::update_failure(&stem);
    let script_path = format!("{}/neodesk_update.sh", tmp_dir);
    let script = format!(
        r#"#!/bin/sh
rollback_done=0
bundle_swapped=0
bootstrap_agent() {{
    agent_uid="$1"
    if [ "$agent_uid" != "0" ]; then
        launchctl bootstrap gui/"$agent_uid" "{agent_plist}" 2>/dev/null || \
            launchctl bootstrap user/"$agent_uid" "{agent_plist}" 2>/dev/null || \
            launchctl load -w "{agent_plist}" 2>/dev/null
    else
        # At the login window there is no gui/0 domain.  launchctl load uses
        # the plist's LoginWindow/Aqua session policy instead.
        launchctl load -w -S LoginWindow "{agent_plist}" 2>/dev/null || \
            launchctl load -w "{agent_plist}" 2>/dev/null
    fi
}}
bootstrap_agents() {{
    for agent_uid in {uid_list}; do
        bootstrap_agent "$agent_uid" || return 1
    done
}}
loginwindow_asid() {{
    root_user_info=$(launchctl print user/0 2>/dev/null || true)
    root_login_asid=$(printf '%s\n' "$root_user_info" | \
        awk '/^[[:space:]]*asid = [0-9]+[[:space:]]*$/ {{print $3; exit}}')
    case "$root_login_asid" in
        ''|*[!0-9]*) return 1 ;;
    esac
    printf '%s\n' "$root_login_asid"
}}
bootout_agents() {{
    # Legacy launchctl commands can report success despite operational
    # failure. Treat these as requests; stop_agents verifies the result.
    stopping_loginwindow_asid=""
    for agent_uid in {uid_list}; do
        if [ "$agent_uid" != "0" ]; then
            launchctl bootout gui/"$agent_uid"/{agent_label} 2>/dev/null || true
            launchctl bootout user/"$agent_uid"/{agent_label} 2>/dev/null || true
        else
            # LoginWindow jobs run in a login/<asid> domain even though
            # legacy root `launchctl load` is issued from the system context.
            # Remove every applicable registration before killing the process
            # so KeepAlive cannot immediately respawn it.
            launchctl unload -S LoginWindow "{agent_plist}" 2>/dev/null || true
            stopping_loginwindow_asid=$(loginwindow_asid || true)
            if [ -n "$stopping_loginwindow_asid" ]; then
                launchctl bootout login/"$stopping_loginwindow_asid"/{agent_label} 2>/dev/null || true
            fi
            launchctl bootout user/0/{agent_label} 2>/dev/null || true
            launchctl bootout system/{agent_label} 2>/dev/null || true
            launchctl unload "{agent_plist}" 2>/dev/null || true
        fi
    done
}}
find_agent_pid() {{
    agent_uid="$1"
    for candidate_pid in $(pgrep -u "$agent_uid" -x "{app_name}" 2>/dev/null || true); do
        process_args=$(ps -p "$candidate_pid" -o args= 2>/dev/null || true)
        if printf '%s\n' "$process_args" | grep -F "/Applications/{app_name}.app/Contents/MacOS/{app_name}" >/dev/null && \
           printf '%s\n' "$process_args" | grep -E '(^|[[:space:]])--server([[:space:]]|$)' >/dev/null; then
            printf '%s\n' "$candidate_pid"
            return 0
        fi
    done
    return 1
}}
launchd_agent_pid() {{
    agent_uid="$1"
    agent_info=$(launchctl print gui/"$agent_uid"/{agent_label} 2>/dev/null || \
        launchctl print user/"$agent_uid"/{agent_label} 2>/dev/null || true)
    agent_job_pid=$(printf '%s\n' "$agent_info" | awk '/^[[:space:]]*pid = / {{print $3; exit}}')
    if [ -n "$agent_job_pid" ] && \
       printf '%s\n' "$agent_info" | grep -E '^[[:space:]]*state = running[[:space:]]*$' >/dev/null; then
        printf '%s\n' "$agent_job_pid"
        return 0
    fi
    return 1
}}
agent_pid_for_uid() {{
    agent_uid="$1"
    if [ "$agent_uid" = "0" ]; then
        # LoginWindow agents have no ordinary gui/0 bootstrap domain. Locate
        # the root-owned --server process and validate it below instead.
        find_agent_pid "$agent_uid"
    else
        launchd_agent_pid "$agent_uid"
    fi
}}
agent_process_matches() {{
    agent_uid="$1"
    agent_pid="$2"
    process_uid=$(ps -p "$agent_pid" -o uid= 2>/dev/null | tr -d '[:space:]')
    process_args=$(ps -p "$agent_pid" -o args= 2>/dev/null || true)
    [ "$process_uid" = "$agent_uid" ] && \
        printf '%s\n' "$process_args" | grep -F "/Applications/{app_name}.app/Contents/MacOS/{app_name}" >/dev/null && \
        printf '%s\n' "$process_args" | grep -E '(^|[[:space:]])--server([[:space:]]|$)' >/dev/null
}}
capture_stopping_agent_pids() {{
    stopping_agent_pids=""
    for agent_uid in {uid_list}; do
        for candidate_pid in $(pgrep -u "$agent_uid" -x "{app_name}" 2>/dev/null || true); do
            if agent_process_matches "$agent_uid" "$candidate_pid"; then
                stopping_agent_pids="$stopping_agent_pids $candidate_pid"
            fi
        done
    done
}}
terminate_agent_processes() {{
    for agent_uid in {uid_list}; do
        for candidate_pid in $(pgrep -u "$agent_uid" -x "{app_name}" 2>/dev/null || true); do
            if agent_process_matches "$agent_uid" "$candidate_pid"; then
                kill -KILL "$candidate_pid" 2>/dev/null || true
            fi
        done
    done
}}
terminate_user_bundle_processes() {{
    for agent_uid in {uid_list}; do
        for candidate_pid in $(pgrep -u "$agent_uid" -x "{app_name}" 2>/dev/null || true); do
            process_args=$(ps -p "$candidate_pid" -o args= 2>/dev/null || true)
            if printf '%s\n' "$process_args" | grep -F "/Applications/{app_name}.app/" >/dev/null; then
                kill -KILL "$candidate_pid" 2>/dev/null || true
            fi
        done
    done
}}
user_bundle_processes_absent() {{
    for agent_uid in {uid_list}; do
        for candidate_pid in $(pgrep -u "$agent_uid" -x "{app_name}" 2>/dev/null || true); do
            process_args=$(ps -p "$candidate_pid" -o args= 2>/dev/null || true)
            if printf '%s\n' "$process_args" | grep -F "/Applications/{app_name}.app/" >/dev/null; then
                return 1
            fi
        done
    done
    return 0
}}
stop_user_bundle_processes() {{
    terminate_user_bundle_processes
    for _ in $(/usr/bin/seq 1 30); do
        if user_bundle_processes_absent; then
            sleep 2
            user_bundle_processes_absent && return 0
        fi
        terminate_user_bundle_processes
        sleep 1
    done
    return 1
}}
agent_jobs_absent() {{
    for agent_uid in {uid_list}; do
        if [ "$agent_uid" != "0" ]; then
            if launchctl print gui/"$agent_uid"/{agent_label} >/dev/null 2>&1 || \
               launchctl print user/"$agent_uid"/{agent_label} >/dev/null 2>&1; then
                return 1
            fi
        else
            if launchctl print system/{agent_label} >/dev/null 2>&1 || \
               launchctl print user/0/{agent_label} >/dev/null 2>&1; then
                return 1
            fi
            if [ -n "$stopping_loginwindow_asid" ] && \
               launchctl print login/"$stopping_loginwindow_asid"/{agent_label} >/dev/null 2>&1; then
                return 1
            fi
        fi
        find_agent_pid "$agent_uid" >/dev/null 2>&1 && return 1
    done
    return 0
}}
captured_agent_pids_gone() {{
    for stopped_pid in $stopping_agent_pids; do
        kill -0 "$stopped_pid" 2>/dev/null && return 1
    done
    return 0
}}
agents_stopped() {{
    captured_agent_pids_gone && agent_jobs_absent
}}
stop_agents() {{
    bootout_agents
    terminate_agent_processes
    for _ in $(/usr/bin/seq 1 30); do
        if agents_stopped; then
            sleep 2
            agents_stopped && return 0
        fi
        terminate_agent_processes
        sleep 1
    done
    return 1
}}
capture_agent_snapshot() {{
    agent_pids=""
    for agent_uid in {uid_list}; do
        agent_pid=$(agent_pid_for_uid "$agent_uid" || true)
        [ -n "$agent_pid" ] || return 1
        [ -S "/tmp/{ipc_name}-$agent_uid/ipc" ] || return 1
        kill -0 "$agent_pid" 2>/dev/null || return 1
        agent_process_matches "$agent_uid" "$agent_pid" || return 1
        agent_pids="$agent_pids $agent_uid:$agent_pid"
    done
    return 0
}}
agent_snapshot_stable() {{
    for agent_entry in $agent_pids; do
        agent_uid=$(printf '%s\n' "$agent_entry" | cut -d: -f1)
        expected_pid=$(printf '%s\n' "$agent_entry" | cut -d: -f2)
        current_pid=$(agent_pid_for_uid "$agent_uid" || true)
        [ -n "$current_pid" ] && [ "$current_pid" = "$expected_pid" ] || return 1
        [ -S "/tmp/{ipc_name}-$agent_uid/ipc" ] || return 1
        kill -0 "$current_pid" 2>/dev/null || return 1
        agent_process_matches "$agent_uid" "$current_pid" || return 1
    done
    return 0
}}
agent_ready() {{
    for _ in $(/usr/bin/seq 1 30); do
        if capture_agent_snapshot; then
            sleep 2
            agent_snapshot_stable && return 0
        fi
        sleep 1
    done
    return 1
}}
daemon_snapshot_stable() {{
    stable_daemon_info=$(launchctl print system/{daemon_label} 2>/dev/null || true)
    stable_daemon_pid=$(printf '%s\n' "$stable_daemon_info" | awk '/^[[:space:]]*pid = / {{print $3; exit}}')
    [ -n "$daemon_pid" ] && \
        [ "$stable_daemon_pid" = "$daemon_pid" ] && \
        printf '%s\n' "$stable_daemon_info" | grep -E '^[[:space:]]*state = running[[:space:]]*$' >/dev/null && \
        [ -S "/tmp/{ipc_name}-service/ipc_service" ] && \
        kill -0 "$daemon_pid" 2>/dev/null
}}
daemon_ready() {{
    daemon_pid=""
    for _ in $(/usr/bin/seq 1 30); do
        daemon_info=$(launchctl print system/{daemon_label} 2>/dev/null || true)
        daemon_pid=$(printf '%s\n' "$daemon_info" | awk '/^[[:space:]]*pid = / {{print $3; exit}}')
        if [ -n "$daemon_pid" ] && \
           printf '%s\n' "$daemon_info" | grep -E '^[[:space:]]*state = running[[:space:]]*$' >/dev/null && \
           [ -S "/tmp/{ipc_name}-service/ipc_service" ] && \
           kill -0 "$daemon_pid" 2>/dev/null; then
            sleep 2
            daemon_snapshot_stable && return 0
        fi
        sleep 1
    done
    return 1
}}
capture_stopping_daemon_pid() {{
    stopping_daemon_info=$(launchctl print system/{daemon_label} 2>/dev/null || true)
    stopping_daemon_pid=$(printf '%s\n' "$stopping_daemon_info" | awk '/^[[:space:]]*pid = / {{print $3; exit}}')
}}
daemon_stopped() {{
    if [ -n "$stopping_daemon_pid" ] && kill -0 "$stopping_daemon_pid" 2>/dev/null; then
        return 1
    fi
    ! launchctl print system/{daemon_label} >/dev/null 2>&1
}}
stop_daemon() {{
    capture_stopping_daemon_pid
    # Command status is advisory. daemon_stopped verifies that both the
    # captured process generation and launchd registration are gone.
    launchctl bootout system/{daemon_label} 2>/dev/null || \
        launchctl unload "{daemon_plist}" 2>/dev/null || true
    for _ in $(/usr/bin/seq 1 30); do
        if daemon_stopped; then
            sleep 2
            daemon_stopped && return 0
        fi
        sleep 1
    done
    return 1
}}
write_new_plists() {{
    # From root's own folder: root starts nothing from /Applications
    "{src_app}/Contents/MacOS/service" --write-plists \
        >"{tmp_dir}/write-plists.log" 2>&1 &
    write_pid=$!
    for _ in $(/usr/bin/seq 1 60); do
        if ! kill -0 "$write_pid" 2>/dev/null; then
            wait "$write_pid"
            return $?
        fi
        sleep 1
    done
    kill -TERM "$write_pid" 2>/dev/null || true
    sleep 1
    kill -KILL "$write_pid" 2>/dev/null || true
    wait "$write_pid" 2>/dev/null || true
    return 124
}}
restore_old_bundle() {{
    [ "$bundle_swapped" -eq 1 ] || return 0
    if [ ! -d "{app_bundle}.bak" ] || [ -L "{app_bundle}.bak" ]; then
        echo "[root-update] CRITICAL: valid application backup is unavailable" >> "{tmp_dir}/rustdesk_root_update.log"
        return 1
    fi
    if [ -e "{app_bundle}" ] || [ -L "{app_bundle}" ]; then
        if [ -e "{app_bundle}.failed-update" ] || [ -L "{app_bundle}.failed-update" ] || \
           ! mv "{app_bundle}" "{app_bundle}.failed-update"; then
            echo "[root-update] CRITICAL: could not vacate failed bundle safely" >> "{tmp_dir}/rustdesk_root_update.log"
            return 1
        fi
    fi
    if ! mv "{app_bundle}.bak" "{app_bundle}"; then
        echo "[root-update] CRITICAL: failed to restore application bundle" >> "{tmp_dir}/rustdesk_root_update.log"
        if [ ! -e "{app_bundle}" ] && [ ! -L "{app_bundle}" ]; then
            mv "{app_bundle}.failed-update" "{app_bundle}" 2>/dev/null || true
        fi
        return 1
    fi
    rm -rf "{app_bundle}.failed-update" 2>/dev/null || true
    bundle_swapped=0
    return 0
}}
save_diagnostics() {{
    # The restarted daemon reads the file, so it appears there whole.
    cp "{tmp_dir}/rustdesk_root_update.log" "{result_file}.new" && \
        chmod 600 "{result_file}.new" && \
        mv -f "{result_file}.new" "{result_file}"
}}
rollback_transaction() {{
    # Rollback restores and verifies unattended service state. It does not
    # guarantee relaunching GUI windows that were stopped by the transaction.
    [ "$rollback_done" -eq 0 ] || return 0
    rollback_done=1
    restore_failed=0
    echo "[root-update] Rolling back" >> "{tmp_dir}/rustdesk_root_update.log"
    stop_daemon || restore_failed=1
    capture_stopping_agent_pids
    stop_agents || restore_failed=1
    restore_old_bundle || restore_failed=1
    {{ {restore_copy}; }} || restore_failed=1
    cp "{daemon_plist_bak}" "{daemon_plist}" || restore_failed=1
    cp "{agent_plist_bak}" "{agent_plist}" || restore_failed=1
    # Before the old daemon starts: it reads the reason, and waits with the
    # next try.
    save_diagnostics || touch "{result_file}" || restore_failed=1
    if ! launchctl load -w "{daemon_plist}" 2>/dev/null && \
       ! launchctl bootstrap system "{daemon_plist}" 2>/dev/null; then
        restore_failed=1
    fi
    daemon_ready || restore_failed=1
    bootstrap_agents || restore_failed=1
    agent_ready || restore_failed=1
    if [ "$restore_failed" -eq 0 ] && \
       {{ ! daemon_snapshot_stable || ! agent_snapshot_stable; }}; then
        restore_failed=1
    fi
    if [ "$restore_failed" -ne 0 ]; then
        echo "[root-update] CRITICAL: rollback restoration failed" >> "{tmp_dir}/rustdesk_root_update.log"
    else
        echo "[root-update] Rollback daemon and agents verified healthy" >> "{tmp_dir}/rustdesk_root_update.log"
    fi
    # An incomplete rollback may need the plists kept there.
    if save_diagnostics && [ "$restore_failed" -eq 0 ]; then
        rm -rf "{tmp_dir}"
    fi
}}
trap rollback_transaction EXIT
gui_uids=""
for agent_uid in {uid_list}; do
    for pid in $(pgrep -u "$agent_uid" -x "{app_name}" || true); do
        process_args=$(ps -p "$pid" -o args= 2>/dev/null || true)
        if printf '%s\n' "$process_args" | grep -F "/Applications/{app_name}.app/" >/dev/null && \
           ! printf '%s\n' "$process_args" | grep -E "(^|[[:space:]])(--server|--service|--update)([[:space:]]|$)" >/dev/null; then
            gui_uids="$gui_uids $agent_uid"
            break
        fi
    done
done
# A copy an earlier update left is not the one to go back to
{settle_copy} || true
if ! capture_agent_snapshot; then
    echo "[root-update] old LaunchAgent readiness check failed before shutdown" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
capture_stopping_agent_pids
if ! stop_daemon; then
    echo "[root-update] daemon did not stop before bundle swap" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
if ! stop_agents; then
    echo "[root-update] old LaunchAgent did not stop before bundle swap" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
# Agents have already been verified absent. Stop and verify any remaining GUI
# processes as well so no process keeps the old bundle mapped across the swap.
if ! stop_user_bundle_processes; then
    echo "[root-update] RustDesk GUI process did not stop before bundle swap" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
staged_bundle="{tmp_dir}/staged.app"
if [ -e "$staged_bundle" ] || [ -L "$staged_bundle" ]; then
    echo "[root-update] staged bundle path already exists, aborting" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
if ! ditto --noacl "{src_app}" "$staged_bundle" 2>/dev/null; then
    echo "[root-update] ditto failed, aborting update" >> "{tmp_dir}/rustdesk_root_update.log"
    rm -rf "$staged_bundle"
    exit 1
fi
# Validate staged bundle before atomic swap
if [ ! -d "$staged_bundle/Contents/MacOS" ] || \
   [ ! -f "$staged_bundle/Contents/MacOS/{app_name}" ] || \
   [ ! -f "$staged_bundle/Contents/MacOS/service" ] || \
   [ ! -f "$staged_bundle/Contents/Info.plist" ]; then
    echo "[root-update] staged bundle validation failed, aborting" >> "{tmp_dir}/rustdesk_root_update.log"
    rm -rf "$staged_bundle"
    exit 1
fi
if ! mv "{app_bundle}" "{app_bundle}.bak"; then
    echo "[root-update] backup mv failed, aborting" >> "{tmp_dir}/rustdesk_root_update.log"
    rm -rf "$staged_bundle"
    exit 1
fi
bundle_swapped=1
if ! mv "$staged_bundle" "{app_bundle}"; then
    echo "[root-update] replacement mv failed, restoring backup" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
# Install the entire bundle as root-owned, as the updates before did. What
# runs as root is a copy of its own (service_copy.rs).
if ! chown -R root:wheel "{app_bundle}" || ! chmod -R go-w "{app_bundle}"; then
    echo "[root-update] chown failed, restoring backup" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
xattr -r -d com.apple.quarantine "{app_bundle}" || true
# Keep root-executed files AND entire ancestor chain root-owned — prevent privilege escalation
if ! chown root:wheel "{app_bundle}" || \
   ! chmod 755 "{app_bundle}" || \
   ! chown root:wheel "{app_bundle}/Contents" || \
   ! chmod 755 "{app_bundle}/Contents" || \
   ! chown root:wheel "{app_bundle}/Contents/MacOS" || \
   ! chmod 755 "{app_bundle}/Contents/MacOS" || \
   ! chown root:wheel "{app_bundle}/Contents/MacOS/service" || \
   ! chmod 755 "{app_bundle}/Contents/MacOS/service" || \
   ! chown root:wheel "{app_bundle}/Contents/MacOS/{app_name}" || \
   ! chmod 755 "{app_bundle}/Contents/MacOS/{app_name}"; then
    echo "[root-update] hardening failed, restoring backup" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
# Generate launchd definitions from the new binary.  The
# subprocess is bounded and its output is retained for diagnosis; failure
# causes the existing bundle/plists to be restored by the EXIT trap.
if ! write_new_plists; then
    echo "[root-update] CRITICAL: new binary failed to write plists" >> "{tmp_dir}/rustdesk_root_update.log"
    cat "{tmp_dir}/write-plists.log" >> "{tmp_dir}/rustdesk_root_update.log" 2>/dev/null || true
    exit 1
fi
echo "[root-update] Plist definitions written by new binary" >> "{tmp_dir}/rustdesk_root_update.log"
# Check daemon registration and readiness BEFORE removing backup.  launchctl
# load/bootstrap only registers the job; the service can still exit immediately.
if ! launchctl load -w "{daemon_plist}" 2>/dev/null && \
   ! launchctl bootstrap system "{daemon_plist}" 2>/dev/null; then
    echo "[root-update] CRITICAL: daemon reload failed, restoring backup" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
if ! daemon_ready; then
    echo "[root-update] CRITICAL: daemon failed readiness check, restoring" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
# Bootstrap agent BEFORE removing backup — needed for rollback on failure.
# This also uses launchctl load for the login-window/no-console-user case.
if ! bootstrap_agents || ! agent_ready; then
    echo "[root-update] CRITICAL: agent bootstrap failed, rolling back" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
# Recheck daemon liveness after the agent is restored and immediately before
# deleting the only rollback bundle.
if ! daemon_snapshot_stable || ! agent_snapshot_stable; then
    echo "[root-update] CRITICAL: daemon or agent stopped before commit, restoring" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
# A service that ended again and again made room for the one before
if ! {copy_stays}; then
    echo "[root-update] CRITICAL: the new service did not last, restoring" >> "{tmp_dir}/rustdesk_root_update.log"
    exit 1
fi
# Only remove backup after BOTH daemon AND agent confirmed running
rollback_done=1
bundle_swapped=0
if ! rm -rf "{app_bundle}.bak"; then
    echo "[root-update] WARNING: committed update but could not remove backup" >> "{tmp_dir}/rustdesk_root_update.log"
fi
{settle_copy} || true
for gui_uid in $gui_uids; do
    launchctl asuser "$gui_uid" open -a "{app_bundle}" || true
done
rm -f "{result_file}"
echo "[root-update] Done!" >> "{tmp_dir}/rustdesk_root_update.log"
rm -rf "{tmp_dir}"
"#,
        app_name = app_name,
        app_bundle = app_bundle,
        src_app = src_app,
        uid_list = uid_list,
        daemon_plist = daemon_plist,
        agent_plist = agent_plist,
        tmp_dir = tmp_dir,
        result_file = result_file,
        ipc_name = stem,
        daemon_label = daemon_label,
        agent_label = agent_label,
        daemon_plist_bak = daemon_plist_bak,
        agent_plist_bak = agent_plist_bak,
        restore_copy = service_copy::restore_commands(&app_name),
        settle_copy = service_copy::settle_commands(&app_name),
        copy_stays = service_copy::stays_commands(&app_name),
    );

    {
        use std::io::Write;
        if let Err(err) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&script_path)
            .and_then(|mut f| f.write_all(script.as_bytes()))
        {
            return Err(err.into());
        }
    }
    match Command::new("/bin/chmod")
        .args(&["+x", &script_path])
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => {
            bail!(
                "[root-update] failed to make update script executable: {}",
                status
            );
        }
        Err(err) => {
            return Err(err.into());
        }
    }
    // Reject session changes observed before launch, but this snapshot is
    // best-effort: it is not atomic with shutdown in the detached script.
    if get_logged_in_uids() != logged_in_uids {
        bail!("[root-update] GUI session set changed before update launch");
    }
    if !crate::updater::has_no_active_conns_ipc() {
        bail!("[root-update] active session started before update launch");
    }
    if let Err(err) = Command::new("/bin/bash")
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    {
        return Err(err.into());
    }

    // The detached script owns the staging directory and rollback backups now.
    staging_dir.0.clear();
    log::info!("[root-update] Update script launched.");
    Ok(())
}

fn verified_dmg_update_source(verified_dmg: &VerifiedDmg) -> ResultType<UpdateSource> {
    verify_stored_dmg(verified_dmg)?;
    Ok(UpdateSource::VerifiedDmg {
        path: verified_dmg_path(verified_dmg)?.to_owned(),
        expected_sha256: verified_dmg.expected_sha256.clone(),
    })
}

pub fn get_double_click_time() -> u32 {
    // to-do: https://github.com/servo/core-foundation-rs/blob/786895643140fa0ee4f913d7b4aeb0c4626b2085/cocoa/src/appkit.rs#L2823
    500 as _
}

pub fn hide_dock() {
    unsafe {
        NSApp().setActivationPolicy_(NSApplicationActivationPolicyAccessory);
    }
}

#[inline]
#[allow(dead_code)]
fn get_server_start_time_of(p: &Process, path: &Path) -> Option<i64> {
    let cmd = p.cmd();
    if cmd.len() <= 1 {
        return None;
    }
    if &cmd[1] != "--server" {
        return None;
    }
    let Ok(cur) = std::fs::canonicalize(p.exe()) else {
        return None;
    };
    if &cur != path {
        return None;
    }
    Some(p.start_time() as _)
}

#[inline]
#[allow(dead_code)]
fn get_server_start_time(sys: &mut System, path: &Path) -> Option<(i64, Pid)> {
    sys.refresh_processes_specifics(ProcessRefreshKind::new());
    for (_, p) in sys.processes() {
        if let Some(t) = get_server_start_time_of(p, path) {
            return Some((t, p.pid() as _));
        }
    }
    None
}

pub fn handle_application_should_open_untitled_file() {
    hbb_common::log::debug!("icon clicked on finder");
    let x = std::env::args().nth(1).unwrap_or_default();
    if x == "--server" || x == "--cm" || x == "--tray" {
        std::thread::spawn(move || crate::handle_url_scheme("".to_lowercase()));
    }
}

/// Get all resolutions of the display. The resolutions are:
/// 1. Sorted by width and height in descending order, with duplicates removed.
/// 2. Filtered out if the width is less than 800 (800x600) if there are too many (e.g., >15).
/// 3. Contain HiDPI resolutions and the real resolutions.
///
/// We don't need to distinguish between HiDPI and real resolutions.
/// When the controlling side changes the resolution, it will call `change_resolution_directly()`.
/// `change_resolution_directly()` will try to use the HiDPI resolution first.
/// This is how teamviewer does it for now.
///
/// If we need to distinguish HiDPI and real resolutions, we can add a flag to the `Resolution` struct.
pub fn resolutions(name: &str) -> Vec<Resolution> {
    let mut v = vec![];
    if let Ok(display) = name.parse::<u32>() {
        let mut num = 0;
        unsafe {
            if YES == MacGetModeNum(display, &mut num) {
                let (mut widths, mut heights, mut _hidpis) =
                    (vec![0; num as _], vec![0; num as _], vec![NO; num as _]);
                let mut real_num = 0;
                if YES
                    == MacGetModes(
                        display,
                        widths.as_mut_ptr(),
                        heights.as_mut_ptr(),
                        _hidpis.as_mut_ptr(),
                        num,
                        &mut real_num,
                    )
                {
                    if real_num <= num {
                        v = (0..real_num)
                            .map(|i| Resolution {
                                width: widths[i as usize] as _,
                                height: heights[i as usize] as _,
                                ..Default::default()
                            })
                            .collect::<Vec<_>>();
                        // Sort by (w, h), desc
                        v.sort_by(|a, b| {
                            if a.width == b.width {
                                b.height.cmp(&a.height)
                            } else {
                                b.width.cmp(&a.width)
                            }
                        });
                        // Remove duplicates
                        v.dedup_by(|a, b| a.width == b.width && a.height == b.height);
                        // Filter out the ones that are less than width 800 (800x600) if there are too many.
                        // We can also do this filtering on the client side, but it is better not to change the client side to reduce the impact.
                        if v.len() > 15 {
                            // Most width > 800, so it's ok to remove the small ones.
                            v.retain(|r| r.width >= 800);
                        }
                        if v.len() > 15 {
                            // Ignore if the length is still too long.
                        }
                    }
                }
            }
        }
    }
    v
}

pub fn current_resolution(name: &str) -> ResultType<Resolution> {
    let display = name.parse::<u32>().map_err(|e| anyhow!(e))?;
    unsafe {
        let (mut width, mut height) = (0, 0);
        if NO == MacGetMode(display, &mut width, &mut height) {
            bail!("MacGetMode failed");
        }
        Ok(Resolution {
            width: width as _,
            height: height as _,
            ..Default::default()
        })
    }
}

pub fn change_resolution_directly(name: &str, width: usize, height: usize) -> ResultType<()> {
    let display = name.parse::<u32>().map_err(|e| anyhow!(e))?;
    unsafe {
        if NO == MacSetMode(display, width as _, height as _, true) {
            bail!("MacSetMode failed");
        }
    }
    Ok(())
}

pub fn check_super_user_permission() -> ResultType<bool> {
    unsafe { Ok(MacCheckAdminAuthorization() == YES) }
}

/// Unlock with administrator rights: `--unlock-settings <pid>` run as root
/// after the administrator prompt tells the root service that the window
/// `pid` may change the locked settings (neodeskapp/neodesk#542).
pub fn unlock_settings_as_admin(pid: u32) -> ResultType<bool> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    if exe.contains('\'') || exe.contains('"') || exe.contains('\\') {
        bail!("Unexpected characters in the app's path");
    }
    let script = format!(
        r#"do shell script "'{exe}' --unlock-settings {pid}" with prompt "{}" with administrator privileges"#,
        crate::lang::translate("Unlock Security Settings".to_owned()).replace('"', "")
    );
    let status = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .status()?;
    Ok(status.success())
}

/// The Allow button of the Server page: `--allow-server` as root, from root's
/// copy of the app, for the server the administrator's prompt names.
pub fn allow_server_as_admin() -> ResultType<bool> {
    let shown = crate::server_rights::Shown::of(&crate::ui_interface::options());
    let Some((shown, hosts)) = shown.and_then(|shown| shown.hosts().map(|hosts| (shown, hosts))) else {
        bail!("The server's address or key is missing, or its address isn't a plain one");
    };
    let app = crate::get_app_name();
    let program = service_copy::bundle(std::path::Path::new(service_copy::LIBRARY), &app)
        .join("Contents/MacOS")
        .join(&app);
    let word = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
    let command = format!("{} --allow-server {}", word(&program.to_string_lossy()), word(&shown.to_text()));
    let translate = |name: &str| crate::lang::translate(name.to_owned());
    let mut prompt = format!(
        "{} {}: {}",
        translate("nd-server-rights-ask").replacen("{}", &hosts, 1),
        translate("nd-set-key"),
        shown.key
    );
    // Only for the words: the command asks the server itself again
    if !shown.confirmed() {
        prompt = format!("{prompt}. {}", translate("nd-server-rights-unsure"));
    }
    let script = format!(
        "do shell script {} with prompt {} with administrator privileges",
        applescript_string(&command),
        applescript_string(&prompt)
    );
    Ok(std::process::Command::new("osascript").arg("-e").arg(script).status()?.success())
}

pub fn elevate(args: Vec<&str>, prompt: &str) -> ResultType<bool> {
    let cmd = std::env::current_exe()?;
    match cmd.to_str() {
        Some(cmd) => {
            let mut cmd_with_args = cmd.to_string();
            for arg in args {
                cmd_with_args = format!("{} {}", cmd_with_args, arg);
            }
            let script = format!(
                r#"do shell script "{}" with prompt "{}" with administrator privileges"#,
                cmd_with_args, prompt
            );
            match std::process::Command::new("osascript")
                .arg("-e")
                .arg(script)
                .arg(&get_active_username())
                .status()
            {
                Err(e) => {
                    bail!("Failed to run osascript: {}", e);
                }
                Ok(status) => Ok(status.success() && status.code() == Some(0)),
            }
        }
        None => {
            bail!("Failed to get current exe str");
        }
    }
}

pub struct WakeLock(Option<keepawake::AwakeHandle>);

impl WakeLock {
    pub fn new(display: bool, idle: bool, sleep: bool) -> Self {
        WakeLock(
            keepawake::Builder::new()
                .display(display)
                .idle(idle)
                .sleep(sleep)
                .create()
                .ok(),
        )
    }

    pub fn set_display(&mut self, display: bool) -> ResultType<()> {
        self.0
            .as_mut()
            .map(|h| h.set_display(display))
            .ok_or(anyhow!("no AwakeHandle"))?
    }
}

/// On the first start of the renamed app from /Applications: ends this
/// person's processes of the bundle of the app's old name and removes that
/// bundle when the person may (renamed_bundle.rs). A bundle only root may
/// remove (one the old app's updater installed) stays until the daemon
/// install, which the home page then offers, removes it.
pub fn retire_renamed_bundles() {
    let app_name = crate::get_app_name();
    let own_bundle = renamed_bundle::bundle_of(&app_name);
    let runs_installed = std::env::current_exe()
        .map(|exe| exe.starts_with(&own_bundle))
        .unwrap_or(false);
    let Some(bundle_id) = get_bundle_id() else {
        log::info!("Old bundles stay: this app has no bundle id");
        return;
    };
    if !runs_installed {
        log::info!("Old bundles stay: the app does not run from {own_bundle}");
        return;
    }
    let old_name = hbb_common::config::app_rename::old_app_name(&app_name);
    let started = std::fs::read_to_string(format!(
        "/Library/LaunchDaemons/{}_service.plist",
        crate::get_full_name()
    ))
    .ok()
    .and_then(|body| renamed_bundle::plist_bundle(&body));
    for bundle in renamed_bundle::renamed_bundles(&app_name, old_name, None) {
        let path = Path::new(&bundle);
        if !path.is_dir() {
            continue;
        }
        // The old daemon runs from it: the daemon install restarts the jobs
        // from this bundle and removes the old one as root
        if started.as_deref() == Some(bundle.as_str()) {
            log::info!("{bundle} runs the launchd jobs, the daemon install removes it");
            continue;
        }
        let id = read_bundle_plist_value(path, "CFBundleIdentifier").ok();
        if id.as_deref() != Some(bundle_id.as_str()) {
            log::info!("{bundle} stays: its bundle id is {id:?}, not {bundle_id}");
            continue;
        }
        let pattern = format!("{bundle}/Contents/MacOS/");
        let uid = unsafe { hbb_common::libc::getuid() }.to_string();
        Command::new("/usr/bin/pkill")
            .args(["-U", uid.as_str(), "-f", pattern.as_str()])
            .status()
            .ok();
        std::thread::sleep(std::time::Duration::from_secs(1));
        match std::fs::remove_dir_all(path) {
            Ok(()) => log::info!("Removed {bundle}, the app's bundle before the rename"),
            Err(err) => log::info!("{bundle} stays until the daemon install: {err}"),
        }
    }
}

/// Hands a neodesk:// link to the other NeoDesk app on this Mac, as on
/// Windows (link_handover.rs): Desktop starts the installed Companion with
/// one of the Companion's links, the Companion starts Desktop with one of
/// Desktop's. Both apps carry one bundle ID, so macOS may start either for
/// a link. The other app is the bundle its launchd daemon plist starts
/// (root's), else its generic bundle in /Applications; its program is
/// started directly with the link as its one argument. True when it
/// started.
pub fn hand_link_on(link: &str) -> bool {
    use super::link_handover;
    let exe = hbb_common::config::EXE_NAME;
    let read_bundle = |plist: String| {
        std::fs::read_to_string(plist)
            .ok()
            .and_then(|body| renamed_bundle::plist_bundle(&body))
    };
    let exists = |bundle: &'static str| std::path::Path::new(bundle).is_dir().then_some(bundle);
    let own_bundle = renamed_bundle::bundle_of(&crate::get_app_name());
    let shared = read_bundle(job_names::daemon_plist(&job_names::stem(exe, false)));
    let other = if crate::onboard::is_companion_package() {
        if !link_handover::may_hand_to_desktop(link) {
            return false;
        }
        link_handover::mac_desktop_bundle(
            shared.as_deref(),
            exists("/Applications/NeoDesk Desktop.app"),
            &own_bundle,
        )
        .map(str::to_owned)
    } else {
        if !link_handover::may_hand_over(link) {
            return false;
        }
        let own = read_bundle(job_names::daemon_plist(&job_names::stem(exe, true)));
        link_handover::mac_companion_bundle(
            own.as_deref(),
            shared.as_deref(),
            exists("/Applications/NeoDesk Companion.app"),
            &own_bundle,
        )
        .map(str::to_owned)
    };
    let Some(bundle) = other else {
        return false;
    };
    let Some(program) = link_handover::mac_bundle_program(&bundle)
        .filter(|program| std::path::Path::new(program).is_file())
    else {
        return false;
    };
    match std::process::Command::new(&program).arg(link).spawn() {
        Ok(_) => {
            log::info!("Handed a neodesk:// link to {bundle}");
            true
        }
        Err(err) => {
            log::warn!("{bundle} did not start: {err}");
            false
        }
    }
}

/// The name of this app's launchd jobs and IPC sockets: Desktop's
/// (`neodesk`), or the Companion's own (`neodesk-companion`) once it is off
/// the jobs it shared with Desktop (job_names.rs, neodesk#812).
pub fn job_stem() -> String {
    job_names::stem(hbb_common::config::EXE_NAME, uses_own_jobs())
}

/// Whether this app uses the Companion's own jobs and sockets: the
/// Companion, unless the shared daemon's plist still starts it and its own
/// is missing. Looked up again every few seconds, so a move shows soon.
pub fn uses_own_jobs() -> bool {
    use std::time::{Duration, Instant};
    static SEEN: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);
    if !crate::onboard::is_companion_package() {
        return false;
    }
    let mut seen = SEEN.lock().unwrap();
    if let Some((at, own)) = *seen {
        if at.elapsed() < Duration::from_secs(5) {
            return own;
        }
    }
    let own = !companion_on_shared_jobs();
    *seen = Some((Instant::now(), own));
    own
}

fn companion_on_shared_jobs() -> bool {
    let exe = hbb_common::config::EXE_NAME;
    let shared = std::fs::read_to_string(job_names::daemon_plist(&job_names::stem(exe, false))).ok();
    let own_exists = Path::new(&job_names::daemon_plist(&job_names::stem(exe, true))).exists();
    job_names::on_shared_jobs(
        shared.as_deref(),
        own_exists,
        &renamed_bundle::bundle_of(&crate::get_app_name()),
    )
}

/// Root commands that stop and remove the jobs the Companion shared with
/// Desktop, while they start the Companion.
fn leave_shared_jobs_commands(old_agent: bool) -> String {
    if !old_agent && !companion_on_shared_jobs() {
        return String::new();
    }
    let shared = job_names::stem(hbb_common::config::EXE_NAME, false);
    let agents = get_logged_in_uids()
        .iter()
        .map(|uid| {
            format!(
                "launchctl bootout gui/{uid}/{label} 2>/dev/null || true; ",
                label = job_names::agent_label(&shared)
            )
        })
        .collect::<String>();
    format!(
        "{agents}launchctl bootout system/{daemon} 2>/dev/null || true; rm -f '{daemon_plist}' '{agent_plist}';",
        daemon = job_names::daemon_label(&shared),
        daemon_plist = job_names::daemon_plist(&shared),
        agent_plist = job_names::agent_plist(&shared),
    )
}

/// In the root daemon of a Companion that still runs on the jobs it shared
/// with Desktop (installed before neodesk#812): once no update runs, moves
/// it to its own jobs (job_names.rs move_script). The update of an older
/// release that installed this one checks the shared jobs before it
/// commits, so the move waits for it.
fn move_to_own_jobs_later() {
    if !crate::onboard::is_companion_package() || !companion_on_shared_jobs() {
        return;
    }
    std::thread::spawn(|| {
        let bundle = renamed_bundle::bundle_of(&crate::get_app_name());
        std::thread::sleep(std::time::Duration::from_secs(120));
        loop {
            if !companion_on_shared_jobs() {
                return;
            }
            let siblings: Vec<String> = std::fs::read_dir(renamed_bundle::APPLICATIONS)
                .map(|dir| {
                    dir.filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            let siblings: Vec<&str> = siblings.iter().map(String::as_str).collect();
            if !job_names::update_leftovers(&bundle, &siblings) {
                break;
            }
            log::info!("An update runs; the move to the Companion's own jobs waits");
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
        // This program: root starts nothing from /Applications
        let service = std::env::current_exe()
            .map(|exe| exe.display().to_string())
            .unwrap_or_else(|_| format!("{bundle}/Contents/MacOS/service"));
        let script = job_names::move_script(
            hbb_common::config::EXE_NAME,
            &service,
            &get_logged_in_uids(),
        );
        let path = format!("/tmp/.neodesk-companion-move-{}.sh", std::process::id());
        if let Err(err) = write_plist_atomically(&path, &script) {
            log::error!("The move to the Companion's own jobs did not start: {err}");
            return;
        }
        log::info!("Moving the Companion to its own launchd jobs and sockets");
        // Its last step stops the shared daemon, this process, so it runs on
        // its own: no nohup, which refuses to start without a terminal
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/var/log/neodesk-companion-move.log");
        let started = match log_file {
            Ok(log_file) => {
                let errors = log_file.try_clone();
                let mut command = Command::new("/bin/sh");
                command
                    .arg(&path)
                    .stdin(std::process::Stdio::null())
                    .stdout(log_file);
                if let Ok(errors) = errors {
                    command.stderr(errors);
                }
                command.spawn()
            }
            Err(err) => Err(err),
        };
        if let Err(err) = started {
            log::error!("The move to the Companion's own jobs did not start: {err}");
        }
    });
}

pub(crate) fn get_bundle_id() -> Option<String> {
    unsafe {
        let bundle: id = msg_send![class!(NSBundle), mainBundle];
        if bundle.is_null() {
            return None;
        }

        let bundle_id: id = msg_send![bundle, bundleIdentifier];
        if bundle_id.is_null() {
            return None;
        }

        let c_str: *const std::os::raw::c_char = msg_send![bundle_id, UTF8String];
        if c_str.is_null() {
            return None;
        }

        let bundle_id_str = std::ffi::CStr::from_ptr(c_str)
            .to_string_lossy()
            .to_string();
        Some(bundle_id_str)
    }
}

#[cfg(test)]
mod network_error_tests {
    use super::is_host_unreachable_error;
    use hbb_common::{anyhow, libc, thiserror};

    #[derive(Debug, thiserror::Error)]
    #[error("transport error: {0}")]
    struct TransportError(#[source] std::io::Error);

    #[test]
    fn only_a_host_unreachable_error_uses_the_fast_retry() {
        for (code, expected) in [(libc::EHOSTUNREACH, true), (libc::ECONNREFUSED, false)] {
            let error = std::io::Error::from_raw_os_error(code);
            let error = anyhow::Error::new(TransportError(error)).context("connect");
            assert_eq!(is_host_unreachable_error(&error), expected);
        }
    }

    #[test]
    fn text_resembling_a_host_unreachable_error_is_not_an_os_error() {
        assert!(!is_host_unreachable_error(&anyhow::anyhow!(
            "No route to host (os error {})",
            libc::EHOSTUNREACH
        )));
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    /// The update scripts check the launchd jobs and IPC sockets the app
    /// has: labels and sockets are named after the executable (neodesk),
    /// not the app name, which has a space (NeoDesk Desktop). With the app
    /// name the readiness checks never passed and every update rolled back.
    #[test]
    fn the_update_script_checks_the_apps_own_jobs_and_sockets() {
        let script = PRIVILEGES_SCRIPTS_DIR
            .get_file("update.scpt")
            .and_then(|f| f.contents_utf8())
            .map(correct_app_name)
            .unwrap();
        let exe = hbb_common::config::EXE_NAME;
        for wanted in [
            format!("/Library/LaunchDaemons/sk.neode.{exe}_service.plist"),
            format!("/Library/LaunchAgents/sk.neode.{exe}_server.plist"),
            format!("sk.neode.{exe}_service"),
            hbb_common::config::Config::ipc_path_for_uid(0, "_service"),
            format!("/tmp/{exe}-$uid/ipc"),
        ] {
            assert!(script.contains(&wanted), "update.scpt lacks {wanted}");
        }
        assert!(!script.contains("com.carriez"), "a template label is left");
        // A temp folder named after the app would be two words for mktemp
        assert!(script.contains("/tmp/.neodeskupdate-verified.XXXXXX"));
    }

    #[test]
    fn every_privileged_script_gets_its_password_prompt() {
        for name in ["install.scpt", "update.scpt", "uninstall.scpt"] {
            let script = PRIVILEGES_SCRIPTS_DIR
                .get_file(name)
                .and_then(|f| f.contents_utf8())
                .unwrap();
            assert_eq!(script.matches(ADMIN_PROMPT_PLACEHOLDER).count(), 1, "{name}");
            let script = with_admin_prompt(&correct_app_name(script), "nd-mac-prompt-install");
            assert!(!script.contains(ADMIN_PROMPT_PLACEHOLDER), "{name}");
        }
        assert_eq!(PRIVILEGED_UPDATE_BODY.matches(ADMIN_PROMPT_PLACEHOLDER).count(), 1);
        assert_eq!(
            applescript_string(r#"Say "hi" \ there"#),
            r#""Say \"hi\" \\ there""#
        );
    }

    #[test]
    fn update_tree_rejects_framework_root_symlink() {
        let test_dir = std::env::temp_dir().join(format!(
            "rustdesk-update-tree-framework-link-test-{}-{}",
            std::process::id(),
            hbb_common::rand::random::<u64>()
        ));
        let app_dir = test_dir.join("RustDesk.app");
        let frameworks_dir = app_dir.join("Contents/Frameworks");
        let external_framework = test_dir.join("External.framework");
        std::fs::create_dir_all(&frameworks_dir).unwrap();
        std::fs::create_dir_all(&external_framework).unwrap();
        std::os::unix::fs::symlink(
            &external_framework,
            frameworks_dir.join("External.framework"),
        )
        .unwrap();

        let result = validate_update_tree(&app_dir, None);

        std::fs::remove_dir_all(test_dir).unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn update_tree_allows_internal_framework_symlink() {
        let test_dir = std::env::temp_dir().join(format!(
            "rustdesk-update-tree-internal-link-test-{}-{}",
            std::process::id(),
            hbb_common::rand::random::<u64>()
        ));
        let framework_dir = test_dir.join("RustDesk.app/Contents/Frameworks/Test.framework");
        let versions_dir = framework_dir.join("Versions");
        std::fs::create_dir_all(versions_dir.join("A")).unwrap();
        std::os::unix::fs::symlink("A", versions_dir.join("Current")).unwrap();

        let result = validate_update_tree(&test_dir.join("RustDesk.app"), None);

        std::fs::remove_dir_all(test_dir).unwrap();
        assert!(result.is_ok());
    }

    #[test]
    fn an_update_must_be_the_same_product_with_the_same_identifier() {
        let test_dir = std::env::temp_dir().join(format!(
            "rustdesk-update-identity-test-{}-{}",
            std::process::id(),
            hbb_common::rand::random::<u64>()
        ));
        let installed = test_dir.join("installed.app");
        let candidate = test_dir.join("candidate.app");
        let write = |app: &Path, bundle_id: &str, executable: &str| {
            std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            std::fs::write(app.join("Contents/MacOS").join("NeoDesk Desktop"), b"x").unwrap();
            std::fs::write(
                app.join("Contents/Info.plist"),
                format!("<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>{bundle_id}</string><key>CFBundleExecutable</key><string>{executable}</string></dict></plist>"),
            )
            .unwrap();
        };
        write(&installed, "sk.neode.neodesk", "NeoDesk Desktop");
        for (bundle_id, executable, accepted) in [
            ("sk.neode.neodesk", "NeoDesk Desktop", true),
            ("sk.neode.neodesk", "NeoDesk Companion", false),
            ("example.other", "NeoDesk Desktop", false),
        ] {
            write(&candidate, bundle_id, executable);
            assert_eq!(
                verify_update_app(&installed, &candidate, "NeoDesk Desktop").is_ok(),
                accepted,
                "{bundle_id} {executable}"
            );
        }

        std::fs::remove_dir_all(test_dir).unwrap();
    }
}

#[cfg(test)]
mod console_user_tests {
    use super::user_behind_root_owner;

    fn alice() -> Option<(String, u32)> {
        Some(("alice".to_owned(), 501))
    }

    #[test]
    fn root_owned_console_uses_the_session_user() {
        assert_eq!(user_behind_root_owner(|| Some(0), alice), alice());
    }

    #[test]
    fn user_owned_console_keeps_the_owner() {
        assert_eq!(user_behind_root_owner(|| Some(501), alice), None);
    }

    #[test]
    fn login_window_stays_root() {
        let login_window = || Some(("loginwindow".to_owned(), 0));
        assert_eq!(user_behind_root_owner(|| Some(0), login_window), None);
        assert_eq!(user_behind_root_owner(|| Some(0), || None), None);
    }

    #[test]
    fn who_names_each_account_once() {
        let text = "anna  console  Dec 25 09:00 \nben   console  Dec 25 09:10 \nanna  ttys001  Dec 25 09:12 (192.0.2.7)\n";
        assert_eq!(names_in_who(text).into_iter().collect::<Vec<_>>(), ["anna", "ben"]);
        assert!(names_in_who("").is_empty());
    }
}
