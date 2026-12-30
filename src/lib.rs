mod keyboard;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod keyboard_release;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod cm_remote_keys;
#[cfg(windows)]
mod cm_remote_keys_win;
/// cbindgen:ignore
pub mod platform;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use platform::{
    clip_cursor, get_cursor, get_cursor_data, get_cursor_pos, get_focused_display,
    set_cursor_pos, start_os_service,
};
#[cfg(not(any(target_os = "ios")))]
/// cbindgen:ignore
mod server;
mod auto_login;
#[cfg(not(any(target_os = "ios")))]
pub use self::server::*;
mod client;
mod lan;
#[cfg(not(any(target_os = "ios")))]
mod rendezvous_mediator;
#[cfg(not(any(target_os = "ios")))]
pub use self::rendezvous_mediator::*;
/// cbindgen:ignore
pub mod common;
#[cfg(not(any(target_os = "ios")))]
pub mod ipc;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    feature = "flutter"
)))]
pub mod ui;
pub(crate) mod update_metadata;
pub(crate) mod update_hash;
#[cfg(target_os = "macos")]
mod manual_update;
mod version;
pub use version::*;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
mod bridge_generated;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
pub mod flutter;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
pub mod flutter_ffi;
use common::*;
mod auth_2fa;
#[cfg(not(target_os = "ios"))]
mod clipboard;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod core_main;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod cli_assign;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod onboard;
/// The lock of the settings under Unlock (neodeskapp/neodesk#439).
pub(crate) mod settings_lock;
mod custom_server;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod install_standing;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod nd_chat;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod headless;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod signed_out;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod nd_screenshot;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod nd_tickets;
#[cfg(not(target_os = "ios"))]
mod nd_device_password;
mod nd_packet;
mod nd_login_error;
/// The oldest key exchange version the server accepts from a peer (kx_minimum.rs)
mod kx_minimum;
#[cfg(not(any(target_os = "ios")))]
mod id_server_udp;
/// Whether the server may use the service's full rights (server_rights.rs)
mod server_rights;
/// Tells the server when an administrator allows it or takes that back
#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
mod server_rights_audit;
mod lang;
mod own_name;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod port_forward;
pub(crate) mod port_forward_mux;
#[cfg(not(target_os = "ios"))]
mod tunnel_frames;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod tray;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod tray_menu;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod tray_chat;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod tray_model;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod whiteboard;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod updater;

mod ui_cm_interface;
mod ui_interface;
mod ui_session_interface;
mod restart_notice;
mod restart_watch;

mod hbbs_http;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod device_audit;
// Device verification with the security chip (#1465): the binding and
// challenge crypto, and the per-platform chip key.
pub mod attestation;
#[cfg(not(target_os = "ios"))]
mod telemetry;
mod idle_time;
mod telemetry_hybrid;
mod trusted_device;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod fleet;
// Only a Mac's background service takes work over it
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod root_channel;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod response;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod resource_control;
#[cfg(target_os = "linux")]
mod uninstall_linux;
mod dataprotection;

/// The monitor rule's screen helper on macOS (`--resource-screens`): Some
/// exit code when `args`, without the program, ask for it. The root service
/// is the bundle's `service` binary and starts that as the signed-in person
/// (neodeskapp/neodesk#837).
#[cfg(target_os = "macos")]
pub fn resource_screens(args: &[String]) -> Option<i32> {
    (args.first().map(String::as_str) == Some(resource_control::monitors::macos::ARG))
        .then(|| resource_control::monitors::macos::helper(&args[1..]))
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub mod clipboard_file;
mod clipboard_notice;

pub mod privacy_mode;

#[cfg(windows)]
pub mod virtual_display_manager;

mod kcp_stream;

/// The test program's init_crypto, before its first thread: starting libsodium
/// swaps the code of Poly1305, and a test that is encrypting at that moment
/// goes on with a state the new code can't read (hbb_common has the same).
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[used]
#[cfg_attr(target_os = "linux", link_section = ".init_array")]
#[cfg_attr(target_os = "macos", link_section = "__DATA,__mod_init_func")]
static START_SODIUM: extern "C" fn() = {
    extern "C" fn start() {
        hbb_common::sodiumoxide::init().expect("libsodium starts");
    }
    start
};
