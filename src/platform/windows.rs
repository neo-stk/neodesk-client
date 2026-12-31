use super::{CursorData, ResultType};
use crate::{
    common::PORTABLE_APPNAME_RUNTIME_ENV_KEY,
    custom_server::*,
    ipc,
    privacy_mode::win_topmost_window::{self, WIN_TOPMOST_INJECTED_PROCESS_EXE},
};
use hbb_common::{
    allow_err,
    anyhow::anyhow,
    bail,
    config::{self, Config},
    libc::{c_int, wchar_t},
    log,
    message_proto::{DisplayInfo, Resolution, WindowsSession},
    sleep,
    sysinfo::{Pid, System},
    timeout, tokio,
};
use std::{
    collections::HashMap,
    ffi::{CString, OsString},
    fs,
    io::{self, prelude::*},
    mem,
    os::{
        raw::c_ulong,
        windows::{ffi::OsStringExt, process::CommandExt},
    },
    path::*,
    ptr::null_mut,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    time::{Duration, Instant},
};
use wallpaper;
#[cfg(not(debug_assertions))]
use winapi::um::libloaderapi::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_USER_DIRS};
use winapi::{
    ctypes::c_void,
    shared::{minwindef::*, ntdef::NULL, windef::*, winerror::*},
    um::{
        errhandlingapi::GetLastError,
        handleapi::{CloseHandle, INVALID_HANDLE_VALUE},
        libloaderapi::{GetProcAddress, LoadLibraryExA, LOAD_LIBRARY_SEARCH_SYSTEM32},
        minwinbase::STILL_ACTIVE,
        processthreadsapi::{
            GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, OpenProcess,
            OpenProcessToken, ProcessIdToSessionId, PROCESS_INFORMATION, STARTUPINFOW,
        },
        securitybaseapi::{
            AllocateAndInitializeSid, DuplicateToken, EqualSid, FreeSid, GetTokenInformation,
        },
        shellapi::ShellExecuteW,
        sysinfoapi::{GetNativeSystemInfo, SYSTEM_INFO},
        winbase::*,
        wingdi::*,
        winnt::{
            SecurityImpersonation, TokenElevation, TokenGroups, TokenImpersonation, TokenType,
            DOMAIN_ALIAS_RID_ADMINS, ES_AWAYMODE_REQUIRED, ES_CONTINUOUS, ES_DISPLAY_REQUIRED,
            ES_SYSTEM_REQUIRED, HANDLE, PROCESS_ALL_ACCESS, PROCESS_QUERY_LIMITED_INFORMATION,
            PSID, SECURITY_BUILTIN_DOMAIN_RID, SECURITY_NT_AUTHORITY, SID_IDENTIFIER_AUTHORITY,
            TOKEN_ELEVATION, TOKEN_GROUPS, TOKEN_QUERY, TOKEN_TYPE,
        },
        winreg::HKEY_CURRENT_USER,
        winspool::{
            EnumPrintersW, GetDefaultPrinterW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL,
            PRINTER_INFO_1W,
        },
        winuser::*,
    },
};
use windows::Win32::{
    Foundation::{CloseHandle as WinCloseHandle, HANDLE as WinHANDLE},
    Security::{
        GetTokenInformation as WinGetTokenInformation, IsWellKnownSid, TokenUser,
        WinLocalSystemSid, TOKEN_QUERY as WIN_TOKEN_QUERY, TOKEN_USER,
    },
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    },
    System::Threading::{
        OpenProcess as WinOpenProcess, OpenProcessToken as WinOpenProcessToken,
        QueryFullProcessImageNameW as WinQueryFullProcessImageNameW,
        PROCESS_QUERY_LIMITED_INFORMATION as WIN_PROCESS_QUERY_LIMITED_INFORMATION,
    },
};
use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult},
};
use winreg::{enums::*, RegKey};

mod acl;
mod app_entry;
pub mod app_links;
mod install_background;
mod install_commands;
pub(crate) use install_commands::firewall_rules_override;
mod link_schemes;
mod installer_files;
mod installer_handoff;
pub mod install_progress;
mod installer_shell;
mod verified_update;
mod msi_registry;
pub mod service_profile;
pub(crate) use acl::{current_process_user_sid_string, sid_string, token_user_sid_string};
pub(crate) use acl::owner_and_dacl;
pub use acl::{grant_program_files, own_program_files};
use installer_files::ProtectedInstallFile;
use installer_handoff::{run_cmds, InstallCommands};
use installer_shell::{
    escape_nested_cmd_ampersands, shortcut_bytes, staged_file_commands,
    staged_tray_shortcut_commands, validate_install_value,
};
pub use verified_update::{
    copy_and_verify_update_file_sha256, schedule_current_verified_update_file_cleanup,
    update_to_verified, VerifiedUpdateFile,
};

pub const FLUTTER_RUNNER_WIN32_WINDOW_CLASS: &'static str = "FLUTTER_RUNNER_WIN32_WINDOW"; // main window, install window
pub const EXPLORER_EXE: &'static str = "explorer.exe";
pub const SET_FOREGROUND_WINDOW: &'static str = "SET_FOREGROUND_WINDOW";

const REG_NAME_INSTALL_DESKTOPSHORTCUTS: &str = "DESKTOPSHORTCUTS";
const REG_NAME_INSTALL_STARTMENUSHORTCUTS: &str = "STARTMENUSHORTCUTS";
pub const REG_NAME_INSTALL_PRINTER: &str = "PRINTER";
const REG_NAME_MSI_PRODUCT_CODE: &str = "MsiProductCode";
const REG_NAME_UNINSTALL_STRING: &str = "UninstallString";
const REG_NAME_WINDOWS_INSTALLER: &str = "WindowsInstaller";
const MSI_WINDOWS_INSTALLER_VALUE: u32 = 1;
const MSI_EXIT_SUCCESS_REBOOT_INITIATED: u32 = 1641;
const MSI_EXIT_SUCCESS_REBOOT_REQUIRED: u32 = 3010;
const HKLM_PREFIX: &str = "HKEY_LOCAL_MACHINE\\";

pub fn get_focused_display(displays: Vec<DisplayInfo>) -> Option<usize> {
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut rect: RECT = mem::zeroed();
        if GetWindowRect(hwnd, &mut rect as *mut RECT) == 0 {
            return None;
        }
        displays.iter().position(|display| {
            let center_x = rect.left + (rect.right - rect.left) / 2;
            let center_y = rect.top + (rect.bottom - rect.top) / 2;
            center_x >= display.x
                && center_x < display.x + display.width
                && center_y >= display.y
                && center_y < display.y + display.height
        })
    }
}

pub fn get_cursor_pos() -> Option<(i32, i32)> {
    unsafe {
        let mut out = mem::MaybeUninit::<POINT>::uninit();
        if GetCursorPos(out.as_mut_ptr()) == FALSE {
            return None;
        }
        let out = out.assume_init();
        Some((out.x, out.y))
    }
}

pub fn set_cursor_pos(x: i32, y: i32) -> bool {
    unsafe {
        if SetCursorPos(x, y) == FALSE {
            let err = GetLastError();
            log::warn!("SetCursorPos failed: x={}, y={}, error_code={}", x, y, err);
            return false;
        }
        true
    }
}

/// Clip cursor to a rectangle. Pass None to unclip.
pub fn clip_cursor(rect: Option<(i32, i32, i32, i32)>) -> bool {
    unsafe {
        let result = match rect {
            Some((left, top, right, bottom)) => {
                let r = RECT {
                    left,
                    top,
                    right,
                    bottom,
                };
                ClipCursor(&r)
            }
            None => ClipCursor(std::ptr::null()),
        };
        if result == FALSE {
            let err = GetLastError();
            log::warn!("ClipCursor failed: rect={:?}, error_code={}", rect, err);
            return false;
        }
        true
    }
}

pub fn reset_input_cache() {}

pub fn get_cursor() -> ResultType<Option<u64>> {
    unsafe {
        #[allow(invalid_value)]
        let mut ci: CURSORINFO = mem::MaybeUninit::uninit().assume_init();
        ci.cbSize = std::mem::size_of::<CURSORINFO>() as _;
        if crate::portable_service::client::get_cursor_info(&mut ci) == FALSE {
            return Err(io::Error::last_os_error().into());
        }
        if ci.flags & CURSOR_SHOWING == 0 {
            Ok(None)
        } else {
            Ok(Some(ci.hCursor as _))
        }
    }
}

struct IconInfo(ICONINFO);

impl IconInfo {
    fn new(icon: HICON) -> ResultType<Self> {
        unsafe {
            #[allow(invalid_value)]
            let mut ii = mem::MaybeUninit::uninit().assume_init();
            if GetIconInfo(icon, &mut ii) == FALSE {
                Err(io::Error::last_os_error().into())
            } else {
                let ii = Self(ii);
                if ii.0.hbmMask.is_null() {
                    bail!("Cursor bitmap handle is NULL");
                }
                return Ok(ii);
            }
        }
    }

    fn is_color(&self) -> bool {
        !self.0.hbmColor.is_null()
    }
}

impl Drop for IconInfo {
    fn drop(&mut self) {
        unsafe {
            if !self.0.hbmColor.is_null() {
                DeleteObject(self.0.hbmColor as _);
            }
            if !self.0.hbmMask.is_null() {
                DeleteObject(self.0.hbmMask as _);
            }
        }
    }
}

// https://github.com/TurboVNC/tightvnc/blob/a235bae328c12fd1c3aed6f3f034a37a6ffbbd22/vnc_winsrc/winvnc/vncEncoder.cpp
// https://github.com/TigerVNC/tigervnc/blob/master/win/rfb_win32/DeviceFrameBuffer.cxx
pub fn get_cursor_data(hcursor: u64) -> ResultType<CursorData> {
    unsafe {
        let mut ii = IconInfo::new(hcursor as _)?;
        let bm_mask = get_bitmap(ii.0.hbmMask)?;
        let mut width = bm_mask.bmWidth;
        let mut height = if ii.is_color() {
            bm_mask.bmHeight
        } else {
            bm_mask.bmHeight / 2
        };
        let cbits_size = width * height * 4;
        if cbits_size < 16 {
            bail!("Invalid icon: too small"); // solve some crash
        }
        let mut cbits: Vec<u8> = Vec::new();
        cbits.resize(cbits_size as _, 0);
        let mut mbits: Vec<u8> = Vec::new();
        mbits.resize((bm_mask.bmWidthBytes * bm_mask.bmHeight) as _, 0);
        let r = GetBitmapBits(ii.0.hbmMask, mbits.len() as _, mbits.as_mut_ptr() as _);
        if r == 0 {
            bail!("Failed to copy bitmap data");
        }
        if r != (mbits.len() as i32) {
            bail!(
                "Invalid mask cursor buffer size, got {} bytes, expected {}",
                r,
                mbits.len()
            );
        }
        let do_outline;
        if ii.is_color() {
            get_rich_cursor_data(ii.0.hbmColor, width, height, &mut cbits)?;
            do_outline = fix_cursor_mask(
                &mut mbits,
                &mut cbits,
                width as _,
                height as _,
                bm_mask.bmWidthBytes as _,
            );
        } else {
            do_outline = handleMask(
                cbits.as_mut_ptr(),
                mbits.as_ptr(),
                width,
                height,
                bm_mask.bmWidthBytes,
                bm_mask.bmHeight,
            ) > 0;
        }
        if do_outline {
            let mut outline = Vec::new();
            outline.resize(((width + 2) * (height + 2) * 4) as _, 0);
            drawOutline(
                outline.as_mut_ptr(),
                cbits.as_ptr(),
                width,
                height,
                outline.len() as _,
            );
            cbits = outline;
            width += 2;
            height += 2;
            ii.0.xHotspot += 1;
            ii.0.yHotspot += 1;
        }

        Ok(CursorData {
            id: hcursor,
            colors: cbits.into(),
            hotx: ii.0.xHotspot as _,
            hoty: ii.0.yHotspot as _,
            width: width as _,
            height: height as _,
            ..Default::default()
        })
    }
}

#[inline]
fn get_bitmap(handle: HBITMAP) -> ResultType<BITMAP> {
    unsafe {
        let mut bm: BITMAP = mem::zeroed();
        if GetObjectA(
            handle as _,
            std::mem::size_of::<BITMAP>() as _,
            &mut bm as *mut BITMAP as *mut _,
        ) == FALSE
        {
            return Err(io::Error::last_os_error().into());
        }
        if bm.bmPlanes != 1 {
            bail!("Unsupported multi-plane cursor");
        }
        if bm.bmBitsPixel != 1 {
            bail!("Unsupported cursor mask format");
        }
        Ok(bm)
    }
}

struct DC(HDC);

impl DC {
    fn new() -> ResultType<Self> {
        unsafe {
            let dc = GetDC(0 as _);
            if dc.is_null() {
                bail!("Failed to get a drawing context");
            }
            Ok(Self(dc))
        }
    }
}

impl Drop for DC {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                ReleaseDC(0 as _, self.0);
            }
        }
    }
}

struct CompatibleDC(HDC);

impl CompatibleDC {
    fn new(existing: HDC) -> ResultType<Self> {
        unsafe {
            let dc = CreateCompatibleDC(existing);
            if dc.is_null() {
                bail!("Failed to get a compatible drawing context");
            }
            Ok(Self(dc))
        }
    }
}

impl Drop for CompatibleDC {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                DeleteDC(self.0);
            }
        }
    }
}

struct BitmapDC(CompatibleDC, HBITMAP);

impl BitmapDC {
    fn new(hdc: HDC, hbitmap: HBITMAP) -> ResultType<Self> {
        unsafe {
            let dc = CompatibleDC::new(hdc)?;
            let oldbitmap = SelectObject(dc.0, hbitmap as _) as HBITMAP;
            if oldbitmap.is_null() {
                bail!("Failed to select CompatibleDC");
            }
            Ok(Self(dc, oldbitmap))
        }
    }

    fn dc(&self) -> HDC {
        (self.0).0
    }
}

impl Drop for BitmapDC {
    fn drop(&mut self) {
        unsafe {
            if !self.1.is_null() {
                SelectObject((self.0).0, self.1 as _);
            }
        }
    }
}

#[inline]
fn get_rich_cursor_data(
    hbm_color: HBITMAP,
    width: i32,
    height: i32,
    out: &mut Vec<u8>,
) -> ResultType<()> {
    unsafe {
        let dc = DC::new()?;
        let bitmap_dc = BitmapDC::new(dc.0, hbm_color)?;
        if get_di_bits(out.as_mut_ptr(), bitmap_dc.dc(), hbm_color, width, height) > 0 {
            bail!("Failed to get di bits: {}", io::Error::last_os_error());
        }
    }
    Ok(())
}

fn fix_cursor_mask(
    mbits: &mut Vec<u8>,
    cbits: &mut Vec<u8>,
    width: usize,
    height: usize,
    bm_width_bytes: usize,
) -> bool {
    let mut pix_idx = 0;
    for _ in 0..height {
        for _ in 0..width {
            if cbits[pix_idx + 3] != 0 {
                return false;
            }
            pix_idx += 4;
        }
    }

    let packed_width_bytes = (width + 7) >> 3;
    let bm_size = mbits.len();
    let c_size = cbits.len();

    // Pack and invert bitmap data (mbits)
    // borrow from tigervnc
    for y in 0..height {
        for x in 0..packed_width_bytes {
            let a = y * packed_width_bytes + x;
            let b = y * bm_width_bytes + x;
            if a < bm_size && b < bm_size {
                mbits[a] = !mbits[b];
            }
        }
    }

    // Replace "inverted background" bits with black color to ensure
    // cross-platform interoperability. Not beautiful but necessary code.
    // borrow from tigervnc
    let bytes_row = width << 2;
    for y in 0..height {
        let mut bitmask: u8 = 0x80;
        for x in 0..width {
            let mask_idx = y * packed_width_bytes + (x >> 3);
            if mask_idx < bm_size {
                let pix_idx = y * bytes_row + (x << 2);
                if (mbits[mask_idx] & bitmask) == 0 {
                    for b1 in 0..4 {
                        let a = pix_idx + b1;
                        if a < c_size {
                            if cbits[a] != 0 {
                                mbits[mask_idx] ^= bitmask;
                                for b2 in b1..4 {
                                    let b = pix_idx + b2;
                                    if b < c_size {
                                        cbits[b] = 0x00;
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
            }
            bitmask >>= 1;
            if bitmask == 0 {
                bitmask = 0x80;
            }
        }
    }

    // borrow from noVNC
    let mut pix_idx = 0;
    for y in 0..height {
        for x in 0..width {
            let mask_idx = y * packed_width_bytes + (x >> 3);
            let mut alpha = 255;
            if mask_idx < bm_size {
                if (mbits[mask_idx] << (x & 0x7)) & 0x80 == 0 {
                    alpha = 0;
                }
            }
            let a = cbits[pix_idx + 2];
            let b = cbits[pix_idx + 1];
            let c = cbits[pix_idx];
            cbits[pix_idx] = a;
            cbits[pix_idx + 1] = b;
            cbits[pix_idx + 2] = c;
            cbits[pix_idx + 3] = alpha;
            pix_idx += 4;
        }
    }
    return true;
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(arguments: Vec<OsString>) {
    if let Err(e) = run_service(arguments) {
        log::error!("run_service failed: {}", e);
    }
}

/// Set when Windows asks the service to stop. The service loop checks it on
/// every round, so a stop works even when the service's pipe could not be
/// made (L485).
static SERVICE_STOP_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// How long the service waits before it tries again to make its pipe.
const SERVICE_PIPE_RETRY: Duration = Duration::from_secs(10);

/// Whether Windows confirms that this client's service is missing.
pub fn is_self_service_missing() -> bool {
    use windows_service::{
        service::ServiceAccess,
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    let registration = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| {
            manager.open_service(crate::get_app_name(), ServiceAccess::QUERY_STATUS)
        })
        .map(|_| ());
    service_registration_is_missing(registration)
}

fn service_registration_is_missing(registration: Result<(), windows_service::Error>) -> bool {
    matches!(
        registration,
        Err(windows_service::Error::Winapi(error))
            if error.raw_os_error() == Some(windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST.0 as i32)
    )
}

#[cfg(test)]
mod service_registration_tests {
    use super::*;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SERVICE_DOES_NOT_EXIST};

    #[test]
    fn only_a_missing_registration_allows_service_installation() {
        let query_error = |code| Err(windows_service::Error::Winapi(
            std::io::Error::from_raw_os_error(code),
        ));
        assert!(!service_registration_is_missing(Ok(())));
        assert!(!service_registration_is_missing(query_error(ERROR_ACCESS_DENIED.0 as i32)));
        assert!(service_registration_is_missing(query_error(ERROR_SERVICE_DOES_NOT_EXIST.0 as i32)));
    }
}

/// Starts the client's registered service with this process's rights.
pub fn start_self_service() -> ResultType<()> {
    use windows_service::{
        service::ServiceAccess,
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager.open_service(crate::get_app_name(), ServiceAccess::START)?;
    service.start(&[] as &[&std::ffi::OsStr])?;
    Ok(())
}

/// Starts the client's registered but stopped service, the least-privileged
/// way that works (L486): with this account's rights when the service lets
/// it, else through one elevated run of this program with `--start-service`,
/// whose prompt names NeoDesk. The window stays open and turns Ready once
/// the service serves.
pub fn start_self_service_or_elevate() -> ResultType<()> {
    match start_self_service() {
        Ok(()) => Ok(()),
        Err(err) => {
            log::info!("Starting the service needs administrator rights: {err}");
            if !elevate("--start-service")? {
                bail!("the administrator prompt to start the service was declined");
            }
            Ok(())
        }
    }
}

pub fn start_os_service() {
    if let Err(e) =
        windows_service::service_dispatcher::start(crate::get_app_name(), ffi_service_main)
    {
        log::error!("start_service failed: {}", e);
    }
}

const SERVICE_TYPE: ServiceType = ServiceType::OWN_PROCESS;

extern "C" {
    fn get_current_session(rdp: BOOL) -> DWORD;
    fn LaunchProcessWin(
        cmd: *const u16,
        session_id: DWORD,
        as_user: BOOL,
        show: BOOL,
        token_pid: &mut DWORD,
    ) -> HANDLE;
    fn GetSessionUserTokenWin(
        lphUserToken: LPHANDLE,
        dwSessionId: DWORD,
        as_user: BOOL,
        token_pid: &mut DWORD,
    ) -> BOOL;
    fn selectInputDesktop() -> BOOL;
    fn inputDesktopSelected() -> BOOL;
    fn is_windows_server() -> BOOL;
    fn handleMask(
        out: *mut u8,
        mask: *const u8,
        width: i32,
        height: i32,
        bmWidthBytes: i32,
        bmHeight: i32,
    ) -> i32;
    fn drawOutline(out: *mut u8, in_: *const u8, width: i32, height: i32, out_size: i32);
    fn get_di_bits(out: *mut u8, dc: HDC, hbmColor: HBITMAP, width: i32, height: i32) -> i32;
    fn blank_screen(v: BOOL);
    fn win32_enable_lowlevel_keyboard(hwnd: HWND) -> i32;
    fn win32_disable_lowlevel_keyboard(hwnd: HWND);
    fn win_stop_system_key_propagate(v: BOOL);
    fn is_win_down() -> BOOL;
    fn is_local_system() -> BOOL;
    fn alloc_console_and_redirect();
    fn is_service_running_w(svc_name: *const u16) -> bool;
}

pub fn get_current_session_id(share_rdp: bool) -> DWORD {
    unsafe { get_current_session(if share_rdp { TRUE } else { FALSE }) }
}

#[inline]
fn resolve_expected_active_session_id_for_service(session_id: u32) -> Option<u32> {
    let share_rdp_enabled = is_share_rdp();
    if get_available_sessions(false)
        .iter()
        .any(|e| e.sid == session_id)
    {
        return Some(session_id);
    }
    let current_active_session =
        unsafe { get_current_session(if share_rdp_enabled { TRUE } else { FALSE }) };
    if current_active_session == u32::MAX {
        None
    } else {
        Some(current_active_session)
    }
}

#[inline]
fn authorize_service_scoped_ipc_connection(
    stream: &ipc::Connection,
    expected_active_session_id: Option<u32>,
) -> bool {
    let (authorized, peer_pid, peer_session_id, peer_is_system) =
        stream.service_authorization_status_for_session(expected_active_session_id);
    if !authorized {
        ipc::log_rejected_windows_ipc_connection(
            crate::POSTFIX_SERVICE,
            peer_pid,
            peer_session_id,
            expected_active_session_id,
            peer_is_system,
            None,
        );
        return false;
    }
    if let Err(err) =
        ipc::ensure_peer_executable_matches_current_by_pid_opt(peer_pid, crate::POSTFIX_SERVICE)
    {
        log::warn!(
                "Rejected unauthorized connection on protected service-scoped IPC channel due to executable mismatch: postfix={}, peer_pid={:?}, err={}",
                crate::POSTFIX_SERVICE,
                peer_pid,
                err
            );
        return false;
    }
    true
}

extern "system" {
    fn BlockInput(v: BOOL) -> BOOL;
}

#[tokio::main(flavor = "current_thread")]
async fn run_service(_arguments: Vec<OsString>) -> ResultType<()> {
    let event_handler = move |control_event| -> ServiceControlHandlerResult {
        log::info!("Got service control event: {:?}", control_event);
        match control_event {
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
                SERVICE_STOP_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
                // Wakes the loop at once when the service's pipe works
                send_close(crate::POSTFIX_SERVICE).ok();
                ServiceControlHandlerResult::NoError
            }
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    // Register system service event handler
    let status_handle = service_control_handler::register(crate::get_app_name(), event_handler)?;

    let next_status = ServiceStatus {
        // Should match the one from system service registry
        service_type: SERVICE_TYPE,
        // The new state
        current_state: ServiceState::Running,
        // Accept stop events when running
        controls_accepted: ServiceControlAccept::STOP,
        // Used to report an error when starting or stopping only, otherwise must be zero
        exit_code: ServiceExitCode::Win32(0),
        // Only used for pending states, otherwise must be zero
        checkpoint: 0,
        // Only used for pending states, otherwise must be zero
        wait_hint: Duration::default(),
        process_id: None,
    };

    // Tell the system that the service is running now
    status_handle.set_service_status(next_status)?;

    take_over_settings();
    crate::device_audit::start(true);
    crate::device_audit::service_started();
    note_installed_version();
    let served = serve().await;
    if let Err(err) = &served {
        log::error!("The service stops: {err}");
    }
    crate::device_audit::service_stopped();
    #[cfg(feature = "flutter")]
    crate::server::printer_service::close();
    // Always reported, so Windows never keeps a service that no longer
    // takes control requests as running
    status_handle.set_service_status(ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: if served.is_ok() {
            ServiceExitCode::Win32(0)
        } else {
            ServiceExitCode::ServiceSpecific(1)
        },
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    })?;
    served
}

/// How long the person's settings may take to read.
const SETTINGS_LIMIT: Duration = Duration::from_secs(20);

/// Takes over the settings of the person who installed the app, when the
/// installer asks for it (install_commands::IMPORT_FILE_NAME). Before anything
/// else in the service reads its settings, and only once: the request goes
/// first. It reads copies of the files, made within [`SETTINGS_LIMIT`].
fn take_over_settings() {
    let Some(file) = std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(install_commands::IMPORT_FILE_NAME))
    else {
        return;
    };
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                log::error!("Can't read {}: {err}", file.display());
            }
            return;
        }
    };
    if let Err(err) = std::fs::remove_file(&file) {
        log::error!("Can't remove {}, the settings are not taken over: {err}", file.display());
        return;
    }
    let Some((path, administrator)) = install_commands::read_import_file(&text) else {
        log::error!("{} names no settings file", file.display());
        return;
    };
    // Off this thread also because the release asks other processes with a
    // runtime of its own, and this function runs inside one
    let taken = install_background::in_time(
        SETTINGS_LIMIT,
        move || {
            crate::core_main::release_for_import();
            installer_handoff::directory::copy_settings(Path::new(&path))
        },
        move |copy| match copy {
            Ok(copy) => {
                crate::core_main::import_config(&copy.config().to_string_lossy(), administrator)
            }
            Err(err) => log::error!("The settings were not taken over: {err}"),
        },
    );
    if taken.is_none() {
        log::error!("The settings were not taken over: reading them took too long");
    }
}

/// The service's work until a stop: it keeps the server process of the
/// active session running and takes requests on its pipe. When the pipe
/// can't be made (another process holds its name), it says so in its log
/// and the Application log and keeps trying, and still stops on request.
async fn serve() -> ResultType<()> {
    let mut session_id = session_to_serve();
    log::info!("session id {}", session_id);
    let mut h_process = launch_server(session_id, true).await.unwrap_or(NULL);
    let started = Instant::now();
    let mut tray_check_at = Some(started + Duration::from_secs(5));
    // neodesk:// and the marker font next to the other NeoDesk app (#812)
    let mut links_check_at = started;
    let mut entry_check_at = Some(started + app_entry::RESTORE_AFTER);
    let mut incoming = None;
    let mut pipe_retry_at = Instant::now();
    let mut pipe_failed = false;
    let mut stored_usid = None;
    loop {
        if SERVICE_STOP_REQUESTED.load(std::sync::atomic::Ordering::SeqCst) {
            log::info!("stop requested");
            break;
        }
        if tray_check_at.map_or(false, |at| Instant::now() >= at) {
            tray_check_at = bring_back_tray(session_id, started.elapsed())
                .then(|| Instant::now() + Duration::from_secs(10));
        }
        if Instant::now() >= links_check_at {
            app_links::settle_installed();
            installer_handoff::directory::clean_up_in_the_background();
            links_check_at = Instant::now() + Duration::from_secs(600);
        }
        if entry_check_at.is_some_and(|at| Instant::now() >= at) {
            entry_check_at = None;
            app_entry::restore();
        }
        if incoming.is_none() && Instant::now() >= pipe_retry_at {
            match ipc::new_listener(crate::POSTFIX_SERVICE).await {
                Ok(listener) => {
                    if pipe_failed {
                        log::info!("The service's pipe works again");
                    }
                    incoming = Some(listener);
                }
                Err(err) => {
                    if !pipe_failed {
                        let message = format!(
                            "The NeoDesk service could not make its pipe and tries again every {} s: {err}",
                            SERVICE_PIPE_RETRY.as_secs()
                        );
                        log::error!("{message}");
                        hbb_common::platform::windows::write_application_event(
                            &crate::get_app_name(),
                            false,
                            2,
                            &message,
                        );
                        pipe_failed = true;
                    }
                    pipe_retry_at = Instant::now() + SERVICE_PIPE_RETRY;
                }
            }
        }
        let sids: Vec<_> = get_available_sessions(false)
            .iter()
            .map(|e| e.sid)
            .collect();
        if !sids.contains(&session_id) || !is_share_rdp() {
            let current_active_session = session_to_serve();
            if session_id != current_active_session {
                session_id = current_active_session;
                // https://github.com/rustdesk/rustdesk/discussions/10039
                let count = ipc::get_port_forward_session_count(1000).await.unwrap_or(0);
                if count == 0 {
                    h_process = launch_server(session_id, true).await.unwrap_or(NULL);
                }
            }
        }
        // None: no request within the interval
        let res = match incoming.as_mut() {
            Some(incoming) => timeout(super::SERVICE_INTERVAL, incoming.next()).await.ok(),
            None => {
                hbb_common::sleep(super::SERVICE_INTERVAL as f32 / 1000.).await;
                None
            }
        };
        match res {
            Some(res) => match res {
                Some(Ok(stream)) => {
                    let mut stream = ipc::Connection::new(stream);
                    // Keep IPC authorization consistent with the session we are currently serving.
                    // Recompute expected session right before authorization to avoid using a stale
                    // session_id after awaiting incoming.next().
                    let expected_active_session_id =
                        resolve_expected_active_session_id_for_service(session_id);
                    if !authorize_service_scoped_ipc_connection(&stream, expected_active_session_id)
                    {
                        continue;
                    }
                    if let Ok(Some(data)) = stream.next_timeout(1000).await {
                        match data {
                            ipc::Data::Close => {
                                log::info!("close received");
                                break;
                            }
                            ipc::Data::SAS => {
                                send_sas();
                            }
                            ipc::Data::UserSid(usid) => {
                                if let Some(usid) = usid {
                                    if session_id != usid {
                                        log::info!(
                                            "session changed from {} to {}",
                                            session_id,
                                            usid
                                        );
                                        session_id = usid;
                                        stored_usid = Some(session_id);
                                        h_process =
                                            launch_server(session_id, true).await.unwrap_or(NULL);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            None => {
                // timeout
                unsafe {
                    let tmp = session_to_serve();
                    if tmp == 0xFFFFFFFF {
                        continue;
                    }
                    let mut close_sent = false;
                    if tmp != session_id && stored_usid != Some(session_id) {
                        log::info!("session changed from {} to {}", session_id, tmp);
                        session_id = tmp;
                        let count = ipc::get_port_forward_session_count(1000).await.unwrap_or(0);
                        if count == 0 {
                            send_close_async("").await.ok();
                            close_sent = true;
                        }
                    }
                    let mut exit_code: DWORD = 0;
                    if h_process.is_null()
                        || (GetExitCodeProcess(h_process, &mut exit_code) == TRUE
                            && exit_code != STILL_ACTIVE
                            && CloseHandle(h_process) == TRUE)
                    {
                        match launch_server(session_id, !close_sent).await {
                            Ok(ptr) => {
                                h_process = ptr;
                            }
                            Err(err) => {
                                log::error!("Failed to launch server: {}", err);
                            }
                        }
                    }
                }
            }
        }
    }

    if !h_process.is_null() {
        send_close_async("").await.ok();
        unsafe { CloseHandle(h_process) };
    }
    Ok(())
}

/// The session the service runs the server process in: the active
/// console or Remote Desktop session (get_current_session), but the
/// person's Remote Desktop session while the console shows the sign-in
/// screen (platform/person_session.rs session_to_serve). The viewer can
/// still switch under Windows sessions; the loop keeps that pick.
fn session_to_serve() -> DWORD {
    preferred_session(is_share_rdp())
}

/// The session of the person signed in at the console or over Remote
/// Desktop, for running something as them: [`session_to_serve`] with
/// Remote Desktop sessions always counted.
pub fn signed_in_session() -> DWORD {
    preferred_session(true)
}

fn preferred_session(share_rdp: bool) -> DWORD {
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
    let current = get_current_session_id(share_rdp);
    let current_user = if share_rdp && current != u32::MAX {
        get_session_username(current)
    } else {
        String::new()
    };
    // Sessions are listed only when the console shows the sign-in screen
    let served = if share_rdp
        && current != u32::MAX
        && !super::person_session::signed_in(&current_user)
    {
        super::person_session::session_to_serve(
            current,
            &current_user,
            &active_session_users(),
            share_rdp,
        )
    } else {
        current
    };
    let moved = if served != current { served } else { u32::MAX };
    if SAID.swap(moved, std::sync::atomic::Ordering::Relaxed) != moved && moved != u32::MAX {
        log::info!(
            "Session {current} shows the sign-in screen; using session {served} of the person signed in there"
        );
    }
    served
}

/// Starts the tray in `session`, or the person's session beside it
/// ([`person_session_for`]), as the person signed in there, after the
/// service came up: an install or update ended the person's tray (L528).
/// The tray runs with the token of the person's explorer, so never
/// elevated (L540). True to look again later: nobody is signed in yet, or
/// starting it failed.
fn bring_back_tray(session: DWORD, since_start: Duration) -> bool {
    // NeoDesk Headless has no tray: nobody sits at the computer
    if crate::headless::ENABLED
        || since_start > crate::tray::SERVICE_TRAY_WINDOW
        || config::is_outgoing_only()
    {
        return false;
    }
    // The person's session: the one served, or theirs over Remote Desktop
    // while the served one shows the sign-in screen (neodesk#821)
    let session = person_session_for(session).unwrap_or(session);
    let app_exe_name = format!("{}.exe", crate::get_exe_name());
    let tray_sessions = crate::platform::get_pids_of_process_with_args(&app_exe_name, &["--tray"])
        .iter()
        .filter_map(|pid| get_session_id_of_process(pid.as_u32()))
        .collect::<Vec<_>>();
    if !crate::tray::service_starts_tray(session, &tray_sessions, since_start) {
        // A tray runs there, or nobody can see one yet
        return session == 0 || session == u32::MAX;
    }
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    match run_exe_in_session(&exe.to_string_lossy(), vec!["--tray"], session, true) {
        Ok(_) => {
            log::info!("Started the tray in session {session}");
            false
        }
        Err(err) => {
            log::warn!("The tray did not start in session {session}: {err}");
            true
        }
    }
}

async fn launch_server(session_id: DWORD, close_first: bool) -> ResultType<HANDLE> {
    if close_first {
        // in case started some elsewhere
        send_close_async("").await.ok();
    }
    let cmd = format!(
        "\"{}\" --server",
        std::env::current_exe()?.to_str().unwrap_or("")
    );
    launch_privileged_process(session_id, &cmd)
}

pub fn launch_privileged_process(session_id: DWORD, cmd: &str) -> ResultType<HANDLE> {
    use std::os::windows::ffi::OsStrExt;
    let wstr: Vec<u16> = std::ffi::OsStr::new(&cmd)
        .encode_wide()
        .chain(Some(0).into_iter())
        .collect();
    let wstr = wstr.as_ptr();
    let mut token_pid = 0;
    let h = unsafe { LaunchProcessWin(wstr, session_id, FALSE, FALSE, &mut token_pid) };
    if h.is_null() {
        log::error!(
            "Failed to launch privileged process: {}",
            io::Error::last_os_error()
        );
        if token_pid == 0 {
            log::error!("No process winlogon.exe");
        }
    }
    Ok(h)
}

pub fn run_as_user(arg: Vec<&str>) -> ResultType<Option<std::process::Child>> {
    run_exe_in_cur_session(std::env::current_exe()?.to_str().unwrap_or(""), arg, false)
}

/// [`run_as_user`], in the person's session when it is another one than
/// this process's (see [`person_session_beside_own`]).
pub fn run_as_person(arg: Vec<&str>, session: Option<u32>) -> ResultType<Option<std::process::Child>> {
    match session {
        Some(session) => run_exe_in_session(
            std::env::current_exe()?.to_str().unwrap_or(""),
            arg,
            session,
            false,
        ),
        None => run_as_user(arg),
    }
}

/// Starts this program with a window for the person signed in to this
/// computer, on their desktop and with their rights, also from the service's
/// server process. Err when nobody is signed in: then nothing starts.
pub fn run_window_as_person(args: Vec<&str>) -> ResultType<()> {
    if !is_root() {
        crate::run_me(args)?;
        return Ok(());
    }
    let Some(session) = get_current_process_session_id().and_then(person_session_for) else {
        bail!("nobody is signed in");
    };
    run_exe_in_session(
        std::env::current_exe()?.to_str().unwrap_or(""),
        args,
        session,
        true,
    )
    .map(|_| ())
}

/// The active sessions and who is signed in to each.
fn active_session_users() -> Vec<(u32, String)> {
    get_available_sessions(false)
        .into_iter()
        .map(|s| (s.sid, get_session_username(s.sid)))
        .collect()
}

/// The session of the person signed in to this computer for a server
/// process in `own` (platform/person_session.rs): `own`, or the person's
/// Remote Desktop session while `own` shows the sign-in screen.
pub fn person_session_for(own: u32) -> Option<u32> {
    super::person_session::person_session(own, &get_session_username(own), &active_session_users())
}

/// The person's session when `own` shows the sign-in screen and the person
/// works in another session, over Remote Desktop (neodesk#821).
pub fn person_session_beside(own: u32) -> Option<u32> {
    super::person_session::person_session_beside(
        own,
        &get_session_username(own),
        &active_session_users(),
    )
}

/// [`person_session_beside`] for this process's session.
pub fn person_session_beside_own() -> Option<u32> {
    person_session_beside(get_current_process_session_id()?)
}

pub fn run_exe_direct(
    exe: &str,
    arg: Vec<&str>,
    show: bool,
) -> ResultType<Option<std::process::Child>> {
    match direct_command(exe, &arg, show).spawn() {
        Ok(child) => Ok(Some(child)),
        Err(e) => bail!("Failed to start process: {}", e),
    }
}

/// The command of [`run_exe_direct`]. The setup file's name and quick-support
/// flag stay with the program it unpacked: with them the installed client
/// would reopen setup or start in quick-support mode.
fn direct_command(exe: &str, args: &[&str], show: bool) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    if !runs_as_installed(exe) {
        cmd.env_remove(PORTABLE_APPNAME_RUNTIME_ENV_KEY)
            .env_remove(crate::onboard::QUICK_SUPPORT_ENV);
    }
    if !show {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn run_exe_in_cur_session(
    exe: &str,
    arg: Vec<&str>,
    show: bool,
) -> ResultType<Option<std::process::Child>> {
    if is_root() {
        let Some(session_id) = get_current_process_session_id() else {
            bail!("Failed to get current process session id");
        };
        run_exe_in_session(exe, arg, session_id, show)
    } else {
        run_exe_direct(exe, arg, show)
    }
}

pub fn run_exe_in_session(
    exe: &str,
    arg: Vec<&str>,
    session_id: DWORD,
    show: bool,
) -> ResultType<Option<std::process::Child>> {
    use std::os::windows::ffi::OsStrExt;
    let cmd = super::command_line::command_line(exe, &arg);
    let wstr: Vec<u16> = std::ffi::OsStr::new(&cmd)
        .encode_wide()
        .chain(Some(0).into_iter())
        .collect();
    let wstr = wstr.as_ptr();
    let mut token_pid = 0;
    let h = unsafe {
        LaunchProcessWin(
            wstr,
            session_id,
            TRUE,
            if show { TRUE } else { FALSE },
            &mut token_pid,
        )
    };
    if h.is_null() {
        if token_pid == 0 {
            bail!(
                "Failed to launch {:?} with session id {}: no process {}",
                arg,
                session_id,
                EXPLORER_EXE
            );
        }
        bail!(
            "Failed to launch {:?} with session id {}: {}",
            arg,
            session_id,
            io::Error::last_os_error()
        );
    }
    Ok(None)
}

#[tokio::main(flavor = "current_thread")]
async fn send_close(postfix: &str) -> ResultType<()> {
    send_close_async(postfix).await
}

async fn send_close_async(postfix: &str) -> ResultType<()> {
    ipc::connect(1000, postfix)
        .await?
        .send(&ipc::Data::Close)
        .await?;
    // sleep a while to wait for closing and exit
    sleep(0.1).await;
    Ok(())
}

/// SendSAS from System32's sas.dll, None where Windows has no sas.dll.
fn sas_function() -> Option<unsafe extern "system" fn(BOOL)> {
    let dll = CString::new("sas.dll").ok()?;
    let name = CString::new("SendSAS").ok()?;
    unsafe {
        let module = LoadLibraryExA(dll.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return None;
        }
        let function = GetProcAddress(module, name.as_ptr());
        if function.is_null() {
            return None;
        }
        Some(std::mem::transmute::<_, unsafe extern "system" fn(BOOL)>(function))
    }
}

// https://docs.microsoft.com/en-us/windows/win32/api/sas/nf-sas-sendsas
// https://www.cnblogs.com/doutu/p/4892726.html
pub fn send_sas() {
    // sas.dll comes with the desktop only: Windows Server Core has none,
    // and a program that imports it doesn't start there at all (NeoDesk
    // Headless). So it is looked up when Ctrl+Alt+Del is sent.
    let Some(send) = sas_function() else {
        log::warn!("SAS received, but this Windows has no sas.dll (Server Core)");
        return;
    };
    unsafe {
        log::info!("SAS received");

        // Check and temporarily set SoftwareSASGeneration if needed
        let mut original_value: Option<u32> = None;
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);

        if let Ok(policy_key) = hklm.open_subkey_with_flags(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\System",
            KEY_READ | KEY_WRITE,
        ) {
            // Read current value
            match policy_key.get_value::<u32, _>("SoftwareSASGeneration") {
                Ok(value) => {
                    /*
                    - 0 = None (disabled)
                    - 1 = Services
                    - 2 = Ease of Access applications
                    - 3 = Services and Ease of Access applications (Both)
                                      */
                    if value != 1 && value != 3 {
                        original_value = Some(value);
                        log::info!("SoftwareSASGeneration is {}, setting to 1", value);
                        // Set to 1 for SendSAS to work
                        if let Err(e) = policy_key.set_value("SoftwareSASGeneration", &1u32) {
                            log::error!("Failed to set SoftwareSASGeneration: {}", e);
                        }
                    }
                }
                Err(e) => {
                    log::info!(
                        "SoftwareSASGeneration not found or error reading: {}, setting to 1",
                        e
                    );
                    original_value = Some(0); // Mark that we need to restore (delete) it
                                              // Create and set to 1
                    if let Err(e) = policy_key.set_value("SoftwareSASGeneration", &1u32) {
                        log::error!("Failed to set SoftwareSASGeneration: {}", e);
                    }
                }
            }
        } else {
            log::error!("Failed to open registry key for SoftwareSASGeneration");
        }

        // Send SAS
        send(FALSE);

        // Restore original value if we changed it
        if let Some(original) = original_value {
            if let Ok(policy_key) = hklm.open_subkey_with_flags(
                "Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\System",
                KEY_WRITE,
            ) {
                if original == 0 {
                    // It didn't exist before, delete it
                    if let Err(e) = policy_key.delete_value("SoftwareSASGeneration") {
                        log::error!("Failed to delete SoftwareSASGeneration: {}", e);
                    } else {
                        log::info!("Deleted SoftwareSASGeneration (restored to original state)");
                    }
                } else {
                    // Restore the original value
                    if let Err(e) = policy_key.set_value("SoftwareSASGeneration", &original) {
                        log::error!(
                            "Failed to restore SoftwareSASGeneration to {}: {}",
                            original,
                            e
                        );
                    } else {
                        log::info!("Restored SoftwareSASGeneration to {}", original);
                    }
                }
            }
        }
    }
}

lazy_static::lazy_static! {
    static ref SUPPRESS: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));
}

pub fn desktop_changed() -> bool {
    unsafe { inputDesktopSelected() == FALSE }
}

pub fn try_change_desktop() -> bool {
    unsafe {
        if inputDesktopSelected() == FALSE {
            let res = selectInputDesktop() == TRUE;
            if !res {
                let mut s = SUPPRESS.lock().unwrap();
                if s.elapsed() > std::time::Duration::from_secs(3) {
                    log::error!("Failed to switch desktop: {}", io::Error::last_os_error());
                    *s = Instant::now();
                }
            } else {
                log::info!("Desktop switched");
            }
            return res;
        }
    }
    return false;
}

fn share_rdp() -> BOOL {
    if get_reg("share_rdp") != "false" {
        TRUE
    } else {
        FALSE
    }
}

pub fn is_share_rdp() -> bool {
    share_rdp() == TRUE
}

pub fn set_share_rdp(enable: bool) {
    let (subkey, _, _, _) = get_install_info();
    let cmd = format!(
        "reg add {} /f /v share_rdp /t REG_SZ /d \"{}\"",
        subkey,
        if enable { "true" } else { "false" }
    );
    run_cmds(cmd, false, "share_rdp").ok();
}

pub fn get_current_process_session_id() -> Option<u32> {
    get_session_id_of_process(unsafe { GetCurrentProcessId() })
}

pub fn get_session_id_of_process(pid: DWORD) -> Option<u32> {
    let mut sid = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut sid) == TRUE } {
        Some(sid)
    } else {
        None
    }
}

pub fn is_physical_console_session() -> Option<bool> {
    if let Some(sid) = get_current_process_session_id() {
        let physical_console_session_id = unsafe { get_current_session(FALSE) };
        if physical_console_session_id == u32::MAX {
            return None;
        }
        return Some(physical_console_session_id == sid);
    }
    None
}

pub fn get_active_username() -> String {
    // get_active_user will give console username higher priority
    if let Some(name) = get_current_session_username() {
        return name;
    }
    if !is_root() {
        return crate::username();
    }

    extern "C" {
        fn get_active_user(path: *mut u16, n: u32, rdp: BOOL) -> u32;
    }
    let buff_size = 256;
    let mut buff: Vec<u16> = Vec::with_capacity(buff_size);
    buff.resize(buff_size, 0);
    let n = unsafe { get_active_user(buff.as_mut_ptr(), buff_size as _, share_rdp()) };
    if n == 0 {
        return "".to_owned();
    }
    let sl = unsafe { std::slice::from_raw_parts(buff.as_ptr(), n as _) };
    String::from_utf16(sl)
        .unwrap_or("??".to_owned())
        .trim_end_matches('\0')
        .to_owned()
}

pub fn get_current_session_username() -> Option<String> {
    let Some(sid) = get_current_process_session_id() else {
        log::error!("get_current_process_session_id failed");
        return None;
    };
    Some(get_session_username(sid))
}

fn get_session_username(session_id: u32) -> String {
    extern "C" {
        fn get_session_user_info(path: *mut u16, n: u32, session_id: u32) -> u32;
    }
    let buff_size = 256;
    let mut buff: Vec<u16> = Vec::with_capacity(buff_size);
    buff.resize(buff_size, 0);
    let n = unsafe { get_session_user_info(buff.as_mut_ptr(), buff_size as _, session_id) };
    if n == 0 {
        return "".to_owned();
    }
    let sl = unsafe { std::slice::from_raw_parts(buff.as_ptr(), n as _) };
    String::from_utf16(sl)
        .unwrap_or("".to_owned())
        .trim_end_matches('\0')
        .to_owned()
}

pub fn get_available_sessions(name: bool) -> Vec<WindowsSession> {
    extern "C" {
        fn get_available_session_ids(buf: *mut wchar_t, buf_size: c_int, include_rdp: bool);
    }
    const BUF_SIZE: c_int = 1024;
    let mut buf: Vec<wchar_t> = vec![0; BUF_SIZE as usize];

    let station_session_id_array = unsafe {
        get_available_session_ids(buf.as_mut_ptr(), BUF_SIZE, true);
        let session_ids = String::from_utf16_lossy(&buf);
        session_ids.trim_matches(char::from(0)).trim().to_string()
    };
    let mut v: Vec<WindowsSession> = vec![];
    // https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-wtsgetactiveconsolesessionid
    let physical_console_sid = unsafe { get_current_session(FALSE) };
    if physical_console_sid != u32::MAX {
        let physical_console_name = if name {
            let physical_console_username = get_session_username(physical_console_sid);
            if physical_console_username.is_empty() {
                "Console".to_owned()
            } else {
                format!("Console: {physical_console_username}")
            }
        } else {
            "".to_owned()
        };
        v.push(WindowsSession {
            sid: physical_console_sid,
            name: physical_console_name,
            ..Default::default()
        });
    }
    // https://learn.microsoft.com/en-us/previous-versions//cc722458(v=technet.10)?redirectedfrom=MSDN
    for type_session_id in station_session_id_array.split(",") {
        let split: Vec<_> = type_session_id.split(":").collect();
        if split.len() == 2 {
            if let Ok(sid) = split[1].parse::<u32>() {
                if !v.iter().any(|e| (*e).sid == sid) {
                    let name = if name {
                        let name = get_session_username(sid);
                        if name.is_empty() {
                            split[0].to_string()
                        } else {
                            format!("{}: {}", split[0], name)
                        }
                    } else {
                        "".to_owned()
                    };
                    v.push(WindowsSession {
                        sid,
                        name,
                        ..Default::default()
                    });
                }
            }
        }
    }
    if name {
        let mut name_count: HashMap<String, usize> = HashMap::new();
        for session in &v {
            *name_count.entry(session.name.clone()).or_insert(0) += 1;
        }
        let current_sid = get_current_process_session_id().unwrap_or_default();
        for e in v.iter_mut() {
            let running = e.sid == current_sid && current_sid != 0;
            if name_count.get(&e.name).map(|v| *v).unwrap_or_default() > 1 {
                e.name = format!("{} (session {})", e.name, e.sid);
            }
            if running {
                e.name = format!("{} (running)", e.name);
            }
        }
    }
    v
}

pub fn get_active_user_home() -> Option<PathBuf> {
    let username = get_active_username();
    if !username.is_empty() {
        let drive = std::env::var("SystemDrive").unwrap_or("C:".to_owned());
        let home = PathBuf::from(format!("{}\\Users\\{}", drive, username));
        if home.exists() {
            return Some(home);
        }
    }
    None
}

#[cfg(not(feature = "flutter"))]
#[inline]
pub fn portable_service_logon_helper_paths() -> Option<(PathBuf, PathBuf)> {
    // Keep parity with history for now: derive LocalAppData from user profile path.
    // If users report redirected/non-standard LocalAppData issues, switch to:
    // `BaseDirs::new()?.data_local_dir()` for Known Folder-based resolution.
    let user_dir = hbb_common::directories_next::UserDirs::new()?;
    let dir = user_dir
        .home_dir()
        .join("AppData")
        .join("Local")
        .join("rustdesk-sciter");
    let dst = dir.join("rustdesk.exe");
    Some((dir, dst))
}

pub fn is_prelogin() -> bool {
    let Some(username) = get_current_session_username() else {
        return false;
    };
    username.is_empty() || username == "SYSTEM"
}

pub fn is_locked() -> bool {
    let Some(session_id) = get_current_process_session_id() else {
        return false;
    };
    session_locked(session_id)
}

/// Whether the console is at its sign-in or lock screen. A state that can't
/// be read counts as an open desktop, because a password is typed on this.
/// LogonUI.exe isn't asked: it can outlive the unlock.
pub fn is_logon_screen() -> bool {
    let Some(session_id) = get_current_process_session_id() else {
        return false;
    };
    session_prelogin(session_id) == Some(true) || session_locked(session_id)
}

/// Whether nobody is signed in to this process's session; None when Windows
/// doesn't say.
pub fn prelogin() -> Option<bool> {
    session_prelogin(get_current_process_session_id()?)
}

/// Whether nobody is signed in to session `session_id`; None when Windows
/// doesn't say.
fn session_prelogin(session_id: u32) -> Option<bool> {
    extern "C" {
        fn get_session_user_info(path: *mut u16, n: u32, session_id: u32) -> u32;
    }
    let mut buff = [0u16; 256];
    // The bytes copied include the terminating null, so 0 means the query failed.
    let n = unsafe { get_session_user_info(buff.as_mut_ptr(), buff.len() as _, session_id) };
    if n == 0 {
        return None;
    }
    let username = String::from_utf16_lossy(&buff);
    let username = username.trim_end_matches('\0');
    Some(username.is_empty() || username == "SYSTEM")
}

/// Whether session `session_id` is locked; None when Windows doesn't say.
/// Windows 7 and Server 2008 R2 report LOCK and UNLOCK the other way round
/// (see WTSINFOEX_LEVEL1).
fn session_lock_flag(session_id: u32) -> Option<bool> {
    extern "C" {
        fn get_session_flags(session_id: DWORD) -> DWORD;
    }
    const WTS_SESSIONSTATE_LOCK: DWORD = 0;
    const WTS_SESSIONSTATE_UNLOCK: DWORD = 1;
    let reversed = !hbb_common::platform::windows::is_windows_version_or_greater(6, 2, 0, 0, 0);
    match unsafe { get_session_flags(session_id) } {
        WTS_SESSIONSTATE_LOCK => Some(!reversed),
        WTS_SESSIONSTATE_UNLOCK => Some(reversed),
        _ => None,
    }
}

#[inline]
pub fn is_logon_ui() -> ResultType<bool> {
    let Some(current_sid) = get_current_process_session_id() else {
        return Ok(false);
    };
    let pids = get_pids("LogonUI.exe")?;
    Ok(pids
        .into_iter()
        .any(|pid| get_session_id_of_process(pid) == Some(current_sid)))
}

pub fn is_root() -> bool {
    // https://stackoverflow.com/questions/4023586/correct-way-to-find-out-if-a-service-is-running-as-the-system-user
    unsafe { is_local_system() == TRUE }
}

/// Whether Windows says session `session_id` is locked.
pub fn session_locked(session_id: u32) -> bool {
    session_lock_flag(session_id) == Some(true)
}

/// Locks session `session_id` from the service: in this process's own
/// session with LockWorkStation, in another one (the service of NeoDesk
/// Headless runs in session 0) with the system's rundll32 started there.
/// Whether it was started; [`session_locked`] says whether it took.
pub fn lock_session(session_id: u32) -> bool {
    if get_current_process_session_id() == Some(session_id) {
        try_change_desktop();
        lock_screen();
        return true;
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let cmd = format!("\"{root}\\System32\\rundll32.exe\" user32.dll,LockWorkStation");
    match launch_privileged_process(session_id, &cmd) {
        Ok(h) if !h.is_null() => {
            unsafe { CloseHandle(h) };
            true
        }
        _ => false,
    }
}

pub fn lock_screen() {
    extern "system" {
        pub fn LockWorkStation() -> BOOL;
    }
    unsafe {
        LockWorkStation();
    }
}

const IS1: &str = "{54E86BC2-6C85-41F3-A9EB-1A94AC9B1F93}_is1";

fn get_subkey(name: &str, wow: bool) -> String {
    let tmp = format!(
        "HKEY_LOCAL_MACHINE\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{}",
        name
    );
    if wow {
        tmp.replace("Microsoft", "Wow6432Node\\Microsoft")
    } else {
        tmp
    }
}

fn get_valid_subkey() -> String {
    let app_name = crate::get_app_name();
    let subkey = format!("{HKLM_PREFIX}Software\\{app_name}\\InstallState\\{app_name}");
    if !get_reg_of(&subkey, "InstallLocation").is_empty() {
        return subkey;
    }
    let subkey = get_subkey(IS1, false);
    if !get_reg_of(&subkey, "InstallLocation").is_empty() {
        return subkey;
    }
    let subkey = get_subkey(IS1, true);
    if !get_reg_of(&subkey, "InstallLocation").is_empty() {
        return subkey;
    }
    let subkey = get_subkey(&app_name, true);
    if !get_reg_of(&subkey, "InstallLocation").is_empty() {
        return subkey;
    }
    return get_subkey(&app_name, false);
}

// Return install options other than InstallLocation.
pub fn get_install_options() -> String {
    let app_name = crate::get_app_name();
    let subkey = format!(".{}", app_name.to_lowercase());
    let mut opts = HashMap::new();

    let desktop_shortcuts = get_reg_of_hkcr(&subkey, REG_NAME_INSTALL_DESKTOPSHORTCUTS);
    if let Some(desktop_shortcuts) = desktop_shortcuts {
        opts.insert(REG_NAME_INSTALL_DESKTOPSHORTCUTS, desktop_shortcuts);
    }
    let start_menu_shortcuts = get_reg_of_hkcr(&subkey, REG_NAME_INSTALL_STARTMENUSHORTCUTS);
    if let Some(start_menu_shortcuts) = start_menu_shortcuts {
        opts.insert(REG_NAME_INSTALL_STARTMENUSHORTCUTS, start_menu_shortcuts);
    }
    let printer = get_reg_of_hkcr(&subkey, REG_NAME_INSTALL_PRINTER);
    if let Some(printer) = printer {
        opts.insert(REG_NAME_INSTALL_PRINTER, printer);
    }
    serde_json::to_string(&opts).unwrap_or("{}".to_owned())
}

pub fn get_silent_install_options(printer_override: Option<bool>) -> &'static str {
    let install_printer = match printer_override {
        Some(override_value) => override_value,
        None => {
            let app_name = crate::get_app_name();
            let subkey = format!(".{}", app_name.to_lowercase());
            let printer = get_reg_of_hkcr(&subkey, REG_NAME_INSTALL_PRINTER);
            printer.as_deref() == Some("1")
        }
    };
    if install_printer {
        "desktopicon startmenu printer"
    } else {
        "desktopicon startmenu"
    }
}

// This function return Option<String>, because some registry value may be empty.
fn get_reg_of_hkcr(subkey: &str, name: &str) -> Option<String> {
    let hkcr = RegKey::predef(HKEY_CLASSES_ROOT);
    if let Ok(tmp) = hkcr.open_subkey(subkey.replace("HKEY_CLASSES_ROOT\\", "")) {
        return tmp.get_value(name).ok();
    }
    None
}

pub fn get_install_info() -> (String, String, String, String) {
    get_install_info_with_subkey(get_valid_subkey())
}

fn get_default_install_info() -> (String, String, String, String) {
    get_install_info_with_subkey(get_subkey(&crate::get_app_name(), false))
}

fn get_default_install_path() -> String {
    let mut pf = "C:\\Program Files".to_owned();
    if let Ok(x) = std::env::var("ProgramFiles") {
        if std::path::Path::new(&x).exists() {
            pf = x;
        }
    }
    #[cfg(target_pointer_width = "32")]
    {
        let tmp = pf.replace("Program Files", "Program Files (x86)");
        if std::path::Path::new(&tmp).exists() {
            pf = tmp;
        }
    }
    format!("{}\\{}", pf, crate::get_app_name())
}

pub fn check_update_broker_process() -> ResultType<()> {
    let process_exe = win_topmost_window::INJECTED_PROCESS_EXE;
    let origin_process_exe = win_topmost_window::ORIGIN_PROCESS_EXE;

    let exe_file = std::env::current_exe()?;
    let Some(cur_dir) = exe_file.parent() else {
        bail!("Cannot get parent of current exe file");
    };
    let cur_exe = cur_dir.join(process_exe);

    // Force update broker exe if failed to check modified time.
    let cmds = format!(
        "
        chcp 65001
        taskkill /F /IM {process_exe}
        copy /Y \"{origin_process_exe}\" \"{cur_exe}\"
    ",
        cur_exe = cur_exe.to_string_lossy(),
    );

    if !std::path::Path::new(&cur_exe).exists() {
        run_cmds(cmds, false, "update_broker")?;
        return Ok(());
    }

    let ori_modified = fs::metadata(origin_process_exe)?.modified()?;
    if let Ok(metadata) = fs::metadata(&cur_exe) {
        if let Ok(cur_modified) = metadata.modified() {
            if cur_modified == ori_modified {
                return Ok(());
            } else {
                log::info!(
                    "broker process updated, modify time from {:?} to {:?}",
                    cur_modified,
                    ori_modified
                );
            }
        }
    }

    run_cmds(cmds, false, "update_broker")?;

    Ok(())
}

fn get_install_info_with_subkey(subkey: String) -> (String, String, String, String) {
    let mut path = get_reg_of(&subkey, "InstallLocation");
    if path.is_empty() {
        path = get_default_install_path();
    }
    path = path.trim_end_matches('\\').to_owned();
    let start_menu = format!(
        "%ProgramData%\\Microsoft\\Windows\\Start Menu\\Programs\\{}",
        crate::get_app_name()
    );
    let exe = format!("{}\\{}.exe", path, crate::get_exe_name());
    (subkey, path, start_menu, exe)
}

pub fn copy_raw_cmd(src_raw: &str, _raw: &str, _path: &str) -> ResultType<String> {
    let main_raw = format!(
        "XCOPY \"{}\" \"{}\" /Y /E /H /C /I /K /R /Z",
        PathBuf::from(src_raw)
            .parent()
            .ok_or(anyhow!("Can't get parent directory of {src_raw}"))?
            .to_string_lossy()
            .to_string(),
        _path
    );
    return Ok(main_raw);
}

/// The lines that check that the install to `path` replaced the files next
/// to `src_exe` the program can't run without (#1161).
fn compare_program_files_cmd(src_exe: &str, path: &str) -> ResultType<String> {
    let src = PathBuf::from(src_exe);
    let dir = src
        .parent()
        .ok_or_else(|| anyhow!("Can't get parent directory of {src_exe}"))?;
    let mut files = Vec::new();
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let entry = entry?;
            let entry_path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(entry_path);
                continue;
            }
            if !kind.is_file() || entry_path == src {
                continue;
            }
            let file = entry_path
                .strip_prefix(dir)?
                .to_str()
                .ok_or_else(|| anyhow!("A file name in {} is not valid Unicode", dir.display()))?;
            if install_commands::is_program_file(file, win_topmost_window::INJECTED_PROCESS_EXE) {
                validate_install_value(file)?;
                files.push(file.to_owned());
            }
        }
    }
    Ok(install_commands::compare_program_files(
        &files,
        &dir.to_string_lossy(),
        path,
    ))
}

pub fn copy_exe_cmd(src_exe: &str, exe: &str, path: &str) -> ResultType<String> {
    let main_exe = copy_raw_cmd(src_exe, exe, path)?;
    Ok(format!(
        "
        {main_exe}
        copy /Y \"{ORIGIN_PROCESS_EXE}\" \"{path}\\{broker_exe}\"
        ",
        ORIGIN_PROCESS_EXE = win_topmost_window::ORIGIN_PROCESS_EXE,
        broker_exe = win_topmost_window::INJECTED_PROCESS_EXE,
    ))
}

#[inline]
pub fn rename_exe_cmd(src_exe: &str, path: &str) -> ResultType<String> {
    let src_exe_filename = PathBuf::from(src_exe)
        .file_name()
        .ok_or(anyhow!("Can't get file name of {src_exe}"))?
        .to_string_lossy()
        .to_string();
    let app_name = crate::get_exe_name();
    if src_exe_filename.to_lowercase() == format!("{app_name}.exe") {
        Ok("".to_owned())
    } else {
        Ok(format!(
            "
        move /Y \"{path}\\{src_exe_filename}\" \"{path}\\{app_name}.exe\"
        ",
        ))
    }
}

#[inline]
pub fn remove_meta_toml_cmd(is_msi: bool, path: &str) -> String {
    if is_msi && crate::is_custom_client() {
        format!(
            "
        del /F /Q \"{path}\\meta.toml\"
        ",
        )
    } else {
        "".to_owned()
    }
}

/// The person's choice about the firewall rules, None when nobody knows it.
fn saved_firewall_rules(app_name: &str) -> ResultType<Option<bool>> {
    let (_, path, _, _) = get_install_info();
    let file = Path::new(&path).join(install_commands::FIREWALL_CHOICE_FILE);
    if let Some(choice) = fs::read_to_string(file)
        .ok()
        .and_then(|text| install_commands::read_firewall_choice(&text))
    {
        return Ok(Some(choice));
    }
    registry_firewall_rules(app_name)
}

fn registry_firewall_rules(app_name: &str) -> ResultType<Option<bool>> {
    let value = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(
            install_commands::version_subkey(app_name),
            KEY_READ | KEY_WOW64_64KEY,
        )
        .and_then(|key| key.get_value::<String, _>(install_commands::FIREWALL_RULES_VALUE));
    match value {
        Ok(value) => Ok(install_commands::read_firewall_choice(&value)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow!("Can't read the saved Windows firewall option: {error}")),
    }
}

fn get_after_install(
    exe: &str,
    reg_value_start_menu_shortcuts: Option<String>,
    reg_value_desktop_shortcuts: Option<String>,
    reg_value_printer: Option<String>,
    firewall_rules: bool,
    previous_firewall_rules: Option<bool>,
    previous_exe: Option<&str>,
    knows_command: bool,
) -> String {
    let app_name = crate::get_app_name();
    let ext = app_name.to_lowercase();
    let nested_exe = escape_nested_cmd_ampersands(exe);

    // reg delete HKEY_CURRENT_USER\Software\Classes for
    // https://github.com/rustdesk/rustdesk/commit/f4bdfb6936ae4804fc8ab1cf560db192622ad01a
    // and https://github.com/leanflutter/uni_links_desktop/blob/1b72b0226cec9943ca8a84e244c149773f384e46/lib/src/protocol_registrar_impl_windows.dart#L30
    let hcu = RegKey::predef(HKEY_CURRENT_USER);
    hcu.delete_subkey_all(format!("Software\\Classes\\{}", exe))
        .ok();

    let option = |name: &str, value: Option<String>| {
        value
            .map(|v| install_commands::add_install_option(&ext, name, &v))
            .unwrap_or_default()
    };
    let desktop_shortcuts = option(REG_NAME_INSTALL_DESKTOPSHORTCUTS, reg_value_desktop_shortcuts);
    let start_menu_shortcuts =
        option(REG_NAME_INSTALL_STARTMENUSHORTCUTS, reg_value_start_menu_shortcuts);
    let reg_printer = option(REG_NAME_INSTALL_PRINTER, reg_value_printer);

    format!("
    chcp 65001
    {app_classes}
    {desktop_shortcuts}
    {start_menu_shortcuts}
    {reg_printer}
    {uri_scheme}
    {legacy_uri_scheme}
    {create_service}
    {firewall}
    reg add HKEY_LOCAL_MACHINE\\Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\System /f /v SoftwareSASGeneration /t REG_DWORD /d 1
    ",
        app_classes = install_commands::add_app_classes(&ext, exe),
        firewall = install_commands::install_firewall_rules(
            &app_name, exe, firewall_rules, previous_firewall_rules, previous_exe,
        ),
        create_service = get_create_service(exe, knows_command),
        // Desktop keeps neodesk:// next to the Companion (neodesk#812)
        uri_scheme = app_links::install_commands(&nested_exe, exe),
        legacy_uri_scheme = add_rustdesk_scheme_commands(&nested_exe),
    )
}

/// The lines of the install script that register rustdesk:// for this
/// client, empty when another program has it or stock RustDesk is installed.
fn add_rustdesk_scheme_commands(nested_exe: &str) -> String {
    if !may_claim_rustdesk_scheme() {
        log::info!("rustdesk:// stays with the program that has it or with stock RustDesk");
        return String::new();
    }
    format!("
    reg add HKEY_CLASSES_ROOT\\{scheme} /f
    reg add HKEY_CLASSES_ROOT\\{scheme} /f /v \"URL Protocol\" /t REG_SZ /d \"\"
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell /f
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell\\open /f
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell\\open\\command /f
    reg add HKEY_CLASSES_ROOT\\{scheme}\\shell\\open\\command /f /ve /t REG_SZ /d \"\\\"{nested_exe}\\\" \\\"%%1\\\"\"
    ",
        scheme = hbb_common::config::LEGACY_URI_SCHEME,
    )
}

const RUSTDESK_SCHEME_KEY: &str = "Software\\Classes\\rustdesk";
const RUSTDESK_SCHEME_COMMAND_KEY: &str = "Software\\Classes\\rustdesk\\shell\\open\\command";

/// The open command of rustdesk:// under `root`, if there is one.
fn rustdesk_scheme_handler(root: &RegKey) -> Option<String> {
    root
        .open_subkey(RUSTDESK_SCHEME_COMMAND_KEY)
        .and_then(|key| key.get_value::<String, _>(""))
        .ok()
}

/// True when stock RustDesk is installed: an uninstall entry named RustDesk,
/// which both its exe installer and its MSI write.
fn stock_rustdesk_installed() -> bool {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    for path in [
        "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
        "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    ] {
        let Ok(uninstall) = hklm.open_subkey(path) else {
            continue;
        };
        for name in uninstall.enum_keys().flatten() {
            let stock = uninstall
                .open_subkey(&name)
                .and_then(|entry| entry.get_value::<String, _>("DisplayName"))
                .map_or(false, |display| display.eq_ignore_ascii_case("RustDesk"));
            if stock {
                return true;
            }
        }
    }
    false
}

/// NeoDesk takes stock RustDesk's rustdesk:// only on a computer without
/// stock RustDesk, and never from another program (link_schemes.rs).
fn may_claim_rustdesk_scheme() -> bool {
    let handlers: Vec<String> = [
        RegKey::predef(HKEY_LOCAL_MACHINE),
        RegKey::predef(HKEY_CURRENT_USER),
    ]
    .iter()
    .filter_map(rustdesk_scheme_handler)
    .collect();
    link_schemes::may_claim_rustdesk_scheme(&handlers, stock_rustdesk_installed())
}

/// True when the machine-wide rustdesk:// entry starts NeoDesk.
fn machine_rustdesk_scheme_is_ours() -> bool {
    rustdesk_scheme_handler(&RegKey::predef(HKEY_LOCAL_MACHINE))
        .map_or(false, |command| link_schemes::starts_neodesk(&command))
}

/// `--claim-rustdesk-scheme`, which the MSI runs after it installed the
/// files: registers rustdesk:// for this client machine-wide when it may.
pub fn claim_rustdesk_scheme_for_machine() -> ResultType<()> {
    if !may_claim_rustdesk_scheme() {
        log::info!("rustdesk:// stays with the program that has it or with stock RustDesk");
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let command = format!("\"{}\" \"%1\"", exe.to_string_lossy());
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let (key, _) = hklm.create_subkey(RUSTDESK_SCHEME_KEY)?;
    key.set_value("URL Protocol", &"")?;
    let (key, _) = hklm.create_subkey(RUSTDESK_SCHEME_COMMAND_KEY)?;
    key.set_value("", &command)?;
    Ok(())
}

/// `--release-rustdesk-scheme`, which the MSI runs before it removes the
/// files: removes rustdesk:// while it still starts NeoDesk.
pub fn release_rustdesk_scheme_of_machine() -> ResultType<()> {
    if machine_rustdesk_scheme_is_ours() {
        RegKey::predef(HKEY_LOCAL_MACHINE).delete_subkey_all(RUSTDESK_SCHEME_KEY)?;
    }
    Ok(())
}

/// The lines that put the marker font into the Fonts folder, so the
/// console's support page can tell that NeoDesk is installed.
fn add_marker_font_commands() -> ResultType<(String, ProtectedInstallFile)> {
    let file = ProtectedInstallFile::new(
        &installer_handoff::directory::path()?.with_extension("ttf"),
        super::marker_font::FONT,
    )?;
    let commands =
        install_commands::add_marker_font(installer_shell::path_for_cmd_environment(file.path())?);
    Ok((commands, file))
}

/// Adds the installed marker font to this session and tells the open
/// programs that the fonts changed, so a browser that is open already can
/// find it without a new sign-in.
fn announce_marker_font() {
    let Some(system_root) = std::env::var_os("SystemRoot") else {
        return;
    };
    let font = PathBuf::from(system_root)
        .join("Fonts")
        .join(super::marker_font::FILE_NAME);
    if !font.exists() {
        log::warn!("The marker font is not in {}", font.display());
        return;
    }
    let font = wide_string(&font.to_string_lossy());
    unsafe {
        if AddFontResourceW(font.as_ptr()) == 0 {
            log::warn!("Failed to add the marker font to this session");
        }
        PostMessageW(HWND_BROADCAST, WM_FONTCHANGE, 0, 0);
    }
}

pub fn install_me(
    options: &str,
    path: String,
    silent: bool,
    debug: bool,
    firewall_rules: Option<bool>,
) -> ResultType<()> {
    // A Companion build installs as the Companion with its own server, as
    // Install in its window does (neodeskapp/neodesk#805); a setup file with
    // a join invite hands on the invite's server as the MSI's SERVER= does
    // (neodeskapp/neodesk#437). An installed Companion keeps the file it has
    let (file, here) = file_of_this_install()?;
    // Nobody would see the question of a silent install
    let asks = !silent
        && file.as_ref().is_some_and(|file| crate::onboard::install_asks_about_server(&file.key, here));
    let files: Vec<(&str, String)> = file
        .map(|file| (crate::onboard::install_file::FILE_NAME, file.render()))
        .into_iter()
        .collect();
    install_me_with(options, path, silent, debug, firewall_rules, &files, asks)
}

/// The install-time file that an install of this program writes now, and
/// whether a Companion is installed already.
fn file_of_this_install() -> ResultType<(Option<crate::onboard::install_file::InstallFile>, bool)> {
    let installed = installed_companion_file()?;
    let here = installed.is_some();
    Ok((crate::onboard::install_time_file(installed, here && is_left_over()), here))
}

/// Whether the Companion that this install makes waits for an administrator
/// (onboard/mod.rs waits_for_administrator), for the page before it.
pub fn install_makes_it_wait() -> bool {
    file_of_this_install().is_ok_and(|(file, _)| file.is_some_and(|file| !file.invited.is_empty()))
}

/// Whether only the folder of the app is there, under its name or the one
/// before the rename: no service, and no entry in the list of apps.
fn is_left_over() -> bool {
    let app = crate::get_app_name();
    let old = hbb_common::config::app_rename::old_app_name(&app);
    !std::iter::once(app.as_str()).chain(old).any(|name| {
        service_exists(name)
            || [get_subkey(name, false), get_subkey(name, true)]
                .iter()
                .any(|subkey| !get_reg_of(subkey, "UninstallString").is_empty())
            || !matches!(msi_registry::find_product_code(name), Ok(None))
    })
}

/// The commands that write `files` (name and text) into the install folder
/// `path`. Each file goes through the protected output folder, as the
/// shortcuts do.
fn install_folder_file_commands(files: &[(&str, String)], path: &str) -> ResultType<InstallCommands> {
    let tmp_path = "%RUSTDESK_OUTPUT_DIR%";
    let mut commands = String::new();
    let mut staged = Vec::new();
    for (name, text) in files {
        validate_install_value(name)?;
        if name.contains(['\\', '/', ':', '*', '?']) {
            bail!("Installer file name {name} is not a plain file name");
        }
        let (command, file) = staged_file_commands(text.as_bytes().to_vec(), name)?;
        commands.push_str(&command);
        staged.push(file);
        commands.push_str(&format!(
            "\ncopy /Y \"{tmp_path}\\{name}\" \"{path}\\{name}\"\nif exist \"{tmp_path}\\{name}\" del /f /q \"{tmp_path}\\{name}\"\n"
        ));
    }
    Ok(InstallCommands { script: commands, files: staged })
}

/// [`install_me`] with `files` (name and text) written into the install
/// folder before the service starts: the Companion's install-time file of
/// the offer after quick support. `asks`: the administrator has to allow the
/// server in that file first.
fn install_me_with(
    options: &str,
    path: String,
    silent: bool,
    debug: bool,
    firewall_rules: Option<bool>,
    files: &[(&str, String)],
    asks: bool,
) -> ResultType<()> {
    // MSI and EXE installations use different registry layouts, so MSI-to-EXE upgrades are not supported.
    let (installed_subkey, _, _, previous_exe) = get_install_info();
    if get_windows_installer_state(&installed_subkey)? == Some(true) {
        bail!(crate::lang::translate("nd-install-error-msi".to_owned()));
    }
    let uninstall_str = get_uninstall(false, true)?;
    let mut path = path.trim_end_matches('\\').to_owned();
    let (subkey, _path, start_menu, exe) = get_default_install_info();
    let mut exe = exe;
    if path.is_empty() {
        path = _path;
    } else {
        exe = exe.replace(&_path, &path);
    }
    let mut version_major = "0";
    let mut version_minor = "0";
    let mut version_build = "0";
    // The numbers before a pre-release suffix (1.5.0 of 1.5.0-rc.4) go into DWORDs.
    let versions: Vec<&str> = crate::VERSION
        .split('-')
        .next()
        .unwrap_or_default()
        .split(".")
        .collect();
    if versions.len() > 0 {
        version_major = versions[0];
    }
    if versions.len() > 1 {
        version_minor = versions[1];
    }
    if versions.len() > 2 {
        version_build = versions[2];
    }
    let app_name = crate::get_app_name();
    // The reinstall removes the previous registry key before copying the app.
    let previous_firewall_rules = saved_firewall_rules(&app_name)?;
    let firewall_rules = firewall_rules.or(previous_firewall_rules).unwrap_or(true);

    let current_exe = std::env::current_exe()?;
    let cur_exe = current_exe
        .to_str()
        .ok_or_else(|| anyhow!("Current executable path is not valid Unicode"))?
        .to_owned();
    // The install removes the installed program first, and would then find
    // nothing to copy
    let installed_in = std::path::Path::new(&previous_exe).parent();
    let replaced = [Some(std::path::Path::new(&path)), installed_in];
    if replaced.into_iter().flatten().any(|folder| installer_handoff::runs_from(&current_exe, folder)) {
        bail!(crate::lang::translate("nd-install-error-not-older".to_owned()));
    }
    for value in [&path, &exe, &cur_exe] {
        validate_install_value(value)?;
    }
    let config_path = Config::file();
    validate_install_value(
        config_path
            .to_str()
            .ok_or_else(|| anyhow!("Configuration path is not valid Unicode"))?,
    )?;
    let shortcut_icon_location = get_custom_icon(&path, &cur_exe);
    if let Some(icon) = shortcut_icon_location.as_deref() {
        validate_install_value(icon)?;
    }
    // The elevated runner expands this to `%~f0.dir`, beside its protected copy.
    // Do not stage privileged shortcut artifacts in the user-writable `%TEMP%`.
    let tmp_path = "%RUSTDESK_OUTPUT_DIR%".to_owned();
    let (mk_shortcut_commands, mk_shortcut_file) = staged_file_commands(
        shortcut_bytes(&exe, None, shortcut_icon_location.as_deref())?,
        &format!("{app_name}.lnk"),
    )?;
    let (uninstall_shortcut_commands, uninstall_shortcut_file) = staged_file_commands(
        shortcut_bytes(&exe, Some("--uninstall"), Some("msiexec.exe"))?,
        &format!("Uninstall {app_name}.lnk"),
    )?;
    let (tray_shortcut_commands, tray_shortcut_file) =
        staged_tray_shortcut_commands(&app_name, &exe, shortcut_icon_location.as_deref())?;
    let mut reg_value_desktop_shortcuts = "0".to_owned();
    let mut reg_value_start_menu_shortcuts = "0".to_owned();
    let mut reg_value_printer = "0".to_owned();
    let mut shortcuts = Default::default();
    if options.contains("desktopicon") {
        shortcuts = format!(
            "copy /Y \"{}\\{}.lnk\" \"%PUBLIC%\\Desktop\\\"",
            tmp_path,
            crate::get_app_name()
        );
        reg_value_desktop_shortcuts = "1".to_owned();
    }
    if options.contains("startmenu") {
        shortcuts = format!(
            "{shortcuts}
md \"{start_menu}\"
copy /Y \"{tmp_path}\\{app_name}.lnk\" \"{start_menu}\\\"
copy /Y \"{tmp_path}\\Uninstall {app_name}.lnk\" \"{start_menu}\\\"
     "
        );
        reg_value_start_menu_shortcuts = "1".to_owned();
    }
    let install_printer = options.contains("printer");
    if install_printer {
        reg_value_printer = "1".to_owned();
    }

    let meta = std::fs::symlink_metadata(&current_exe)?;
    let mut size = meta.len() / 1024;
    if let Some(parent_dir) = current_exe.parent() {
        if let Some(d) = parent_dir.to_str() {
            size = get_directory_size_kb(d);
        }
    }
    // https://docs.microsoft.com/zh-cn/windows/win32/msi/uninstall-registry-key?redirectedfrom=MSDNa
    // https://www.windowscentral.com/how-edit-registry-using-command-prompt-windows-10
    // https://www.tenforums.com/tutorials/70903-add-remove-allowed-apps-through-windows-firewall-windows-10-a.html
    // Note: without if exist, the bat may exit in advance on some Windows7 https://github.com/rustdesk/rustdesk/issues/895
    let dels = format!(
        "
if exist \"{tmp_path}\\{app_name}.lnk\" del /f /q \"{tmp_path}\\{app_name}.lnk\"
if exist \"{tmp_path}\\Uninstall {app_name}.lnk\" del /f /q \"{tmp_path}\\Uninstall {app_name}.lnk\"
if exist \"{tmp_path}\\{app_name} Tray.lnk\" del /f /q \"{tmp_path}\\{app_name} Tray.lnk\"
        "
    );
    let src_exe = cur_exe.clone();
    let mut files = files.to_vec();
    files.extend(import_file());
    let extra_files = install_folder_file_commands(&files, &path)?;
    let server_file = files.iter().position(|(name, _)| *name == crate::onboard::install_file::FILE_NAME);
    let ask = match server_file.filter(|_| asks) {
        // The file the script installs, which nobody without rights can change
        Some(at) => install_commands::ask_about_server(
            &src_exe,
            installer_shell::path_for_cmd_environment(extra_files.files[at].path())?,
        ),
        None => String::new(),
    };

    // Desktop's install-time file (a setup file's join invite) presets the
    // server in this config too, as the license below does, so the window
    // the install starts sees it at once; the install's --import-config
    // presets it in the service's (onboard/companion.rs). The Companion's
    // file is left to the service.
    for (name, text) in &files {
        if *name == crate::onboard::install_file::FILE_NAME {
            crate::onboard::companion::apply_server_preset_of(
                &crate::onboard::install_file::InstallFile::parse(text),
            );
        }
    }
    // potential bug here: if run_cmd cancelled, but config file is changed.
    if let Some(lic) = get_license() {
        Config::set_option("key".into(), lic.key);
        Config::set_option("custom-rendezvous-server".into(), lic.host);
        Config::set_option("api-server".into(), lic.api);
    }

    let tray_shortcuts = if config::is_outgoing_only() {
        "".to_owned()
    } else {
        format!("
{tray_shortcut_commands}
copy /Y \"{tmp_path}\\{app_name} Tray.lnk\" \"%PROGRAMDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\\"
")
    };

    let install_remote_printer = if install_printer {
        // No need to use `|| true` here.
        // The script will not exit even if `--install-remote-printer` panics.
        format!("\"{}\" --install-remote-printer", &src_exe)
    } else {
        format!("\"{}\" --uninstall-remote-printer", &src_exe)
    };

    // Remember to check if `update_me` need to be changed if changing the `cmds`.
    // No need to merge the existing dup code, because the code in these two functions are too critical.
    // New code should be written in a common function.
    let subkey_quoted = install_commands::quoted(&subkey);
    // The one key every install keeps its version in (#1018), written only
    // when the installed program is the new one: a copy that failed (the
    // old program still locked, a failed fresh install) names no version
    let write_version = install_commands::write_version_if_replaced(
        &app_name,
        &reported_version(),
        &src_exe,
        &exe,
        &compare_program_files_cmd(&src_exe, &path)?,
        // Its service starts at the end of the script
        !config::is_outgoing_only(),
    );
    let display_icon = shortcut_icon_location.as_deref().unwrap_or(exe.as_str()).to_owned();
    let nested_exe = escape_nested_cmd_ampersands(&exe);
    let version = crate::VERSION.replace("-", ".");
    let after_install = get_after_install(
        &exe,
        Some(reg_value_start_menu_shortcuts),
        Some(reg_value_desktop_shortcuts),
        Some(reg_value_printer),
        firewall_rules,
        previous_firewall_rules,
        Some(&previous_exe),
        true,
    );
    let copy_exe = copy_exe_cmd(&src_exe, &exe, &path)?;
    let (marker_font, marker_font_file) = add_marker_font_commands()?;
    // This version's service takes the settings over itself (import_file)
    let import_config = if SERVICE_IMPORTS { String::new() } else { get_import_config(&exe) };
    let remove_renamed = remove_renamed_install_commands(&path);
    let cmds = install_commands::install_script(&install_commands::InstallSteps {
        // The question comes before the first change
        uninstall_str: &format!("{ask}{uninstall_str}"),
        path: &path,
        remove_renamed: &remove_renamed,
        copy_exe: &copy_exe,
        extra_files: &extra_files.script,
        subkey: &subkey_quoted,
        display_icon: &display_icon,
        app_name: &app_name,
        version: &version,
        build_date: crate::BUILD_DATE,
        version_major,
        version_minor,
        version_build,
        nested_exe: &nested_exe,
        size,
        write_version: &write_version,
        mk_shortcut_commands: &mk_shortcut_commands,
        uninstall_shortcut_commands: &uninstall_shortcut_commands,
        tray_shortcuts: &tray_shortcuts,
        shortcuts: &shortcuts,
        tmp_path: &tmp_path,
        dels: if debug { "" } else { &dels },
        marker_font: &marker_font,
        import_config: &import_config,
        after_install: &after_install,
        install_remote_printer: &install_remote_printer,
        sleep: if debug { "timeout 300" } else { "" },
    });
    install_progress::begin(&path, size);
    // A silent install's caller waits for its exit status: a script that
    // hangs fails it instead of holding the caller
    installer_handoff::run_cmds_within(
        InstallCommands {
            script: cmds,
            files: extra_files
                .files
                .into_iter()
                .chain([
                    mk_shortcut_file,
                    uninstall_shortcut_file,
                    tray_shortcut_file,
                    marker_font_file,
                ])
                .collect(),
        },
        debug,
        "install",
        // The Companion's install after quick support is silent and asks all the
        // same (install_companion_from): the question waits for a person
        (silent && !asks).then_some(ELEVATED_SILENT_INSTALL_LIMIT),
    )?;
    log_unwritten_version();
    install_progress::script_done();
    announce_marker_font();
    run_after_run_cmds(silent);
    Ok(())
}

/// The install of this app under its name before the rename
/// (hbb_common config/app_rename.rs): the old name, its folder, and the
/// product code when the MSI installed it. None when the app kept its name
/// or nothing is installed under the old one.
fn renamed_install() -> Option<(&'static str, String, Option<String>)> {
    let old = hbb_common::config::app_rename::old_app_name(&crate::get_app_name())?;
    let product_code = msi_registry::find_product_code(old).ok().flatten();
    let path = [
        format!("{HKLM_PREFIX}Software\\{old}\\InstallState\\{old}"),
        get_subkey(old, false),
        get_subkey(old, true),
    ]
    .iter()
    .map(|subkey| get_reg_of(subkey, "InstallLocation"))
    .find(|path| !path.is_empty())
    .map(|path| path.trim_end_matches('\\').to_owned());
    match path {
        Some(path) => Some((old, path, product_code)),
        None => {
            let exe = install_exe_of(old);
            let folder = exe.parent()?.to_string_lossy().into_owned();
            (exe.exists() || product_code.is_some()).then_some((old, folder, product_code))
        }
    }
}

/// The lines of the install script that remove the install under the app's
/// old name, which the install to `path` replaces: the MSI's uninstall, or
/// the exe install's service, entries, shortcuts and folder. The
/// Companion's install-time file comes over to `path` first.
fn remove_renamed_install_commands(path: &str) -> String {
    let Some((old, old_path, product_code)) = renamed_install() else {
        return String::new();
    };
    log::info!("The install replaces {old} in {old_path}");
    let carry = install_commands::carry_install_file(&old_path, path);
    match product_code {
        Some(code) => format!("{carry}\n{}", build_msi_uninstall_command(&code)),
        None => install_commands::remove_renamed_install(
            old,
            &old_path,
            path,
            &crate::get_exe_name(),
            &kill_filter(&[path, old_path.as_str()], false),
        ),
    }
}

/// The folder of the app that is installed, under its name or the one it had
/// before the rename.
fn installed_folder() -> Option<String> {
    let (_, path, _, exe) = get_install_info();
    if Path::new(&exe).exists() {
        return Some(path);
    }
    renamed_install().map(|(_, path, _)| path)
}

/// The install-time file of the Companion that is installed, Some(None)
/// without one, and None when no Companion is installed. The install removes
/// the folder, so a file that is there and can't be read stops it.
fn installed_companion_file() -> ResultType<Option<Option<crate::onboard::install_file::InstallFile>>> {
    use crate::onboard::install_file;
    if !crate::onboard::is_companion_package() {
        return Ok(None);
    }
    let Some(folder) = installed_folder() else {
        return Ok(None);
    };
    let path = Path::new(&folder).join(install_file::FILE_NAME);
    if let Err(err) = fs::read(&path) {
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(Some(None));
        }
        log::error!("Can't read {}: {err}", path.display());
        bail!(crate::lang::translate("nd-install-error-server-file".to_owned())
            .replace("{}", &path.to_string_lossy()));
    }
    let text = install_file_text_in(Path::new(&folder));
    Ok(Some(text.map(|text| install_file::InstallFile::parse(&text))))
}

/// The install options of the install under the app's old name: its
/// shortcuts and printer as it kept them, else the silent install's.
fn renamed_install_options(old: &str) -> String {
    let subkey = format!(".{}", old.to_lowercase());
    let set = |name: &str| get_reg_of_hkcr(&subkey, name);
    let (desktop, start_menu, printer) = (
        set(REG_NAME_INSTALL_DESKTOPSHORTCUTS),
        set(REG_NAME_INSTALL_STARTMENUSHORTCUTS),
        set(REG_NAME_INSTALL_PRINTER),
    );
    if desktop.is_none() && start_menu.is_none() {
        return get_silent_install_options(None).to_owned();
    }
    let mut options = Vec::new();
    if desktop.as_deref() == Some("1") {
        options.push("desktopicon");
    }
    if start_menu.as_deref() == Some("1") {
        options.push("startmenu");
    }
    if printer.as_deref() == Some("1") {
        options.push("printer");
    }
    options.join(" ")
}

pub fn run_after_install() -> ResultType<()> {
    let (_, _, _, exe) = get_install_info();
    let firewall_rules = saved_firewall_rules(&crate::get_app_name())?.unwrap_or(true);
    run_cmds(
        get_after_install(&exe, None, None, None, firewall_rules, None, None, runs_as_installed(&exe)),
        true,
        "after_install",
    )
}

pub fn run_before_uninstall() -> ResultType<()> {
    run_cmds(get_before_uninstall(true, true), true, "before_install")
}

fn get_before_uninstall(kill_self: bool, remove_firewall: bool) -> String {
    let app_name = crate::get_app_name();
    let ext = app_name.to_lowercase();
    let (_, path, _, installed_exe) = get_install_info();
    let filter = kill_filter(&[path.as_str()], kill_self);
    // A first install has none
    let has_service = service_exists(&app_name);
    // Stock RustDesk registers rustdesk:// too: the entry goes only while it
    // still starts NeoDesk.
    let legacy_uri_scheme = hbb_common::config::LEGACY_URI_SCHEME;
    let delete_legacy_uri_scheme = if machine_rustdesk_scheme_is_ours() {
        format!("reg delete HKEY_CLASSES_ROOT\\{legacy_uri_scheme} /f")
    } else {
        String::new()
    };
    format!(
        "
    chcp 65001
    {stop_service}
    {delete_service}
    taskkill /F /IM {broker_exe}{filter}
    {kill_processes}
    {delete_app_classes}
    {uri_scheme}
    {delete_legacy_uri_scheme}
    {remove_firewall}
    ",
        stop_service = if has_service { install_commands::stop_service(&app_name) } else { String::new() },
        delete_service = if has_service { install_commands::delete_service(&app_name) } else { String::new() },
        broker_exe = WIN_TOPMOST_INJECTED_PROCESS_EXE,
        kill_processes = install_commands::kill_processes(&crate::get_exe_name(), &filter),
        delete_app_classes = install_commands::delete_app_classes(&ext),
        remove_firewall = if remove_firewall {
            install_commands::remove_firewall_rules(&app_name, &installed_exe)
        } else {
            // The replacement reconciles the rules once the new service starts.
            String::new()
        },
        // neodesk:// goes to the other NeoDesk app if one stays (neodesk#812)
        uri_scheme = app_links::uninstall_commands(&installed_exe),
    )
}

/// Removes this user's link entries that start the installed client, which
/// the uninstall removes. They override the machine-wide ones, so a stock
/// RustDesk's rustdesk:// would stay broken for this user otherwise, and
/// neodesk:// would keep starting the removed exe instead of another
/// NeoDesk install. The MSI's removal runs it as the person who removes the
/// app (`--release-user-uri-schemes`).
pub fn remove_own_user_uri_schemes() {
    let (_, _, _, installed_exe) = get_install_info();
    let hcu = RegKey::predef(HKEY_CURRENT_USER);
    for scheme in [
        hbb_common::config::URI_SCHEME,
        hbb_common::config::LEGACY_URI_SCHEME,
    ] {
        let classes = format!("Software\\Classes\\{scheme}");
        let ours = hcu
            .open_subkey(format!("{classes}\\shell\\open\\command"))
            .and_then(|key| key.get_value::<String, _>(""))
            .map_or(false, |command| {
                if scheme == hbb_common::config::LEGACY_URI_SCHEME {
                    link_schemes::starts_neodesk(&command)
                } else {
                    super::scheme_command_runs(&command, &installed_exe)
                }
            });
        if ours {
            if let Err(err) = hcu.delete_subkey_all(&classes) {
                log::warn!("Failed to remove the {scheme} link entry of this user: {err}");
            }
        }
    }
}

/// Register `neodesk://` for the current user. HKCU overrides HKCR, so a
/// portable or already-installed client can open browser links without a
/// new elevated install. The installed client whose install registered
/// the computer's entry writes none and removes NeoDesk's own, which the
/// uninstall can't reach (link_schemes.rs). `rustdesk://` is stock
/// RustDesk's: only an installer takes it, and this user's entry that
/// starts NeoDesk goes once stock RustDesk or another program has the
/// scheme, so theirs works.
pub fn ensure_user_uri_schemes() {
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(err) => {
            log::warn!("Skip URI scheme registration, current exe: {}", err);
            return;
        }
    };
    let Some(exe) = exe.to_str() else {
        log::warn!("Skip URI scheme registration, exe path is not valid Unicode");
        return;
    };
    let command = format!("\"{}\" \"%1\"", exe);
    let hcu = RegKey::predef(HKEY_CURRENT_USER);
    let scheme = hbb_common::config::URI_SCHEME;
    let command_key = format!("Software\\Classes\\{scheme}\\shell\\open\\command");
    let open_command = |root: &RegKey| {
        root.open_subkey(&command_key)
            .and_then(|key| key.get_value::<String, _>(""))
            .ok()
    };
    let installed_exe = if is_installed() {
        Some(get_install_info().3).filter(|installed| super::scheme_command_runs(&command, installed))
    } else {
        None
    };
    let machine = open_command(&RegKey::predef(HKEY_LOCAL_MACHINE));
    let user = open_command(&hcu);
    // The computer's entry starts the other installed NeoDesk app: Desktop
    // next to the Companion (neodesk#812)
    let machine_app_installed = machine.as_deref().map_or(false, |command| {
        std::path::Path::new(link_schemes::command_program(command)).is_file()
    });
    match link_schemes::user_scheme_entry(
        installed_exe.as_deref(),
        machine.as_deref(),
        user.as_deref(),
        machine_app_installed,
    ) {
        link_schemes::UserSchemeEntry::Write => register_user_uri_scheme(&hcu, scheme, &command),
        link_schemes::UserSchemeEntry::Remove => {
            if let Err(err) = hcu.delete_subkey_all(format!("Software\\Classes\\{scheme}")) {
                log::warn!("Failed to remove this user's {scheme} link entry: {err}");
            }
        }
        link_schemes::UserSchemeEntry::Leave => {}
    }
    let user_entry_is_ours = rustdesk_scheme_handler(&hcu)
        .map_or(false, |command| link_schemes::starts_neodesk(&command));
    if user_entry_is_ours && !may_claim_rustdesk_scheme() {
        if let Err(err) = hcu.delete_subkey_all(RUSTDESK_SCHEME_KEY) {
            log::warn!("Failed to give rustdesk:// back for this user: {err}");
        }
    }
}

fn register_user_uri_scheme(hcu: &RegKey, scheme: &str, command: &str) {
    let classes = format!("Software\\Classes\\{}", scheme);
    match hcu.create_subkey(&classes) {
        Ok((key, _)) => {
            if let Err(err) = key.set_value("URL Protocol", &"") {
                log::warn!("Failed to set URL Protocol for {}: {}", scheme, err);
            }
        }
        Err(err) => {
            log::warn!("Failed to create URI scheme key {}: {}", scheme, err);
            return;
        }
    }
    let command_key = format!("Software\\Classes\\{}\\shell\\open\\command", scheme);
    match hcu.create_subkey(&command_key) {
        Ok((key, _)) => {
            if let Err(err) = key.set_value("", &command) {
                log::warn!("Failed to set URI open command for {}: {}", scheme, err);
            }
        }
        Err(err) => {
            log::warn!("Failed to create URI open command for {}: {}", scheme, err);
        }
    }
}

/// Constructs the uninstall command string for the application.
///
/// # Parameters
/// - `kill_self`: The command will kill the process of current app name. If `true`, it will kill
///   the current process as well. If `false`, it will exclude the current process from the kill
///   command.
/// - `uninstall_printer`: If `true`, includes commands to uninstall the remote printer.
///
/// # Details
/// The `uninstall_printer` parameter determines whether the command to uninstall the remote printer
/// is included in the generated uninstall script. If `uninstall_printer` is `false`, the printer
/// related command is omitted from the script.
/// The version this install reports to its server: the Companion's own
/// version for a Companion build, the app's otherwise.
fn reported_version() -> String {
    use crate::updater::companion::{running_version, Kind};
    for kind in [Kind::Generic, Kind::Embedded] {
        let version = running_version(kind);
        if !version.is_empty() {
            return version;
        }
    }
    crate::VERSION.to_owned()
}

/// This version, when the app's fixed key holds another one or none.
fn unwritten_version() -> Option<String> {
    let version = reported_version();
    let found: Option<String> = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(
            install_commands::version_subkey(&crate::get_app_name()),
            KEY_READ | KEY_WOW64_64KEY,
        )
        .and_then(|key| key.get_value(install_commands::VERSION_VALUE))
        .ok();
    install_commands::version_needs_writing(found.as_deref(), &version).then_some(version)
}

/// After an install or update that worked all the same.
fn log_unwritten_version() {
    if let Some(version) = unwritten_version() {
        log::warn!("The registry didn't take the installed version {version}, the service writes it at its next start");
    }
}

/// Starts this app's service through Windows, without a script.
fn start_own_service() -> ResultType<()> {
    use windows_service::{
        service::ServiceAccess,
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?
        .open_service(crate::get_app_name(), ServiceAccess::START)?
        .start::<&str>(&[])?;
    Ok(())
}

/// Writes the installed app's version to its fixed key
/// (install_commands::version_subkey, #1018) when the key holds another one
/// or none: the MSI and NeoDesk Headless have only the service to write
/// it, and it follows an update the service starts after.
fn note_installed_version() {
    let Some(version) = unwritten_version() else {
        return;
    };
    let subkey = install_commands::version_subkey(&crate::get_app_name());
    let written = RegKey::predef(HKEY_LOCAL_MACHINE)
        .create_subkey_with_flags(&subkey, KEY_WRITE | KEY_WOW64_64KEY)
        .and_then(|(key, _)| key.set_value(install_commands::VERSION_VALUE, &version));
    match written {
        Ok(()) => log::info!("The installed version {version} is in HKLM\\{subkey}"),
        Err(err) => log::warn!("Can't write the installed version to HKLM\\{subkey}: {err}"),
    }
}

fn get_uninstall(kill_self: bool, for_reinstall: bool) -> ResultType<String> {
    let (subkey, path, start_menu, installed_exe) = get_install_info();
    let installer_state = get_windows_installer_state(&subkey)?;
    if let Some(product_code) = get_msi_product_code(&subkey, installer_state)? {
        return Ok(build_msi_uninstall_command(&product_code));
    }
    if installer_state == Some(true) {
        bail!("MSI product code was not found in {subkey}");
    }

    let mut uninstall_cert_cmd = "".to_string();
    let mut uninstall_printer_cmd = "".to_string();
    let mut remove_fleet_resources = "".to_string();
    let mut purge_data_protection_cmd = "".to_string();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_path) = exe.to_str() {
            remove_fleet_resources =
                install_commands::remove_fleet_resources(exe_path, for_reinstall);
            let keep = if for_reinstall {
                format!(" {}", crate::resource_control::KEEP_DRIVE_LOG)
            } else {
                String::new()
            };
            uninstall_cert_cmd = format!(
                "\"{exe_path}\" --lift-resource-rules{keep}\n    \"{exe_path}\" --uninstall-cert"
            );
            if !for_reinstall {
                uninstall_printer_cmd = format!("\"{}\" --uninstall-remote-printer", &exe_path);
                // Removes the kept Data protection rules and the event queue
                // from %ProgramData% (not the install folder removed below), so
                // nothing is left behind; a reinstall keeps them (#1464).
                purge_data_protection_cmd = format!("\"{}\" --purge-data-protection", &exe_path);
            }
        }
    }
    Ok(format!(
        "
    {remove_fleet_resources}
    {unmark}
    {before_uninstall}
    {uninstall_printer_cmd}
    {uninstall_cert_cmd}
    {purge_data_protection_cmd}
    reg delete {subkey} /f
    {remove_version}
    {remove_marker_font}
    {uninstall_amyuni_idd}
    if exist \"{path}\" rd /s /q \"{path}\"
    if exist \"{start_menu}\" rd /s /q \"{start_menu}\"
    if exist \"%PUBLIC%\\Desktop\\{app_name}.lnk\" del /f /q \"%PUBLIC%\\Desktop\\{app_name}.lnk\"
    if exist \"%PROGRAMDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\{app_name} Tray.lnk\" del /f /q \"%PROGRAMDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\{app_name} Tray.lnk\"
    ",
        unmark = install_commands::unmark_exe_install(&crate::get_app_name().to_lowercase()),
        before_uninstall=get_before_uninstall(kill_self, !for_reinstall),
        subkey = install_commands::quoted(&subkey),
        uninstall_amyuni_idd=get_uninstall_amyuni_idd(),
        remove_version = install_commands::remove_version(&crate::get_app_name(), for_reinstall),
        // The other NeoDesk app keeps showing the console it is installed
        remove_marker_font = if app_links::keeps_marker_font(&installed_exe) {
            String::new()
        } else {
            install_commands::remove_marker_font()
        },
        app_name = crate::get_app_name(),
    ))
}

pub fn uninstall_me(kill_self: bool) -> ResultType<()> {
    remove_own_user_uri_schemes();
    run_cmds(get_uninstall(kill_self, false)?, true, "uninstall")
}

fn write_vbs(cmds: String, tip: &str) -> ResultType<PathBuf> {
    const UTF16LE_BOM: &[u8] = &[0xFF, 0xFE];
    let mut tmp = std::env::temp_dir();
    if vec!["&", "@", "^"]
        .drain(..)
        .any(|s| tmp.to_string_lossy().to_string().contains(s))
    {
        if let Ok(dir) = user_accessible_folder() {
            tmp = dir;
        }
    }
    // The fallback folders are shared by all users: a fixed name could be created there in
    // advance by someone else, who could then rewrite the script before cscript runs it.
    tmp.push(format!(
        "{}_{}_{}.vbs",
        crate::get_app_name(),
        tip,
        uuid::Uuid::new_v4().simple()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let cmds = cmds.replace("\r\n", "\n").replace('\n', "\r\n");
    let mut utf16: Vec<u16> = cmds.encode_utf16().collect();
    if let Err(err) = file
        .write_all(UTF16LE_BOM)
        .and_then(|_| file.write_all(to_le(&mut utf16)))
        .and_then(|_| file.sync_all())
    {
        drop(file);
        allow_err!(fs::remove_file(&tmp));
        return Err(err.into());
    }
    Ok(tmp)
}

fn to_le(v: &mut [u16]) -> &[u8] {
    for b in v.iter_mut() {
        *b = b.to_le()
    }
    unsafe { v.align_to().1 }
}

pub fn toggle_blank_screen(v: bool) {
    let v = if v { TRUE } else { FALSE };
    unsafe {
        blank_screen(v);
    }
}

pub fn block_input(v: bool) -> (bool, String) {
    let v = if v { TRUE } else { FALSE };
    unsafe {
        if BlockInput(v) == TRUE {
            (true, "".to_owned())
        } else {
            (false, format!("Error: {}", io::Error::last_os_error()))
        }
    }
}

pub fn add_recent_document(path: &str) {
    extern "C" {
        fn AddRecentDocument(path: *const u16);
    }
    use std::os::windows::ffi::OsStrExt;
    let wstr: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(Some(0).into_iter())
        .collect();
    let wstr = wstr.as_ptr();
    unsafe {
        AddRecentDocument(wstr);
    }
}

pub fn is_installed() -> bool {
    let (_, _, _, exe) = get_install_info();
    std::fs::metadata(exe).is_ok()
}

pub fn get_reg(name: &str) -> String {
    let (subkey, _, _, _) = get_install_info();
    get_reg_of(&subkey, name)
}

fn get_reg_of(subkey: &str, name: &str) -> String {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    if let Ok(tmp) = hklm.open_subkey(subkey.replace("HKEY_LOCAL_MACHINE\\", "")) {
        if let Ok(v) = tmp.get_value(name) {
            return v;
        }
    }
    "".to_owned()
}

fn get_public_base_dir() -> PathBuf {
    if let Ok(allusersprofile) = std::env::var("ALLUSERSPROFILE") {
        let path = PathBuf::from(&allusersprofile);
        if path.exists() {
            return path;
        }
    }
    if let Ok(public) = std::env::var("PUBLIC") {
        let path = PathBuf::from(public).join("Documents");
        if path.exists() {
            return path;
        }
    }
    let program_data_dir = PathBuf::from("C:\\ProgramData");
    if program_data_dir.exists() {
        return program_data_dir;
    }
    std::env::temp_dir()
}

/// NeoDesk's own folder, apart from RustDesk\RustDeskCustomClientStaging,
/// which stock RustDesk's custom clients use.
#[inline]
pub fn get_custom_client_staging_dir() -> PathBuf {
    get_public_base_dir()
        .join("NeoDesk")
        .join("CustomClientStaging")
}

/// Removes the custom client staging directory.
///
/// Current behavior: intentionally a no-op (does not delete).
///
/// Rationale
/// - The staging directory only contains a small `custom.txt`, leaving it is harmless.
/// - Deleting directories under a public location (e.g., C:\\ProgramData\\NeoDesk) is
///   susceptible to TOCTOU attacks if an unprivileged user can replace the path with a
///   symlink/junction between checks and deletion.
///
/// Future work:
/// - Use the files (if needed) in the installation directory instead of a public location.
///   This directory only contains a small `custom.txt` file.
/// - Pass the custom client name directly via command line
///   or environment variable during update installation. Then no staging directory is needed.
#[inline]
pub fn remove_custom_client_staging_dir(staging_dir: &Path) -> ResultType<bool> {
    if !staging_dir.exists() {
        return Ok(false);
    }

    // First explicitly removes `custom.txt` to ensure stale config is never replayed,
    // even if the subsequent directory removal fails.
    //
    // `std::fs::remove_file` on a symlink removes the symlink itself, not the target,
    // so this is safe even in a TOCTOU race.
    let custom_txt_path = staging_dir.join("custom.txt");
    if custom_txt_path.exists() {
        allow_err!(std::fs::remove_file(&custom_txt_path));
    }

    // Intentionally not deleting. See the function docs for rationale.
    log::debug!(
        "Skip deleting staging directory {:?} (intentional to avoid TOCTOU)",
        staging_dir
    );
    Ok(false)
}

// Prepare custom client update by copying staged custom.txt to current directory and loading it.
// Returns:
// 1. Ok(true) if preparation was successful or no staging directory exists.
// 2. Ok(false) if custom.txt file exists but has invalid contents or fails security checks
//    (e.g., is a symlink or has invalid contents).
// 3. Err if any unexpected error occurs during file operations.
pub fn prepare_custom_client_update() -> ResultType<bool> {
    let custom_client_staging_dir = get_custom_client_staging_dir();
    if !verified_update::is_system_staging(&custom_client_staging_dir) {
        return Ok(true);
    }
    let current_exe = std::env::current_exe()?;
    let current_exe_dir = current_exe
        .parent()
        .ok_or(anyhow!("Cannot get parent directory of current exe"))?;

    let staging_dir = custom_client_staging_dir.clone();
    let clear_staging_on_exit = crate::SimpleCallOnReturn {
        b: true,
        f: Box::new(
            move || match remove_custom_client_staging_dir(&staging_dir) {
                Ok(existed) => {
                    if existed {
                        log::info!("Custom client staging directory removed successfully.");
                    }
                }
                Err(e) => {
                    log::error!(
                        "Failed to remove custom client staging directory {:?}: {}",
                        staging_dir,
                        e
                    );
                }
            },
        ),
    };

    if custom_client_staging_dir.exists() {
        let custom_txt_path = custom_client_staging_dir.join("custom.txt");
        if !custom_txt_path.exists() {
            return Ok(true);
        }

        let metadata = std::fs::symlink_metadata(&custom_txt_path)?;
        if metadata.is_symlink() {
            log::error!(
                "custom.txt is a symlink. Refusing to load custom client for security reasons."
            );
            drop(clear_staging_on_exit);
            return Ok(false);
        }
        if metadata.is_file() {
            // Copy custom.txt to current directory
            let local_custom_file_path = current_exe_dir.join("custom.txt");
            log::debug!(
                "Copying staged custom file from {:?} to {:?}",
                custom_txt_path,
                local_custom_file_path
            );

            // No need to check symlink before copying.
            // `load_custom_client()` will fail if the file is not valid.
            fs::copy(&custom_txt_path, &local_custom_file_path)?;
            log::info!("Staged custom client file copied to current directory.");

            // Load custom client
            let is_custom_file_exists =
                local_custom_file_path.exists() && local_custom_file_path.is_file();
            crate::load_custom_client();

            // Remove the copied custom.txt file
            allow_err!(fs::remove_file(&local_custom_file_path));

            // Check if loaded successfully
            if is_custom_file_exists && !crate::common::is_custom_client() {
                // The custom.txt file existed, but its contents are invalid.
                log::error!("Failed to load custom client from custom.txt.");
                drop(clear_staging_on_exit);
                // ERROR_INVALID_DATA
                return Ok(false);
            }
        } else {
            log::info!("No custom client files found in staging directory.");
        }
    } else {
        log::info!(
            "Custom client staging directory {:?} does not exist.",
            custom_client_staging_dir
        );
    }

    Ok(true)
}

pub fn get_license_from_exe_name() -> ResultType<CustomServer> {
    let mut exe = std::env::current_exe()?.to_str().unwrap_or("").to_owned();
    // if defined portable appname entry, replace original executable name with it.
    if let Ok(portable_exe) = std::env::var(PORTABLE_APPNAME_RUNTIME_ENV_KEY) {
        exe = portable_exe;
    }
    get_custom_server_from_string(&exe)
}

// We can't directly use `RegKey::set_value` to update the registry value, because it will fail with `ERROR_ACCESS_DENIED`
// So we have to use `run_cmds` to update the registry value.
pub fn update_install_option(k: &str, v: &str) -> ResultType<()> {
    // Don't update registry if not installed or not server process.
    if !is_installed() || !crate::is_server() {
        return Ok(());
    }
    if ![REG_NAME_INSTALL_PRINTER].contains(&k) || !["0", "1"].contains(&v) {
        return Ok(());
    }
    let app_name = crate::get_app_name();
    let ext = app_name.to_lowercase();
    let cmds = format!(
        "chcp 65001 && {}",
        install_commands::add_install_option(&ext, k, v)
    );
    run_cmds(cmds, false, "update_install_option")?;
    Ok(())
}

#[inline]
pub fn is_win_server() -> bool {
    unsafe { is_windows_server() > 0 }
}

pub fn bootstrap() -> bool {
    if let Ok(lic) = get_license_from_exe_name() {
        *config::EXE_RENDEZVOUS_SERVER.write().unwrap() = lic.host.clone();
    }

    #[cfg(debug_assertions)]
    {
        true
    }
    #[cfg(not(debug_assertions))]
    {
        // This function will cause `'sciter.dll' was not found neither in PATH nor near the current executable.` when debugging RustDesk.
        set_safe_load_dll()
    }
}

#[cfg(not(debug_assertions))]
fn set_safe_load_dll() -> bool {
    if !unsafe { set_default_dll_directories() } {
        return false;
    }

    // `SetDllDirectoryW` should never fail.
    // https://docs.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setdlldirectoryw
    if unsafe { SetDllDirectoryW(wide_string("").as_ptr()) == FALSE } {
        eprintln!("SetDllDirectoryW failed: {}", io::Error::last_os_error());
        return false;
    }

    true
}

// https://docs.microsoft.com/en-us/windows/win32/api/libloaderapi/nf-libloaderapi-setdefaultdlldirectories
#[cfg(not(debug_assertions))]
unsafe fn set_default_dll_directories() -> bool {
    let module = LoadLibraryExW(
        wide_string("Kernel32.dll").as_ptr(),
        0 as _,
        LOAD_LIBRARY_SEARCH_SYSTEM32,
    );
    if module.is_null() {
        return false;
    }

    match CString::new("SetDefaultDllDirectories") {
        Err(e) => {
            eprintln!("CString::new failed: {}", e);
            return false;
        }
        Ok(func_name) => {
            let func = GetProcAddress(module, func_name.as_ptr());
            if func.is_null() {
                eprintln!("GetProcAddress failed: {}", io::Error::last_os_error());
                return false;
            }
            type SetDefaultDllDirectories = unsafe extern "system" fn(DWORD) -> BOOL;
            let func: SetDefaultDllDirectories = std::mem::transmute(func);
            if func(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS) == FALSE {
                eprintln!(
                    "SetDefaultDllDirectories failed: {}",
                    io::Error::last_os_error()
                );
                return false;
            }
        }
    }
    true
}

fn get_custom_icon(install_dir: &str, exe: &str) -> Option<String> {
    const RELATIVE_ICON_PATH: &str = "data\\flutter_assets\\assets\\icon.ico";
    if crate::is_custom_client() {
        if let Some(p) = PathBuf::from(exe).parent() {
            let alter_icon_path = p.join(RELATIVE_ICON_PATH);
            if alter_icon_path.exists() {
                // During installation, files under `install_dir` may not exist yet.
                // So we validate the icon from the current executable directory first.
                // But for shortcut/registry icon location, we should point to the final
                // installed path so the icon works across different Windows users.
                if let Ok(metadata) = std::fs::symlink_metadata(&alter_icon_path) {
                    if metadata.is_symlink() {
                        log::warn!(
                            "Custom icon at {:?} is a symlink, refusing to use it.",
                            alter_icon_path
                        );
                        return None;
                    }
                    if metadata.is_file() {
                        return if install_dir.is_empty() {
                            Some(alter_icon_path.to_string_lossy().to_string())
                        } else {
                            Some(format!("{}\\{}", install_dir, RELATIVE_ICON_PATH))
                        };
                    }
                }
            }
        }
    }
    None
}

#[inline]
fn get_shortcut_icon_location(install_dir: &str, exe: &str) -> String {
    if exe.is_empty() {
        return "".to_owned();
    }

    get_custom_icon(install_dir, exe)
        .map(|p| format!("oLink.IconLocation = \"{}\"", p))
        .unwrap_or_default()
}

pub fn create_shortcut(id: &str) -> ResultType<()> {
    if !crate::common::is_valid_untrusted_peer_id(id) {
        bail!("Invalid peer id for shortcut");
    }

    let exe = std::env::current_exe()?.to_str().unwrap_or("").to_owned();
    // https://github.com/rustdesk/rustdesk/issues/13735
    // Replace ':' with '_' for filename since ':' is not allowed in Windows filenames
    // https://github.com/rustdesk/hbb_common/blob/8b0e25867375ba9e6bff548acf44fe6d6ffa7c0e/src/config.rs#L1384
    let filename = id.replace(':', "_");
    let shortcut_icon_location = get_shortcut_icon_location("", &exe);
    let shortcut = write_vbs(
        format!(
            "
Set oWS = WScript.CreateObject(\"WScript.Shell\")
strDesktop = oWS.SpecialFolders(\"Desktop\")
Set objFSO = CreateObject(\"Scripting.FileSystemObject\")
sLinkFile = objFSO.BuildPath(strDesktop, \"{filename}.lnk\")
Set oLink = oWS.CreateShortcut(sLinkFile)
    oLink.TargetPath = \"{exe}\"
    oLink.Arguments = \"--connect {id}\"
    {shortcut_icon_location}
oLink.Save
        "
        ),
        "connect_shortcut",
    )?
    .to_str()
    .unwrap_or("")
    .to_owned();
    let result = std::process::Command::new("cscript")
        .arg(&shortcut)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    allow_err!(std::fs::remove_file(shortcut));
    result?;
    Ok(())
}

pub fn enable_lowlevel_keyboard(hwnd: HWND) {
    let ret = unsafe { win32_enable_lowlevel_keyboard(hwnd) };
    if ret != 0 {
        log::error!("Failure grabbing keyboard");
        return;
    }
}

pub fn disable_lowlevel_keyboard(hwnd: HWND) {
    unsafe { win32_disable_lowlevel_keyboard(hwnd) };
}

pub fn stop_system_key_propagate(v: bool) {
    unsafe { win_stop_system_key_propagate(if v { TRUE } else { FALSE }) };
}

pub fn get_win_key_state() -> bool {
    unsafe { is_win_down() == TRUE }
}

pub fn quit_gui() {
    std::process::exit(0);
    // unsafe { PostQuitMessage(0) }; // some how not work
}

/// Shows a box of Windows' own in `session`. With `wait` it returns what was
/// pressed, or 32000 when `seconds` ran out; 0 seconds: no limit.
pub fn show_box(session: u32, title: &str, body: &str, style: u32, seconds: u32, wait: bool) -> io::Result<u32> {
    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSSendMessageW(
            server: *mut std::ffi::c_void,
            session_id: u32,
            title: *const u16,
            title_len: u32,
            message: *const u16,
            message_len: u32,
            style: u32,
            timeout: u32,
            response: *mut u32,
            wait: i32,
        ) -> i32;
    }
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
    // Windows draws the box's text as it is: no markup, no links
    let (title, body) = (wide(title), wide(&body.replace('\n', "\r\n")));
    let mut response = 0u32;
    let ok = unsafe {
        WTSSendMessageW(
            std::ptr::null_mut(),
            session,
            title.as_ptr(),
            (title.len() * 2) as u32,
            body.as_ptr(),
            (body.len() * 2) as u32,
            style,
            seconds,
            &mut response,
            wait as i32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(response)
}

pub fn get_user_token(session_id: u32, as_user: bool) -> HANDLE {
    let mut token = NULL as HANDLE;
    unsafe {
        let mut _token_pid = 0;
        if FALSE
            == GetSessionUserTokenWin(
                &mut token as _,
                session_id,
                if as_user { TRUE } else { FALSE },
                &mut _token_pid,
            )
        {
            NULL as _
        } else {
            token
        }
    }
}

/// Waits until `process` ends and answers its exit status.
pub fn wait_for_exit(process: &std::os::windows::io::OwnedHandle) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    let handle = process.as_raw_handle() as HANDLE;
    let mut status = 0;
    unsafe {
        let ended = winapi::um::synchapi::WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0;
        (ended && GetExitCodeProcess(handle, &mut status) == TRUE).then_some(status)
    }
}

pub fn run_uac(exe: &str, arg: &str) -> ResultType<bool> {
    let wop = wide_string("runas");
    let wexe = wide_string(exe);
    let warg;
    unsafe {
        let ret = ShellExecuteW(
            NULL as _,
            wop.as_ptr() as _,
            wexe.as_ptr() as _,
            if arg.is_empty() {
                NULL as _
            } else {
                warg = wide_string(arg);
                warg.as_ptr() as _
            },
            NULL as _,
            SW_SHOWNORMAL,
        );
        return Ok(ret as i32 > 32);
    }
}

/// Unlock with administrator rights: an elevated process of the client
/// tells the service that this window may change the locked settings
/// (neodeskapp/neodesk#439). True once the service took it.
pub fn check_super_user_permission() -> ResultType<bool> {
    let exe = std::env::current_exe()?;
    let arguments = format!("--unlock-settings {}", std::process::id());
    Ok(installer_shell::run_elevated_and_wait(&exe, &arguments, false)? == 0)
}

/// Runs this app with `arguments` and administrator rights, for which Windows
/// asks, and waits for its exit code. Err without the rights. It may show a
/// question, which Windows would hide with a process started hidden.
pub fn run_as_administrator(arguments: &str) -> ResultType<u32> {
    installer_shell::run_elevated_and_wait(&std::env::current_exe()?, arguments, true)
}

pub fn elevate(arg: &str) -> ResultType<bool> {
    run_uac(
        std::env::current_exe()?
            .to_string_lossy()
            .to_string()
            .as_str(),
        arg,
    )
}

pub fn run_as_system(arg: &str) -> ResultType<()> {
    let exe = std::env::current_exe()?.to_string_lossy().to_string();
    if impersonate_system::run_as_system(&exe, arg).is_err() {
        bail!(format!("Failed to run {} as system", exe));
    }
    Ok(())
}

pub fn elevate_or_run_as_system(is_setup: bool, is_elevate: bool, is_run_as_system: bool) {
    // avoid possible run recursively due to failed run.
    log::info!(
        "elevate: {} -> {:?}, run_as_system: {} -> {}",
        is_elevate,
        is_elevated(None),
        is_run_as_system,
        crate::username(),
    );
    let mut arg_elevate = if is_setup {
        "--noinstall --elevate"
    } else {
        "--elevate"
    }
    .to_owned();
    let mut arg_run_as_system = if is_setup {
        "--noinstall --run-as-system"
    } else {
        "--run-as-system"
    }
    .to_owned();
    let shmem_name_from_args = crate::portable_service::portable_service_shmem_name_from_args();
    if shmem_name_from_args.is_none() && crate::portable_service::has_portable_service_shmem_arg() {
        log::error!("Invalid portable service shared memory argument, aborting elevation flow");
        // This is a malformed bootstrap argument in a privilege-sensitive path.
        // Keep fail-closed process termination here to avoid continuing elevation
        // with inconsistent shared-memory contract.
        std::process::exit(1);
    }
    if let Some(shmem_name) = shmem_name_from_args {
        // The quick support mark goes along: neither step can tell it again
        let shmem_arg = crate::portable_service::portable_service_launch_args(
            &shmem_name,
            crate::portable_service::quick_support_launcher_from_args(),
        );
        arg_elevate.push(' ');
        arg_elevate.push_str(&shmem_arg);
        arg_run_as_system.push(' ');
        arg_run_as_system.push_str(&shmem_arg);
    }
    if is_root() {
        if is_run_as_system {
            log::info!("run portable service");
            crate::portable_service::server::run_portable_service();
        }
    } else {
        match is_elevated(None) {
            Ok(elevated) => {
                if elevated {
                    if !is_run_as_system {
                        if run_as_system(arg_run_as_system.as_str()).is_ok() {
                            std::process::exit(0);
                        } else {
                            log::error!(
                                "Failed to run as system, error {}",
                                io::Error::last_os_error()
                            );
                        }
                    }
                } else {
                    if !is_elevate {
                        if let Ok(true) = elevate(arg_elevate.as_str()) {
                            std::process::exit(0);
                        } else {
                            log::error!("Failed to elevate, error {}", io::Error::last_os_error());
                        }
                    }
                }
            }
            Err(_) => log::error!(
                "Failed to get elevation status, error {}",
                io::Error::last_os_error()
            ),
        }
        // Who started this process reads from its status that the rights
        // didn't come (portable_service.rs follow_start)
        std::process::exit(1);
    }
}

pub fn is_elevated(process_id: Option<DWORD>) -> ResultType<bool> {
    use hbb_common::platform::windows::RAIIHandle;
    unsafe {
        let handle: HANDLE = match process_id {
            Some(process_id) => OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, process_id),
            None => GetCurrentProcess(),
        };
        if handle == NULL {
            bail!(
                "Failed to open process, error {}",
                io::Error::last_os_error()
            )
        }
        let _handle = RAIIHandle(handle);
        let mut token: HANDLE = mem::zeroed();
        if OpenProcessToken(handle, TOKEN_QUERY, &mut token) == FALSE {
            bail!(
                "Failed to open process token, error {}",
                io::Error::last_os_error()
            )
        }
        let _token = RAIIHandle(token);
        token_is_elevated(token)
    }
}

fn token_is_elevated(token: HANDLE) -> ResultType<bool> {
    unsafe {
        let mut token_elevation: TOKEN_ELEVATION = mem::zeroed();
        let mut size: DWORD = 0;
        if GetTokenInformation(
            token,
            TokenElevation,
            (&mut token_elevation) as *mut _ as *mut c_void,
            mem::size_of::<TOKEN_ELEVATION>() as _,
            &mut size,
        ) == FALSE
        {
            bail!(
                "Failed to get token information, error {}",
                io::Error::last_os_error()
            )
        }

        Ok(token_elevation.TokenIsElevated != 0)
    }
}

#[inline]
unsafe fn read_token_user_buffer(token: WinHANDLE, subject: &str) -> ResultType<Vec<u8>> {
    let mut token_user_size = 0u32;
    let get_info_result = WinGetTokenInformation(token, TokenUser, None, 0, &mut token_user_size);
    match get_info_result {
        Ok(()) => {
            if token_user_size == 0 {
                bail!(
                    "Failed to get {} token user size: unexpected zero buffer size",
                    subject
                );
            }
        }
        Err(e) => {
            // Allow expected size-probe failures if Windows still returns required size.
            let is_insufficient_buffer =
                e.code() == windows::core::HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER as u32);
            let is_bad_length =
                e.code() == windows::core::HRESULT::from_win32(ERROR_BAD_LENGTH as u32);
            if (!is_insufficient_buffer && !is_bad_length) || token_user_size == 0 {
                bail!("Failed to get {} token user size: {}", subject, e);
            }
        }
    }

    let mut buffer = vec![0u8; token_user_size as usize];
    WinGetTokenInformation(
        token,
        TokenUser,
        Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
        token_user_size,
        &mut token_user_size,
    )
    .map_err(|e| anyhow!("Failed to get {} token user: {}", subject, e))?;

    let min_size = std::mem::size_of::<TOKEN_USER>();
    if buffer.len() < min_size {
        bail!(
            "Failed to parse {} token user: buffer too small (got {}, need >= {})",
            subject,
            buffer.len(),
            min_size
        );
    }
    Ok(buffer)
}

/// Similar to `is_root()` / `is_local_system()` but for an arbitrary process.
///
/// Returns `true` if the target process is running as LocalSystem (SID: S-1-5-18).
///
/// TODO: After a few releases of real-world validation, consider replacing
/// the legacy `is_local_system()` with this implementation.
pub fn is_process_running_as_system(process_id: DWORD) -> ResultType<bool> {
    unsafe {
        let process = WinOpenProcess(WIN_PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
            .map_err(|e| anyhow!("Failed to open process {}: {}", process_id, e))?;

        let mut token = WinHANDLE::default();
        let result = (|| -> ResultType<bool> {
            WinOpenProcessToken(process, WIN_TOKEN_QUERY, &mut token)
                .map_err(|e| anyhow!("Failed to open process {} token: {}", process_id, e))?;

            let token_subject = format!("process {}", process_id);
            let buffer = read_token_user_buffer(token, token_subject.as_str())?;
            let token_user: TOKEN_USER =
                std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_USER);
            Ok(IsWellKnownSid(token_user.User.Sid, WinLocalSystemSid).as_bool())
        })();

        if !token.is_invalid() {
            let _ = WinCloseHandle(token);
        }
        let _ = WinCloseHandle(process);
        result
    }
}

/// Reads the token of the client of the named pipe `pipe` (this process's
/// end of it) by impersonating it. Unlike opening the client's process, this
/// works when this process isn't elevated, and it is the client itself, not
/// whoever has its process ID now: the Identification level, which needs no
/// privilege, is enough to read the token. An error when the client allows no
/// impersonation (anonymous) or the token can't be read.
fn with_pipe_client_token<T>(
    pipe: WinHANDLE,
    read: impl FnOnce(WinHANDLE) -> ResultType<T>,
) -> ResultType<T> {
    use windows::Win32::{
        Security::RevertToSelf,
        System::{
            Pipes::ImpersonateNamedPipeClient,
            Threading::{GetCurrentThread, OpenThreadToken},
        },
    };
    unsafe {
        ImpersonateNamedPipeClient(pipe)
            .map_err(|e| anyhow!("Failed to impersonate the pipe client: {}", e))?;
        let mut token = WinHANDLE::default();
        let opened = OpenThreadToken(GetCurrentThread(), WIN_TOKEN_QUERY, true, &mut token);
        if RevertToSelf().is_err() {
            // This thread would go on as the client
            std::process::abort();
        }
        opened.map_err(|e| anyhow!("Failed to open the pipe client's token: {}", e))?;
        let result = read(token);
        let _ = WinCloseHandle(token);
        result
    }
}

fn token_is_local_system(token: WinHANDLE) -> ResultType<bool> {
    unsafe {
        let buffer = read_token_user_buffer(token, "the pipe client")?;
        let token_user: TOKEN_USER = std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_USER);
        Ok(IsWellKnownSid(token_user.User.Sid, WinLocalSystemSid).as_bool())
    }
}

/// Whether the client of the named pipe `pipe` runs as LocalSystem.
pub fn pipe_client_is_local_system(pipe: WinHANDLE) -> ResultType<bool> {
    with_pipe_client_token(pipe, token_is_local_system)
}

/// Whether the client of the named pipe `pipe` runs as LocalSystem or with
/// the rights of an administrator.
pub fn pipe_client_is_privileged(pipe: WinHANDLE) -> ResultType<bool> {
    with_pipe_client_token(pipe, |token| {
        Ok(token_is_local_system(token)? || token_is_administrator(token.0 as HANDLE))
    })
}

/// The folder Program Files of 64-bit programs, for this 64-bit one.
pub(crate) fn program_files() -> Option<PathBuf> {
    installer_shell::get_known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramFiles).ok()
}

pub fn get_process_executable_path(process_id: DWORD) -> ResultType<PathBuf> {
    const PROCESS_IMAGE_PATH_BUFFER_LEN: usize = 32 * 1024;
    unsafe {
        let process = WinOpenProcess(WIN_PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)
            .map_err(|e| anyhow!("Failed to open process {}: {}", process_id, e))?;

        let result = (|| -> ResultType<PathBuf> {
            let mut buffer = vec![0u16; PROCESS_IMAGE_PATH_BUFFER_LEN];
            let mut length = PROCESS_IMAGE_PATH_BUFFER_LEN as u32;
            WinQueryFullProcessImageNameW(
                process,
                windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
            .map_err(|e| anyhow!("Failed to query process {} image path: {}", process_id, e))?;
            if length == 0 {
                bail!(
                    "Failed to query process {} image path: empty result",
                    process_id
                );
            }
            buffer.truncate(length as usize);
            Ok(PathBuf::from(OsString::from_wide(&buffer)))
        })();

        let _ = WinCloseHandle(process);
        result
    }
}

pub fn is_foreground_window_elevated() -> ResultType<bool> {
    unsafe {
        let mut process_id: DWORD = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), &mut process_id);
        if process_id == 0 {
            bail!(
                "Failed to get processId, error {}",
                io::Error::last_os_error()
            )
        }
        is_elevated(Some(process_id))
    }
}

fn get_current_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}

pub fn get_double_click_time() -> u32 {
    unsafe { GetDoubleClickTime() }
}

pub fn wide_string(s: &str) -> Vec<u16> {
    use std::os::windows::prelude::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(Some(0).into_iter())
        .collect()
}

// This only changes mstsc's top-level window title. The full-screen connection
// bar is rendered separately and cannot be customized when mstsc.exe is
// launched as an independent process.
pub fn set_rdp_window_title(mut child: std::process::Child, name: String) {
    let name: String = name.chars().filter(|c| !c.is_control()).take(120).collect();
    if name.is_empty() {
        return;
    }
    let process_id = child.id();
    // mstsc owns the title and can restore "localhost" while connecting or
    // reconnecting. Follow only the process we launched and reapply the peer
    // name until it exits, so concurrent RDP sessions cannot rename each other.
    if let Err(err) = std::thread::Builder::new()
        .name("rdp-window-title".to_owned())
        .spawn(move || {
            let mut warned = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Err(err) => {
                        log::warn!("Failed to query mstsc process: {}", err);
                        break;
                    }
                    Ok(None) => match set_process_rdp_window_title(process_id, &name) {
                        Ok(()) => warned = false,
                        Err(err) if !warned => {
                            log::warn!("Failed to set RDP window title: {}", err);
                            warned = true;
                        }
                        Err(_) => {}
                    },
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        })
    {
        log::warn!("Failed to start RDP window title thread: {}", err);
    }
}

/// Hides the windows of this process and clears their titles. A window of
/// the same app started next finds a window of its name and class and hands
/// over to it instead of opening (flutter/windows/runner/main.cpp); the
/// window that runs without installing hides this way before it opens the
/// installed app and quits.
pub fn hide_own_windows() {
    unsafe extern "system" fn hide(hwnd: HWND, own: LPARAM) -> BOOL {
        let mut process_id = 0;
        GetWindowThreadProcessId(hwnd, &mut process_id);
        if process_id as LPARAM == own {
            ShowWindow(hwnd, SW_HIDE);
            let empty = [0u16];
            SetWindowTextW(hwnd, empty.as_ptr());
        }
        TRUE
    }
    unsafe {
        EnumWindows(Some(hide), GetCurrentProcessId() as LPARAM);
    }
}

fn set_process_rdp_window_title(process_id: DWORD, name: &str) -> io::Result<()> {
    struct Context {
        process_id: DWORD,
        title: Vec<u16>,
        error: Option<io::Error>,
    }

    unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let context = &mut *(lparam as *mut Context);
        let mut window_process_id = 0;
        GetWindowThreadProcessId(hwnd, &mut window_process_id);
        if window_process_id != context.process_id || IsWindowVisible(hwnd) == FALSE {
            return TRUE;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return TRUE;
        }
        let mut title = vec![0u16; len as usize + 1];
        let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as _);
        if len > 0 && String::from_utf16_lossy(&title[..len as usize]).contains("localhost") {
            if SetWindowTextW(hwnd, context.title.as_ptr()) == FALSE {
                context.error = Some(io::Error::last_os_error());
                return FALSE;
            }
        }
        TRUE
    }

    let mut context = Context {
        process_id,
        title: wide_string(name),
        error: None,
    };
    let enumerated =
        unsafe { EnumWindows(Some(enum_window), &mut context as *mut Context as LPARAM) };
    if let Some(err) = context.error {
        return Err(err);
    }
    if enumerated == FALSE {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// send message to currently shown window
pub fn send_message_to_hnwd(
    class_name: &str,
    window_name: &str,
    dw_data: usize,
    data: &str,
    show_window: bool,
) -> bool {
    unsafe {
        let class_name_utf16 = wide_string(class_name);
        let window_name_utf16 = wide_string(window_name);
        let window = FindWindowW(class_name_utf16.as_ptr(), window_name_utf16.as_ptr());
        if window.is_null() {
            log::warn!("no such window {}:{}", class_name, window_name);
            return false;
        }
        let mut data_struct = COPYDATASTRUCT::default();
        data_struct.dwData = dw_data;
        let mut data_zero: String = data.chars().chain(Some('\0').into_iter()).collect();
        println!("send {:?}", data_zero);
        data_struct.cbData = data_zero.len() as _;
        data_struct.lpData = data_zero.as_mut_ptr() as _;
        SendMessageW(
            window,
            WM_COPYDATA,
            0,
            &data_struct as *const COPYDATASTRUCT as _,
        );
        if show_window {
            ShowWindow(window, SW_NORMAL);
            SetForegroundWindow(window);
        }
    }
    return true;
}

pub fn get_logon_user_token(user: &str, pwd: &str) -> ResultType<HANDLE> {
    let user_split = user.split("\\").collect::<Vec<&str>>();
    let wuser = wide_string(user_split.get(1).unwrap_or(&user));
    let wpc = wide_string(user_split.get(0).unwrap_or(&""));
    let wpwd = wide_string(pwd);
    let mut ph_token: HANDLE = std::ptr::null_mut();
    let res = unsafe {
        LogonUserW(
            wuser.as_ptr(),
            wpc.as_ptr(),
            wpwd.as_ptr(),
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut ph_token as _,
        )
    };
    if res == FALSE {
        bail!(
            "Failed to log on user {}: {}",
            user,
            std::io::Error::last_os_error()
        );
    } else {
        if ph_token.is_null() {
            bail!(
                "Failed to log on user {}: {}",
                user,
                std::io::Error::last_os_error()
            );
        }
        Ok(ph_token)
    }
}

// Ensure the token returned is a primary token.
// If the provided token is an impersonation token, it duplicates it to a primary token.
// If the provided token is already a primary token, it returns it as is.
// The caller is responsible for closing the returned token handle.
pub fn ensure_primary_token(user_token: HANDLE) -> ResultType<HANDLE> {
    if user_token.is_null() || user_token == INVALID_HANDLE_VALUE {
        bail!("Invalid user token provided");
    }

    unsafe {
        let mut token_type: TOKEN_TYPE = 0;
        let mut return_length: DWORD = 0;

        if GetTokenInformation(
            user_token,
            TokenType,
            &mut token_type as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_TYPE>() as DWORD,
            &mut return_length,
        ) == FALSE
        {
            bail!(
                "Failed to get token type, error {}",
                io::Error::last_os_error()
            );
        }

        if token_type == TokenImpersonation {
            let mut duplicate_token: HANDLE = std::ptr::null_mut();
            let dup_res = DuplicateToken(user_token, SecurityImpersonation, &mut duplicate_token);
            CloseHandle(user_token);
            if dup_res == FALSE {
                bail!(
                    "Failed to duplicate token, error {}",
                    io::Error::last_os_error()
                );
            }
            Ok(duplicate_token)
        } else {
            Ok(user_token)
        }
    }
}

pub fn is_user_token_admin(user_token: HANDLE) -> ResultType<bool> {
    if user_token.is_null() || user_token == INVALID_HANDLE_VALUE {
        bail!("Invalid user token provided");
    }

    unsafe {
        let mut dw_size: DWORD = 0;
        GetTokenInformation(
            user_token,
            TokenGroups,
            std::ptr::null_mut(),
            0,
            &mut dw_size,
        );

        let last_error = GetLastError();
        if last_error != ERROR_INSUFFICIENT_BUFFER {
            bail!(
                "Failed to get token groups buffer size, error: {}",
                last_error
            );
        }
        if dw_size == 0 {
            bail!("Token groups buffer size is zero");
        }

        let mut buffer = vec![0u8; dw_size as usize];
        if GetTokenInformation(
            user_token,
            TokenGroups,
            buffer.as_mut_ptr() as *mut _,
            dw_size,
            &mut dw_size,
        ) == FALSE
        {
            bail!(
                "Failed to get token groups information, error: {}",
                io::Error::last_os_error()
            );
        }

        let p_token_groups = buffer.as_ptr() as *const TOKEN_GROUPS;
        let group_count = (*p_token_groups).GroupCount;

        if group_count == 0 {
            return Ok(false);
        }

        let mut nt_authority: SID_IDENTIFIER_AUTHORITY = SID_IDENTIFIER_AUTHORITY {
            Value: SECURITY_NT_AUTHORITY,
        };
        let mut administrators_group: PSID = std::ptr::null_mut();
        if AllocateAndInitializeSid(
            &mut nt_authority,
            2,
            SECURITY_BUILTIN_DOMAIN_RID,
            DOMAIN_ALIAS_RID_ADMINS,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut administrators_group,
        ) == FALSE
        {
            bail!(
                "Failed to allocate administrators group SID, error: {}",
                io::Error::last_os_error()
            );
        }
        if administrators_group.is_null() {
            bail!("Failed to create administrators group SID");
        }

        let mut is_admin = false;
        let groups =
            std::slice::from_raw_parts((*p_token_groups).Groups.as_ptr(), group_count as usize);
        for group in groups {
            if EqualSid(administrators_group, group.Sid) == TRUE {
                is_admin = true;
                break;
            }
        }

        if !administrators_group.is_null() {
            FreeSid(administrators_group);
        }

        Ok(is_admin)
    }
}

/// Whether a program with this token has the rights of an administrator: an
/// elevated token in which the Administrators group is enabled. A token
/// that `runas /trustlevel` or another restriction made keeps its
/// elevation but has the group for deny only (neodeskapp/neodesk#439).
fn token_is_administrator(token: HANDLE) -> bool {
    use winapi::um::winnt::{SE_GROUP_ENABLED, SE_GROUP_USE_FOR_DENY_ONLY};
    if !token_is_elevated(token).unwrap_or(false) {
        return false;
    }
    unsafe {
        let mut size: DWORD = 0;
        GetTokenInformation(token, TokenGroups, std::ptr::null_mut(), 0, &mut size);
        if size == 0 {
            return false;
        }
        let mut buffer = vec![0u8; size as usize];
        if GetTokenInformation(
            token,
            TokenGroups,
            buffer.as_mut_ptr() as *mut _,
            size,
            &mut size,
        ) == FALSE
        {
            return false;
        }
        let groups = buffer.as_ptr() as *const TOKEN_GROUPS;
        let groups =
            std::slice::from_raw_parts((*groups).Groups.as_ptr(), (*groups).GroupCount as usize);
        let mut nt_authority = SID_IDENTIFIER_AUTHORITY {
            Value: SECURITY_NT_AUTHORITY,
        };
        let mut administrators: PSID = std::ptr::null_mut();
        if AllocateAndInitializeSid(
            &mut nt_authority,
            2,
            SECURITY_BUILTIN_DOMAIN_RID,
            DOMAIN_ALIAS_RID_ADMINS,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut administrators,
        ) == FALSE
            || administrators.is_null()
        {
            return false;
        }
        let enabled = groups.iter().any(|group| {
            EqualSid(administrators, group.Sid) == TRUE
                && group.Attributes & SE_GROUP_ENABLED != 0
                && group.Attributes & SE_GROUP_USE_FOR_DENY_ONLY == 0
        });
        FreeSid(administrators);
        enabled
    }
}

/// Starts `exe arg` as the account `user` and returns its process. It
/// starts in the system folder: the caller's current folder can be one the
/// account can't open.
pub fn create_process_with_logon(
    user: &str,
    pwd: &str,
    exe: &str,
    arg: &str,
) -> ResultType<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    let dir = wide_string(&format!(
        "{}\\System32",
        std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned())
    ));
    let last_error_table = HashMap::from([
        (
            ERROR_LOGON_FAILURE,
            "The user name or password is incorrect.",
        ),
        (ERROR_ACCESS_DENIED, "Access is denied."),
    ]);

    unsafe {
        let user_split = user.split("\\").collect::<Vec<&str>>();
        let wuser = wide_string(user_split.get(1).unwrap_or(&user));
        let wpc = wide_string(user_split.get(0).unwrap_or(&""));
        let wpwd = wide_string(pwd);
        let cmd = if arg.is_empty() {
            format!("\"{}\"", exe)
        } else {
            format!("\"{}\" {}", exe, arg)
        };
        let mut wcmd = wide_string(&cmd);
        let mut si: STARTUPINFOW = mem::zeroed();
        si.wShowWindow = SW_HIDE as _;
        si.lpDesktop = NULL as _;
        si.cb = std::mem::size_of::<STARTUPINFOW>() as _;
        si.dwFlags = STARTF_USESHOWWINDOW;
        let mut pi: PROCESS_INFORMATION = mem::zeroed();
        let wexe = wide_string(exe);
        if FALSE
            == CreateProcessWithLogonW(
                wuser.as_ptr(),
                wpc.as_ptr(),
                wpwd.as_ptr(),
                LOGON_WITH_PROFILE,
                wexe.as_ptr(),
                wcmd.as_mut_ptr(),
                CREATE_UNICODE_ENVIRONMENT,
                NULL,
                dir.as_ptr(),
                &mut si as *mut STARTUPINFOW,
                &mut pi as *mut PROCESS_INFORMATION,
            )
        {
            let last_error = GetLastError();
            bail!(
                "CreateProcessWithLogonW failed : \"{}\", error {}",
                last_error_table
                    .get(&last_error)
                    .unwrap_or(&"Unknown error"),
                io::Error::from_raw_os_error(last_error as _)
            );
        }
        CloseHandle(pi.hThread);
        Ok(OwnedHandle::from_raw_handle(pi.hProcess as _))
    }
}

#[inline]
fn str_to_device_name(name: &str) -> [u16; 32] {
    let mut device_name: Vec<u16> = wide_string(name);
    if device_name.len() < 32 {
        device_name.resize(32, 0);
    }
    let mut result = [0; 32];
    result.copy_from_slice(&device_name[..32]);
    result
}

pub fn resolutions(name: &str) -> Vec<Resolution> {
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        let mut v = vec![];
        let mut num = 0;
        let device_name = str_to_device_name(name);
        loop {
            if EnumDisplaySettingsW(device_name.as_ptr(), num, &mut dm) == 0 {
                break;
            }
            let r = Resolution {
                width: dm.dmPelsWidth as _,
                height: dm.dmPelsHeight as _,
                ..Default::default()
            };
            if !v.contains(&r) {
                v.push(r);
            }
            num += 1;
        }
        v
    }
}

pub fn current_resolution(name: &str) -> ResultType<Resolution> {
    let device_name = str_to_device_name(name);
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as _;
        if EnumDisplaySettingsW(device_name.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) == 0 {
            bail!(
                "failed to get current resolution, error {}",
                io::Error::last_os_error()
            );
        }
        let r = Resolution {
            width: dm.dmPelsWidth as _,
            height: dm.dmPelsHeight as _,
            ..Default::default()
        };
        Ok(r)
    }
}

pub(super) fn change_resolution_directly(
    name: &str,
    width: usize,
    height: usize,
) -> ResultType<()> {
    let device_name = str_to_device_name(name);
    unsafe {
        let mut dm: DEVMODEW = std::mem::zeroed();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as _;
        dm.dmPelsWidth = width as _;
        dm.dmPelsHeight = height as _;
        dm.dmFields = DM_PELSHEIGHT | DM_PELSWIDTH;
        let res = ChangeDisplaySettingsExW(
            device_name.as_ptr(),
            &mut dm,
            NULL as _,
            CDS_UPDATEREGISTRY | CDS_GLOBAL | CDS_RESET,
            NULL,
        );
        if res != DISP_CHANGE_SUCCESSFUL {
            bail!(
                "ChangeDisplaySettingsExW failed, res={}, error {}",
                res,
                io::Error::last_os_error()
            );
        }
        Ok(())
    }
}

pub fn user_accessible_folder() -> ResultType<PathBuf> {
    let disk = std::env::var("SystemDrive").unwrap_or("C:".to_string());
    let dir1 = PathBuf::from(format!("{}\\ProgramData", disk));
    // NOTICE: "C:\Windows\Temp" requires permanent authorization.
    let dir2 = PathBuf::from(format!("{}\\Windows\\Temp", disk));
    let dir;
    if dir1.exists() {
        dir = dir1;
    } else if dir2.exists() {
        dir = dir2;
    } else {
        bail!("no valid user accessible folder");
    }
    Ok(dir)
}

#[inline]
pub fn uninstall_cert() -> ResultType<()> {
    cert::uninstall_cert()
}

mod cert {
    use hbb_common::ResultType;

    extern "C" {
        fn DeleteRustDeskTestCertsW();
    }
    pub fn uninstall_cert() -> ResultType<()> {
        unsafe {
            DeleteRustDeskTestCertsW();
        }
        Ok(())
    }
}

#[inline]
pub fn get_char_from_vk(vk: u32) -> Option<char> {
    get_char_from_unicode(get_unicode_from_vk(vk)?)
}

pub fn get_char_from_unicode(unicode: u16) -> Option<char> {
    let buff = [unicode];
    if let Some(chr) = String::from_utf16(&buff[..1]).ok()?.chars().next() {
        if chr.is_control() {
            return None;
        } else {
            Some(chr)
        }
    } else {
        None
    }
}

pub fn get_unicode_from_vk(vk: u32) -> Option<u16> {
    const BUF_LEN: i32 = 32;
    let mut buff = [0_u16; BUF_LEN as usize];
    let buff_ptr = buff.as_mut_ptr();
    let len = unsafe {
        let current_window_thread_id = GetWindowThreadProcessId(GetForegroundWindow(), null_mut());
        let layout = GetKeyboardLayout(current_window_thread_id);

        // refs: https://github.com/rustdesk-org/rdev/blob/25a99ce71ab42843ad253dd51e6a35e83e87a8a4/src/windows/keyboard.rs#L115
        let press_state = 129;
        let mut state: [BYTE; 256] = [0; 256];
        let shift_left = rdev::get_modifier(rdev::Key::ShiftLeft);
        let shift_right = rdev::get_modifier(rdev::Key::ShiftRight);
        if shift_left {
            state[VK_LSHIFT as usize] = press_state;
        }
        if shift_right {
            state[VK_RSHIFT as usize] = press_state;
        }
        if shift_left || shift_right {
            state[VK_SHIFT as usize] = press_state;
        }
        ToUnicodeEx(vk, 0x00, &state as _, buff_ptr, BUF_LEN, 0, layout)
    };
    if len == 1 {
        Some(buff[0])
    } else {
        None
    }
}

pub fn is_process_consent_running() -> ResultType<bool> {
    let output = std::process::Command::new("tasklist")
        .args(["/NH", "/FO", "CSV", "/FI", "IMAGENAME eq consent.exe"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    // Without one it says so in the system's language
    Ok(output.status.success() && output.stdout.to_ascii_lowercase().starts_with(b"\"consent.exe\""))
}

pub struct WakeLock(u32);
// Failed to compile keepawake-rs on i686
impl WakeLock {
    pub fn new(display: bool, idle: bool, sleep: bool) -> Self {
        let mut flag = ES_CONTINUOUS;
        if display {
            flag |= ES_DISPLAY_REQUIRED;
        }
        if idle {
            flag |= ES_SYSTEM_REQUIRED;
        }
        if sleep {
            flag |= ES_AWAYMODE_REQUIRED;
        }
        unsafe { SetThreadExecutionState(flag) };
        WakeLock(flag)
    }

    pub fn set_display(&mut self, display: bool) -> ResultType<()> {
        let flag = if display {
            self.0 | ES_DISPLAY_REQUIRED
        } else {
            self.0 & !ES_DISPLAY_REQUIRED
        };
        if flag != self.0 {
            unsafe { SetThreadExecutionState(flag) };
            self.0 = flag;
        }
        Ok(())
    }
}

impl Drop for WakeLock {
    fn drop(&mut self) {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
    }
}

// `check_process("--tray", ..)` can miss a tray process that is already running,
// and every miss spawns one more tray icon.
//
// The case confirmed in #15689: `run_after_run_cmds()` spawns the tray in the
// caller's own context, so installing or toggling the service from a RustDesk
// that was itself started elevated leaves a high integrity tray behind. A main
// window started normally afterwards runs at medium integrity and cannot open
// that process with `PROCESS_QUERY_INFORMATION | PROCESS_VM_READ`. sysinfo then
// falls back to `PROCESS_QUERY_LIMITED_INFORMATION`, which is not enough for
// `GetModuleFileNameExW`, so the executable path comes back empty and the tray
// is skipped before its command line is ever looked at.
//
// A second blind spot: 32-bit builds read the command line through `wmic`
// (#11638), which is no longer installed by default since Windows 11 24H2.
//
// Both are cases of one process failing to inspect another, and patching the
// inspection has regressed twice already (#6692), so use a named mutex instead:
// the kernel answers without us needing any access to the other process.
//
// Returns `false` if another tray process is already running in this session.
pub fn try_lock_tray_single_instance() -> bool {
    use winapi::um::{
        errhandlingapi::SetLastError,
        synchapi::CreateMutexW,
    };
    // `Local\` is the per session namespace, so the name is scoped to this
    // session already and cannot be squatted by another user.
    let name = wide_string(&format!("Local\\{}_tray", crate::get_app_name()));
    unsafe {
        // A successful `CreateMutexW` doesn't clear the last error, clear it to
        // reliably detect `ERROR_ALREADY_EXISTS`.
        SetLastError(0);
        // The handle is deliberately kept open for the lifetime of the process.
        let handle = CreateMutexW(null_mut(), FALSE, name.as_ptr());
        let last_error = GetLastError();
        if !handle.is_null() {
            if last_error == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return false;
            }
            return true;
        }
        if last_error == ERROR_ACCESS_DENIED {
            // The mutex exists but was created by a tray running at a higher
            // integrity level, which is exactly the elevated tray described
            // above. Defer to it instead of adding a second icon.
            return false;
        }
        // Unexpected: show the tray icon anyway, a duplicated icon is better
        // than never showing the tray icon at all.
        log::warn!(
            "Failed to create the tray single instance mutex: {}",
            io::Error::from_raw_os_error(last_error as _)
        );
        true
    }
}

pub fn uninstall_service(show_new_window: bool, _: bool) -> bool {
    log::info!("Uninstalling service...");
    let (_, path, _, exe) = get_install_info();
    let filter = kill_filter(&[path.as_str()], false);
    Config::set_option("stop-service".into(), "Y".into());
    let app_name = crate::get_app_name();
    let cmds = format!(
        "
    chcp 65001
    {remove_service}
    if exist \"%PROGRAMDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\{app_name} Tray.lnk\" del /f /q \"%PROGRAMDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\{app_name} Tray.lnk\"
    taskkill /F /IM {broker_exe}{filter}
    {kill_processes}
    ",
        remove_service = service_step(
            install_commands::ServiceStep::Remove,
            &exe,
            runs_as_installed(&exe),
            format!(
                "{}\n{}",
                install_commands::stop_service(&app_name),
                install_commands::delete_service(&app_name)
            ),
        ),
        broker_exe = WIN_TOPMOST_INJECTED_PROCESS_EXE,
        kill_processes = install_commands::kill_processes(&crate::get_exe_name(), &filter),
    );
    if let Err(err) = run_cmds(cmds, false, "uninstall") {
        Config::set_option("stop-service".into(), "".into());
        log::debug!("{err}");
        return true;
    }
    run_after_run_cmds(!show_new_window);
    std::process::exit(0);
}

fn get_install_service_commands(path: &str, exe: &str) -> ResultType<InstallCommands> {
    let app_name = crate::get_app_name();
    for value in [path, exe] {
        validate_install_value(value)?;
    }
    let config_path = Config::file();
    validate_install_value(
        config_path
            .to_str()
            .ok_or_else(|| anyhow!("Configuration path is not valid Unicode"))?,
    )?;
    let shortcut_icon_location = get_custom_icon(path, exe);
    if let Some(icon) = shortcut_icon_location.as_deref() {
        validate_install_value(icon)?;
    }
    let (tray_shortcut_commands, tray_shortcut_file) =
        staged_tray_shortcut_commands(&app_name, exe, shortcut_icon_location.as_deref())?;
    let filter = kill_filter(&[path], false);
    let knows_command = runs_as_installed(exe);
    // This version's service takes the settings over itself; another one's
    // doesn't know the file
    let import = if SERVICE_IMPORTS && knows_command {
        install_folder_file_commands(&import_file().into_iter().collect::<Vec<_>>(), path)?
    } else {
        get_import_config(exe).into()
    };
    let script = format!(
        "
chcp 65001
{kill_processes}
{tray_shortcut_commands}
copy /Y \"%RUSTDESK_OUTPUT_DIR%\\{app_name} Tray.lnk\" \"%PROGRAMDATA%\\Microsoft\\Windows\\Start Menu\\Programs\\Startup\\\"
{import_config}
{create_service}
    ",
        kill_processes = install_commands::kill_processes(&crate::get_exe_name(), &filter),
        import_config = import.script,
        create_service = get_create_service(exe, knows_command),
    );
    Ok(InstallCommands {
        script,
        files: import.files.into_iter().chain([tray_shortcut_file]).collect(),
    })
}

pub fn install_service() -> bool {
    // It ends this process when it worked
    if let Err(err) = try_install_service() {
        log::error!("{err}");
    }
    true
}

/// Accept connections on a computer without the service: sets it up, and says
/// why when that failed. A declined prompt is no failure.
pub fn install_service_or_tell() {
    if let Err(err) = try_install_service() {
        let text = err.to_string();
        log::error!("{text}");
        if !install_progress::is_cancelled(&text) {
            std::thread::spawn(move || message_box(&text, true));
        }
    }
}

/// Sets up the service and ends this process, which the service's own replaces.
fn try_install_service() -> ResultType<()> {
    // The service runs the installed binary. An exe next to an older install,
    // or one whose version it can't read, would set up the old version's
    // service; it offers the update instead.
    if let Some((standing, installed)) = installed_standing() {
        if !crate::install_standing::may_set_up_service(standing) {
            log::warn!(
                "Not setting up the service of the installed {installed:?} from {}",
                crate::VERSION
            );
            return Ok(());
        }
    }
    let Some(_installing) = crate::platform::InstallingService::try_new() else {
        return Ok(());
    };
    log::info!("Installing service...");
    let (_, path, _, exe) = get_install_info();
    let previous_stop_service = Config::get_option("stop-service");
    Config::set_option("stop-service".into(), "".into());
    let cmds = match get_install_service_commands(&path, &exe) {
        Ok(cmds) => cmds,
        Err(err) => {
            Config::set_option("stop-service".into(), previous_stop_service);
            // An antivirus can already refuse the files
            bail!(installer_handoff::failure_text(&err.to_string()));
        }
    };
    crate::ipc::EXIT_RECV_CLOSE.store(false, Ordering::Relaxed);
    if let Err(err) = run_cmds(cmds, false, "install") {
        Config::set_option("stop-service".into(), previous_stop_service);
        crate::ipc::EXIT_RECV_CLOSE.store(true, Ordering::Relaxed);
        return Err(err);
    }
    run_after_run_cmds(true);
    std::process::exit(0);
}

/// Calculate the total size of a directory in KB
/// Does not follow symlinks to prevent directory traversal attacks.
fn get_directory_size_kb(path: &str) -> u64 {
    let mut total_size = 0u64;
    let mut stack = vec![PathBuf::from(path)];

    while let Some(current_path) = stack.pop() {
        let entries = match std::fs::read_dir(&current_path) {
            Ok(entries) => entries,
            Err(_) => continue,
        };

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };

            let metadata = match std::fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };

            if metadata.is_symlink() {
                continue;
            }

            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                total_size = total_size.saturating_add(metadata.len());
            }
        }
    }

    total_size / 1024
}

pub fn update_me(debug: bool) -> ResultType<()> {
    update_me_with(debug, false)
}

/// [`update_me`]. `opens_after`: whoever calls it opens the person's window
/// after the update, so a second one doesn't open here.
fn update_me_with(debug: bool, opens_after: bool) -> ResultType<()> {
    let app_name = crate::get_app_name();
    let src_exe = std::env::current_exe()?.to_string_lossy().to_string();
    let (subkey, path, _, exe) = get_install_info();
    // The paths stand in the elevated script: refuse what cmd.exe would
    // change there before anything is stopped or copied, as the exe
    // installer does
    for value in [&src_exe, &exe, &path] {
        if !install_commands::safe_in_script(value) {
            bail!("Update path {value:?} contains characters unsafe for cmd.exe");
        }
    }
    let is_installed = std::fs::metadata(&exe).is_ok();
    if !is_installed {
        // The app is installed under its name before the rename: the update
        // installs it under the new name, which removes the old install
        if let Some((old, old_path, _)) = renamed_install() {
            log::info!("{app_name} is installed as {old} in {old_path}, the update installs it anew");
            return install_me(&renamed_install_options(old), "".to_owned(), true, debug, None);
        }
        bail!(crate::lang::translate_with("nd-update-error-not-installed", &[app_name.as_str()]));
    }
    let is_msi = is_msi_installed().ok();
    let reg_msi_key = get_reg_msi_key(&subkey, is_msi)?;

    let app_exe_name = &format!("{}.exe", crate::get_exe_name());
    // NOTE: The pids below are matched by command line, which can silently come
    // back empty even while the processes are running:
    // - a 32-bit build cannot read the command line of a 64-bit process, so it
    //   shells out to `wmic` instead (#11638), and `wmic` is no longer installed
    //   by default since Windows 11 24H2;
    // - a non-elevated process cannot read the command line of an elevated one.
    // The `taskkill` in the commands below matches by image name and is not
    // affected, but `*_sessions` are then empty, so `_restore_session_guard`
    // silently restores nothing and the update leaves the user without a tray
    // icon and main window until the app is launched again. Reading the command
    // line through `NtQueryInformationProcess` instead would fix the queries for
    // every caller.
    // An exe that updates the installed client from its own window runs
    // without arguments too; it ends itself once the update is done.
    // Another NeoDesk app's windows and tray stay (neodeskapp/neodesk#616)
    let other_apps = other_apps_pids(&[path.as_str()]);
    let main_window_pids =
        crate::platform::get_pids_of_process_with_args::<_, &str>(&app_exe_name, &[])
            .into_iter()
            .filter(|pid| pid.as_u32() != get_current_pid() && !other_apps.contains(&pid.as_u32()))
            .collect::<Vec<_>>();
    let main_window_sessions = main_window_pids
        .iter()
        .map(|pid| get_session_id_of_process(pid.as_u32()))
        .flatten()
        .collect::<Vec<_>>();
    let tray_pids = crate::platform::get_pids_of_process_with_args(&app_exe_name, &["--tray"])
        .into_iter()
        .filter(|pid| !other_apps.contains(&pid.as_u32()))
        .collect::<Vec<_>>();
    let tray_sessions = tray_pids
        .iter()
        .map(|pid| get_session_id_of_process(pid.as_u32()))
        .flatten()
        .collect::<Vec<_>>();
    let is_service_running = is_self_service_running();

    let mut version_major = "0";
    let mut version_minor = "0";
    let mut version_build = "0";
    // The numbers before a pre-release suffix (1.5.0 of 1.5.0-rc.4) go into DWORDs.
    let versions: Vec<&str> = crate::VERSION
        .split('-')
        .next()
        .unwrap_or_default()
        .split(".")
        .collect();
    if versions.len() > 0 {
        version_major = versions[0];
    }
    if versions.len() > 1 {
        version_minor = versions[1];
    }
    if versions.len() > 2 {
        version_build = versions[2];
    }
    let version = crate::VERSION.replace("-", ".");
    let size = get_directory_size_kb(&path);
    let build_date = crate::BUILD_DATE;
    // Use the icon in the previous installation directory if possible.
    let display_icon = get_custom_icon("", &exe).unwrap_or(exe.to_string());

    fn get_reg_cmd(
        subkey: &str,
        is_msi: Option<bool>,
        display_icon: &str,
        version: &str,
        build_date: &str,
        version_major: &str,
        version_minor: &str,
        version_build: &str,
        size: u64,
    ) -> String {
        let subkey = install_commands::quoted(subkey);
        let reg_display_icon = if is_msi.unwrap_or(false) {
            "".to_string()
        } else {
            format!(
                "reg add {} /f /v DisplayIcon /t REG_SZ /d \"{}\"",
                subkey, display_icon
            )
        };
        format!(
            "
{reg_display_icon}
reg add {subkey} /f /v DisplayVersion /t REG_SZ /d \"{version}\"
reg add {subkey} /f /v Version /t REG_SZ /d \"{version}\"
reg add {subkey} /f /v BuildDate /t REG_SZ /d \"{build_date}\"
reg add {subkey} /f /v VersionMajor /t REG_DWORD /d {version_major}
reg add {subkey} /f /v VersionMinor /t REG_DWORD /d {version_minor}
reg add {subkey} /f /v VersionBuild /t REG_DWORD /d {version_build}
reg add {subkey} /f /v EstimatedSize /t REG_DWORD /d {size}
        "
        )
    }

    let reg_cmd = {
        let reg_cmd_main = get_reg_cmd(
            &subkey,
            is_msi,
            &display_icon,
            &version,
            &build_date,
            &version_major,
            &version_minor,
            &version_build,
            size,
        );
        let reg_cmd_msi = if let Some(reg_msi_key) = &reg_msi_key {
            // This is best-effort: failure may leave a stale version in the Windows app list,
            // but should not interrupt the update.
            format!(
                "reg add {} /f /v DisplayVersion /t REG_SZ /d \"{version}\"",
                install_commands::quoted(reg_msi_key)
            )
        } else {
            "".to_owned()
        };
        format!("{}{}", reg_cmd_main, reg_cmd_msi)
    };
    // The one key every install keeps its version in (#1018), written once
    // the program was replaced
    let write_version =
        install_commands::write_version_if_replaced(
            &crate::get_app_name(),
            &reported_version(),
            &src_exe,
            &exe,
            &compare_program_files_cmd(&src_exe, &path)?,
            is_service_running,
        );

    let firewall_choice = match saved_firewall_rules(&app_name) {
        Ok(saved) => install_commands::save_missing_firewall_choice(&app_name, saved),
        Err(e) => {
            log::warn!("{e}");
            String::new()
        }
    };

    // An install of a Companion build from before neodeskapp/neodesk#805
    // (`--silent-install` of an embedded build) has no install-time file:
    // the update adds the one Install in its window writes, before the
    // service starts again and reads it
    let install_file = crate::onboard::update_install_file(
        is_msi.unwrap_or(true),
        std::path::Path::new(&path)
            .join(crate::onboard::install_file::FILE_NAME)
            .exists(),
    );
    let InstallCommands { script: install_file_cmd, mut files } = match &install_file {
        Some(file) => {
            log::info!("The update adds the Companion's install-time file to {path}");
            install_folder_file_commands(
                &[(crate::onboard::install_file::FILE_NAME, file.render())],
                &path,
            )?
        }
        None => String::new().into(),
    };

    let filter = kill_filter(&[path.as_str()], false);
    let restore_service_cmd = if is_service_running {
        service_step(
            install_commands::ServiceStep::Start,
            &exe,
            // This update's program, unless the copy failed
            true,
            install_commands::start_service_or_fail(&app_name),
        )
    } else {
        "".to_owned()
    };

    // No need to check the install option here, `is_rd_printer_installed` rarely fails.
    let is_printer_installed = remote_printer::is_rd_printer_installed(&app_name).unwrap_or(false);
    // Do nothing if the printer is not installed or failed to query if the printer is installed.
    let (uninstall_printer_cmd, install_printer_cmd) = if is_printer_installed {
        (
            format!("\"{}\" --uninstall-remote-printer", &src_exe),
            format!("\"{}\" --install-remote-printer", &src_exe),
        )
    } else {
        ("".to_owned(), "".to_owned())
    };
    let uninstall_printer_cmd =
        format!("{uninstall_printer_cmd}\n{}", install_commands::remove_printer_files(&path));

    // We do not try to remove all files in the old version.
    // Because I don't know whether additional files will be installed here after installation, such as drivers.
    // Just copy files to the installation directory works fine.
    //if exist \"{path}\" rd /s /q \"{path}\"
    // md \"{path}\"
    //
    // We need `taskkill` because:
    // 1. There may be some other processes like `rustdesk --connect` are running.
    // 2. Sometimes, the main window and the tray icon are showing
    // while I cannot find them by `tasklist` or the methods above.
    // There's should be 4 processes running: service, server, tray and main window.
    // But only 2 processes are shown in the tasklist.
    let stop_service = install_commands::stop_service(&app_name);
    let kill_processes = install_commands::kill_processes(&crate::get_exe_name(), &filter);
    let copy_exe = copy_exe_cmd(&src_exe, &exe, &path)?;
    let rename_exe = rename_exe_cmd(&src_exe, &path)?;
    let remove_meta_toml = remove_meta_toml_cmd(is_msi.unwrap_or(true), &path);
    // An MSI install has the font from its own package.
    let marker_font = if is_msi.unwrap_or(true) {
        String::new()
    } else {
        let (commands, file) = add_marker_font_commands()?;
        files.push(file);
        commands
    };
    let mark_exe_install = if app_entry::is_complete_exe_install(&app_name) {
        install_commands::mark_exe_install(&app_name.to_lowercase())
    } else {
        String::new()
    };
    let cmds = install_commands::update_script(&install_commands::UpdateSteps {
        stop_service: &stop_service,
        kill_processes: &kill_processes,
        reg_cmd: &reg_cmd,
        copy_exe: &copy_exe,
        rename_exe: &rename_exe,
        write_version: &write_version,
        firewall_choice: &firewall_choice,
        install_file: &install_file_cmd,
        remove_meta_toml: &remove_meta_toml,
        marker_font: &marker_font,
        restore_service: &restore_service_cmd,
        mark_exe_install: &mark_exe_install,
        uninstall_printer: &uninstall_printer_cmd,
        install_printer: &install_printer_cmd,
        sleep: if debug { "timeout 300" } else { "" },
    });

    let updated_well = Arc::new(AtomicBool::new(false));
    let left_to_caller = updated_well.clone();
    let _restore_session_guard = crate::common::SimpleCallOnReturn {
        b: true,
        f: Box::new(move || {
            let is_root = is_root();
            if tray_sessions.is_empty() {
                log::info!("No tray process found.");
            } else {
                log::info!(
                    "Try to restore the tray process..., sessions: {:?}",
                    &tray_sessions
                );
                // When not running as root, only spawn once since run_exe_direct
                // doesn't target specific sessions.
                let mut spawned_non_root_tray = false;
                for s in tray_sessions.clone().into_iter() {
                    if s != 0 {
                        // We need to check if is_root here because if `update_me()` is called from
                        // the main window running with administrator permission,
                        // `run_exe_in_session()` will fail with error 1314 ("A required privilege is
                        // not held by the client").
                        //
                        // This issue primarily affects the MSI-installed version running in Administrator
                        // session during testing, but we check permissions here to be safe.
                        if is_root {
                            allow_err!(run_exe_in_session(&exe, vec!["--tray"], s, true));
                        } else if !spawned_non_root_tray {
                            // Only spawn once for non-root since run_exe_direct doesn't take session parameter
                            allow_err!(run_exe_direct(&exe, vec!["--tray"], false));
                            spawned_non_root_tray = true;
                        }
                    }
                }
            }
            if main_window_sessions.is_empty() {
                log::info!("No main window process found.");
            } else if opens_after && left_to_caller.load(Ordering::SeqCst) {
                log::info!("The main window opens after the update.");
            } else {
                log::info!("Try to restore the main window process...");
                std::thread::sleep(std::time::Duration::from_millis(2000));
                // When not running as root, only spawn once since run_exe_direct
                // doesn't target specific sessions.
                let mut spawned_non_root_main = false;
                for s in main_window_sessions.clone().into_iter() {
                    if s != 0 {
                        if is_root {
                            allow_err!(run_exe_in_session(&exe, vec![], s, true));
                        } else if !spawned_non_root_main {
                            // Only spawn once for non-root since run_exe_direct doesn't take session parameter
                            allow_err!(run_exe_direct(&exe, vec![], false));
                            spawned_non_root_main = true;
                        }
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }),
    };

    // Only now, with the guard that starts them again: a step that fails
    // before leaves the windows and the tray open
    kill_process_by_pids(&app_exe_name, main_window_pids)?;
    kill_process_by_pids(&app_exe_name, tray_pids)?;

    let updated = installer_handoff::run_cmds_within(
        InstallCommands { script: cmds, files },
        debug,
        "update",
        (!debug).then_some(ELEVATED_UPDATE_LIMIT),
    );
    if let Err(err) = updated {
        // The script starts it again itself, unless it was stopped or hangs
        if is_service_running && !is_self_service_running() {
            match start_own_service() {
                Ok(()) => log::warn!("The update failed, the service runs again"),
                Err(err) => log::error!("The update failed and the service doesn't start: {err}"),
            }
        }
        return Err(err);
    }
    log_unwritten_version();

    updated_well.store(true, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(2000));
    log::info!("Update completed.");

    Ok(())
}

fn normalize_msi_product_code(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"');
    let value = value.strip_prefix('{')?.strip_suffix('}')?;
    let product_code = uuid::Uuid::parse_str(value).ok()?;
    Some(format!("{{{}}}", product_code.hyphenated()).to_uppercase())
}

fn build_msi_uninstall_command(product_code: &str) -> String {
    format!(
        "set \"RUSTDESK_MSI_EXIT_CODE=\"\n\
MsiExec.exe /X {product_code} /norestart REBOOT=ReallySuppress\n\
set \"RUSTDESK_MSI_EXIT_CODE=%ERRORLEVEL%\"\n\
if \"%RUSTDESK_MSI_EXIT_CODE%\"==\"{MSI_EXIT_SUCCESS_REBOOT_REQUIRED}\" echo MSI uninstall succeeded with a reboot recommendation; continuing without reboot.\n\
if \"%RUSTDESK_MSI_EXIT_CODE%\"==\"{MSI_EXIT_SUCCESS_REBOOT_INITIATED}\" echo MSI uninstall succeeded with a reboot request; continuing without forcing reboot.\n\
if not \"%RUSTDESK_MSI_EXIT_CODE%\"==\"0\" if not \"%RUSTDESK_MSI_EXIT_CODE%\"==\"{MSI_EXIT_SUCCESS_REBOOT_REQUIRED}\" if not \"%RUSTDESK_MSI_EXIT_CODE%\"==\"{MSI_EXIT_SUCCESS_REBOOT_INITIATED}\" exit /b %RUSTDESK_MSI_EXIT_CODE%\n\
ver > nul"
    )
}

fn get_reg_string_of(subkey: &str, name: &str) -> ResultType<Option<String>> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let path = subkey.strip_prefix(HKLM_PREFIX).unwrap_or(subkey);
    let key = match hklm.open_subkey(path) {
        Ok(key) => key,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => bail!("Failed to open registry key {subkey}: {err}"),
    };
    match key.get_value::<String, _>(name) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => bail!("Failed to read {name} from registry key {subkey}: {err}"),
    }
}

fn get_windows_installer_state(subkey: &str) -> ResultType<Option<bool>> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let path = subkey.strip_prefix(HKLM_PREFIX).unwrap_or(subkey);
    let key = match hklm.open_subkey(path) {
        Ok(key) => key,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => bail!("Failed to open registry key {subkey}: {err}"),
    };
    match key.get_value::<u32, _>(REG_NAME_WINDOWS_INSTALLER) {
        Ok(value) => Ok(Some(value == MSI_WINDOWS_INSTALLER_VALUE)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => bail!("Failed to read {REG_NAME_WINDOWS_INSTALLER} from {subkey}: {err}"),
    }
}

fn parse_msi_product_code_from_uninstall_string(
    uninstall_string: &str,
    subkey: &str,
) -> ResultType<Option<String>> {
    if !uninstall_string
        .to_ascii_lowercase()
        .contains("msiexec.exe")
    {
        return Ok(None);
    }
    let start = uninstall_string
        .rfind('{')
        .ok_or_else(|| anyhow!("MSI uninstall string has no product code in {subkey}"))?;
    let end = uninstall_string
        .rfind('}')
        .ok_or_else(|| anyhow!("MSI uninstall string has no product code in {subkey}"))?;
    if start >= end {
        bail!("Invalid MSI uninstall string in {subkey}");
    }
    let product_code = uninstall_string
        .get(start..=end)
        .and_then(normalize_msi_product_code)
        .ok_or_else(|| anyhow!("Invalid MSI uninstall string in {subkey}"))?;
    Ok(Some(product_code))
}

fn get_msi_product_code(subkey: &str, installer_state: Option<bool>) -> ResultType<Option<String>> {
    if installer_state == Some(false) {
        return Ok(None);
    }
    let product_code = get_reg_string_of(subkey, REG_NAME_MSI_PRODUCT_CODE)?;
    if let Some(product_code) = product_code.filter(|value| !value.is_empty()) {
        return normalize_msi_product_code(&product_code)
            .map(Some)
            .ok_or_else(|| anyhow!("Invalid MSI product code in {subkey}"));
    }

    let uninstall_string =
        get_reg_string_of(subkey, REG_NAME_UNINSTALL_STRING)?.unwrap_or_default();
    match parse_msi_product_code_from_uninstall_string(&uninstall_string, subkey)? {
        Some(product_code) => Ok(Some(product_code)),
        None if installer_state == Some(true) => {
            msi_registry::find_product_code(&crate::get_app_name())
        }
        None => Ok(None),
    }
}

fn is_msi_uninstall_entry_in_view(subkey: &str, wow: bool, app_name: &str) -> ResultType<bool> {
    let flags = KEY_READ
        | if wow {
            KEY_WOW64_32KEY
        } else {
            KEY_WOW64_64KEY
        };
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let path = subkey.strip_prefix(HKLM_PREFIX).unwrap_or(subkey);
    let key = match hklm.open_subkey_with_flags(path, flags) {
        Ok(key) => key,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(anyhow!("Failed to open registry key {subkey}: {err}")),
    };
    msi_registry::is_matching_entry(&key, app_name, subkey)
}

fn get_msi_uninstall_subkey(product_code: &str) -> ResultType<String> {
    let app_name = crate::get_app_name();
    let subkey = get_subkey(product_code, false);
    if is_msi_uninstall_entry_in_view(&subkey, false, &app_name)? {
        return Ok(subkey);
    }
    if is_msi_uninstall_entry_in_view(&subkey, true, &app_name)? {
        return Ok(get_subkey(product_code, true));
    }
    bail!("Matching native MSI uninstall entry {product_code} was not found")
}

fn get_reg_msi_key(subkey: &str, is_msi: Option<bool>) -> ResultType<Option<String>> {
    // Only proceed if it's a custom client and MSI is installed.
    // `is_msi.unwrap_or(true)` is intentional: subsequent code validates the registry,
    // hence no early return is required upon MSI detection failure.
    if !(crate::common::is_custom_client() && is_msi.unwrap_or(true)) {
        return Ok(None);
    }

    let Some(product_code) = get_msi_product_code(subkey, is_msi)? else {
        if is_msi == Some(true) {
            bail!("MSI product code was not found in {subkey}");
        }
        return Ok(None);
    };
    Ok(Some(get_msi_uninstall_subkey(&product_code)?))
}

// Double confirm the process name
fn kill_process_by_pids(name: &str, pids: Vec<Pid>) -> ResultType<()> {
    let name = name.to_lowercase();
    let s = System::new_all();
    // No need to check all names of `pids` first, and kill them then.
    // It's rare case that they're not matched.
    for pid in pids {
        if let Some(process) = s.process(pid) {
            if process.name().to_lowercase() != name {
                bail!("Failed to kill the process, the names are mismatched.");
            }
            if !process.kill() {
                bail!("Failed to kill the process");
            }
        } else {
            log::info!("Process {pid} has ended already");
        }
    }
    Ok(())
}

pub fn handle_custom_client_staging_dir_before_update(
    custom_client_staging_dir: &PathBuf,
) -> ResultType<()> {
    let Some(current_exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
    else {
        bail!("Failed to get current exe directory");
    };

    // Clean up existing staging directory
    if custom_client_staging_dir.exists() {
        log::debug!(
            "Removing existing custom client staging directory: {:?}",
            custom_client_staging_dir
        );
        if let Err(e) = remove_custom_client_staging_dir(custom_client_staging_dir) {
            bail!(
                "Failed to remove existing custom client staging directory {:?}: {}",
                custom_client_staging_dir,
                e
            );
        }
    }

    let src_path = current_exe_dir.join("custom.txt");
    if src_path.exists() {
        // Verify that custom.txt is not a symlink before copying
        let metadata = match std::fs::symlink_metadata(&src_path) {
            Ok(m) => m,
            Err(e) => {
                bail!(
                    "Failed to read metadata for custom.txt at {:?}: {}",
                    src_path,
                    e
                );
            }
        };

        if metadata.is_symlink() {
            allow_err!(remove_custom_client_staging_dir(&custom_client_staging_dir));
            bail!(
                "custom.txt at {:?} is a symlink, refusing to stage for security reasons.",
                src_path
            );
        }

        if metadata.is_file() {
            if !custom_client_staging_dir.exists() {
                if let Err(e) = std::fs::create_dir_all(custom_client_staging_dir) {
                    bail!("Failed to create parent directory {:?} when staging custom client files: {}", custom_client_staging_dir, e);
                }
            }
            let dst_path = custom_client_staging_dir.join("custom.txt");
            if let Err(e) = std::fs::copy(&src_path, &dst_path) {
                allow_err!(remove_custom_client_staging_dir(&custom_client_staging_dir));
                bail!(
                    "Failed to copy custom txt from {:?} to {:?}: {}",
                    src_path,
                    dst_path,
                    e
                );
            }
        } else {
            log::warn!(
                "custom.txt at {:?} is not a regular file, skipping.",
                src_path
            );
        }
    } else {
        log::info!("No custom txt found to stage for update.");
    }

    Ok(())
}

// The MSI starts no tray: it would run with the installer's token. The
// service the update starts again brings up the tray in the signed-in
// person's session as that person (bring_back_tray, L528, L540).
pub fn update_me_msi(msi: &str, expected_sha256: &str, quiet: bool) -> ResultType<()> {
    verified_update::install_verified_msi(msi, expected_sha256, quiet)
}

/// Whether this version's service takes the person's settings over at its
/// start. NeoDesk Headless has its own installer.
const SERVICE_IMPORTS: bool = cfg!(feature = "flutter");

/// The file that has it do so, for the program's folder: its name and text.
fn import_file() -> Option<(&'static str, String)> {
    if !SERVICE_IMPORTS || config::is_outgoing_only() {
        return None;
    }
    let config = Config::file();
    // The service runs as LocalSystem and can't read a profile kept on a
    // network share or a mapped drive: those belong to the signed-in
    // person's session. This still runs as that person, so copy the settings
    // where the service reads them and point it there. A local profile the
    // service reads itself stays as it is.
    let config = if is_remote_path(&config) {
        match installer_handoff::directory::stage_settings_for_service(&config) {
            Ok(copy) => {
                let path = copy.config().to_path_buf();
                // The copy outlives this process so the service imports it at
                // its start; a later clean-up removes it.
                std::mem::forget(copy);
                path
            }
            Err(err) => {
                log::error!(
                    "The settings on {} were not copied for the service: {err:#}",
                    config.display()
                );
                config
            }
        }
    } else {
        config
    };
    let text = install_commands::import_file_text(config.to_str()?, is_administrators_account());
    Some((install_commands::IMPORT_FILE_NAME, text))
}

/// Whether a profile path lives on a network share or a mapped network
/// drive, which the LocalSystem service can't read. Those belong to the
/// signed-in person's session, so the installer copies the settings itself
/// while it still runs as that person (import_file).
fn is_remote_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let bare = text.strip_prefix(r"\\?\").unwrap_or(&text);
    // A UNC path (\\server\share\...), also the \\?\UNC\server\... form.
    if bare.starts_with(r"\\") || bare.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("unc\\")) {
        return true;
    }
    // A mapped network drive: the type of its root is DRIVE_REMOTE. The
    // windows crate doesn't export the DRIVE_* names; 4 is DRIVE_REMOTE
    // (winbase.h).
    const DRIVE_REMOTE: u32 = 4;
    let bytes = bare.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        let root = wide_string(&format!("{}:\\", bytes[0] as char));
        return unsafe {
            windows::Win32::Storage::FileSystem::GetDriveTypeW(windows::core::PCWSTR(root.as_ptr()))
        } == DRIVE_REMOTE;
    }
    false
}

fn get_import_config(exe: &str) -> String {
    if config::is_outgoing_only() {
        return "".to_string();
    }
    let config_path = Config::file();
    install_commands::import_config_service(
        &crate::get_app_name(),
        exe,
        config_path.to_str().unwrap_or(""),
        is_administrators_account(),
    )
}

/// Whether the account this process runs as is an administrator's, also
/// while it runs without those rights.
fn is_administrators_account() -> bool {
    use hbb_common::platform::windows::RAIIHandle;
    unsafe {
        let mut token: HANDLE = mem::zeroed();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == FALSE {
            return false;
        }
        let _token = RAIIHandle(token);
        is_user_token_admin(token).unwrap_or(false)
    }
}

/// `knows_command`: see [`service_step`].
fn get_create_service(exe: &str, knows_command: bool) -> String {
    if config::is_outgoing_only() {
        return "".to_string();
    }
    // stop-service is a pause the running service obeys, so an install or
    // an update while paused keeps the service and its tray.
    service_step(
        install_commands::ServiceStep::Create,
        exe,
        knows_command,
        install_commands::create_service(&crate::get_app_name(), exe),
    )
}

/// [`install_commands::service_step`] when the program at `exe`
/// `knows_command`, as this version's does once the script put it there.
/// NeoDesk Headless has its own installer and no such command.
fn service_step(
    step: install_commands::ServiceStep,
    exe: &str,
    knows_command: bool,
    script: String,
) -> String {
    if knows_command && cfg!(feature = "flutter") && install_commands::safe_in_script(exe) {
        install_commands::service_step(step, &crate::get_app_name(), exe, &script)
    } else {
        if cfg!(feature = "flutter") {
            log::info!("{step:?} of the service runs in the script: {exe} is another version");
        }
        script
    }
}

/// Whether this process runs the installed program at `exe`, so it is this
/// version's.
fn runs_as_installed(exe: &str) -> bool {
    std::env::current_exe().is_ok_and(|own| {
        own.to_str().is_some_and(|own| own.eq_ignore_ascii_case(exe))
    })
}

fn run_after_run_cmds(silent: bool) {
    let (_, _, _, exe) = get_install_info();
    if !silent {
        log::debug!("Spawn new window");
        let exe = format!("{exe}");
        let mut args = vec!["/c", "timeout", "/t", "2", "&", exe.as_str()];
        // A setup file that carries an invite hands it to the installed client.
        let invite = invite_arguments();
        args.extend(invite.iter().map(String::as_str));
        allow_err!(std::process::Command::new("cmd")
            .args(&args)
            // The setup file's name and quick-support flag are not the installed client's
            .env_remove(PORTABLE_APPNAME_RUNTIME_ENV_KEY)
            .env_remove(crate::onboard::QUICK_SUPPORT_ENV)
            .creation_flags(winapi::um::winbase::CREATE_NO_WINDOW)
            .spawn());
    }
    // This process runs elevated: the running service starts the tray in
    // the person's session as the person (L528, L540). Only without one
    // (the service was just removed) the tray comes from here. A paused
    // client keeps its tray: it says Paused and offers Accept connections.
    if !is_self_service_running() {
        // As the person also when LocalSystem installs, as an update does
        allow_err!(run_exe_in_cur_session(&exe, vec!["--tray"], false));
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

#[inline]
pub fn try_remove_temp_update_files() {
    let temp_dir = std::env::temp_dir();
    let Ok(entries) = std::fs::read_dir(&temp_dir) else {
        log::debug!("Failed to read temp directory: {:?}", temp_dir);
        return;
    };

    let one_hour = std::time::Duration::from_secs(60 * 60);
    for entry in entries {
        if let Ok(entry) = entry {
            let path = entry.path();
            if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
                // Match downloaded installers, verified copies, and abandoned handoff scripts.
                if super::is_own_temp_update_file(file_name) {
                    // Skip files modified within the last hour to avoid deleting files being downloaded
                    if let Ok(metadata) = std::fs::metadata(&path) {
                        if let Ok(modified) = metadata.modified() {
                            if let Ok(elapsed) = modified.elapsed() {
                                if elapsed < one_hour {
                                    continue;
                                }
                            }
                        }
                    }
                    if let Err(e) = std::fs::remove_file(&path) {
                        log::debug!("Failed to remove temp update file {:?}: {}", path, e);
                    } else {
                        log::info!("Removed temp update file: {:?}", path);
                    }
                }
            }
        }
    }
}

#[inline]
pub fn try_kill_broker() {
    allow_err!(std::process::Command::new("cmd")
        .arg("/c")
        .arg(&format!(
            "taskkill /F /IM {}",
            WIN_TOPMOST_INJECTED_PROCESS_EXE
        ))
        .creation_flags(winapi::um::winbase::CREATE_NO_WINDOW)
        .spawn());
}

/// Whether [`message_box`] puts its text on the clipboard: when the caller
/// asks for it, and always without a dialog (NO_DIALOG=Y), where the
/// clipboard is the only place the text is kept.
fn message_box_copies(copy_to_clipboard: bool, nodialog: bool) -> bool {
    copy_to_clipboard || nodialog
}

/// The text a message box shows: the text, and with `copied` the line that
/// says it is on the clipboard too.
fn message_box_text(text: &str, copied: bool, copied_line: &str) -> String {
    if copied {
        format!("{text}\n\n{copied_line}")
    } else {
        text.to_owned()
    }
}

/// Shows `text` in a message box. With `copy_to_clipboard` the text also
/// goes on the clipboard, and the box says so.
pub fn message_box(text: &str, copy_to_clipboard: bool) {
    let mut text = text.to_owned();
    let nodialog = std::env::var("NO_DIALOG").unwrap_or_default() == "Y";
    if message_box_copies(copy_to_clipboard, nodialog) {
        use arboard::Clipboard as ClipboardContext;
        match ClipboardContext::new() {
            Ok(mut ctx) => {
                ctx.set_text(&text).ok();
                if !nodialog {
                    text = message_box_text(
                        &text,
                        true,
                        &crate::lang::translate("nd-msgbox-copied".to_owned()),
                    );
                }
            }
            _ => {}
        }
    }
    if nodialog {
        if std::env::var("PRINT_OUT").unwrap_or_default() == "Y" {
            println!("{text}");
        }
        if let Ok(x) = std::env::var("WRITE_TO_FILE") {
            if !x.is_empty() {
                allow_err!(std::fs::write(x, text));
            }
        }
        return;
    }
    let text = text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<u16>>();
    let caption = crate::own_name::output_box_caption()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect::<Vec<u16>>();
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK) };
}

/// Asks the administrator whether the server at `hosts` may use the service's
/// full rights. No is the default answer. `confirmed`: the server proved that
/// it has the key. `leaves`: the server the computer is on until then.
pub fn ask_to_allow_server(hosts: &str, key: &str, confirmed: bool, leaves: Option<&str>) -> bool {
    let translate = |name: &str| crate::lang::translate(name.to_owned());
    let mut text = translate("nd-server-rights-ask").replacen("{}", hosts, 1);
    if let Some(server) = leaves {
        text = format!("{text}\n\n{}", translate("nd-join-link-now").replacen("{}", server, 1));
    }
    text = format!("{text}\n\n{}: {key}", translate("nd-set-key"));
    if !confirmed {
        text = format!("{text}\n\n{}", translate("nd-server-rights-unsure"));
    }
    let text = wide_string(&text);
    let caption = wide_string(&crate::own_name::output_box_caption());
    let icon = if confirmed { MB_ICONQUESTION } else { MB_ICONWARNING };
    // In front also when an install script starts it, which has no window
    let kind = MB_YESNO | icon | MB_DEFBUTTON2 | MB_SETFOREGROUND | MB_TOPMOST;
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), kind) == IDYES }
}

/// The Allow button of the Server page: `--allow-server --ask` as an
/// administrator.
pub fn allow_server_as_admin() -> ResultType<bool> {
    let exe = std::env::current_exe()?;
    let arguments = format!("--allow-server --ask {}", crate::core_main::FROM_SERVER_PAGE);
    Ok(installer_shell::run_elevated_and_wait(&exe, &arguments, true)? == 0)
}

pub fn alloc_console() {
    unsafe {
        alloc_console_and_redirect();
    }
}

fn get_license() -> Option<CustomServer> {
    let mut lic: CustomServer = Default::default();
    if let Ok(tmp) = get_license_from_exe_name() {
        lic = tmp;
    } else {
        // for back compatibility from migrating from <= 1.2.1 to 1.2.2
        lic.key = get_reg("Key");
        lic.host = get_reg("Host");
        lic.api = get_reg("Api");
    }
    if lic.key.is_empty() || lic.host.is_empty() {
        return None;
    }
    Some(lic)
}

pub struct WallPaperRemover {
    old_path: String,
}

impl WallPaperRemover {
    pub fn new() -> ResultType<Self> {
        let start = std::time::Instant::now();
        if !Self::need_remove() {
            bail!("already solid color");
        }
        let old_path = match Self::get_recent_wallpaper() {
            Ok(old_path) => old_path,
            Err(e) => {
                log::info!("Failed to get recent wallpaper: {:?}, use fallback", e);
                wallpaper::get().map_err(|e| anyhow!(e.to_string()))?
            }
        };
        Self::set_wallpaper(None)?;
        log::info!(
            "created wallpaper remover,  old_path: {:?},  elapsed: {:?}",
            old_path,
            start.elapsed(),
        );
        Ok(Self { old_path })
    }

    pub fn support() -> bool {
        wallpaper::get().is_ok() || !Self::get_recent_wallpaper().unwrap_or_default().is_empty()
    }

    fn get_recent_wallpaper() -> ResultType<String> {
        // SystemParametersInfoW may return %appdata%\Microsoft\Windows\Themes\TranscodedWallpaper, not real path and may not real cache
        // https://www.makeuseof.com/find-desktop-wallpapers-file-location-windows-11/
        // https://superuser.com/questions/1218413/write-to-current-users-registry-through-a-different-admin-account
        let (hkcu, sid) = if is_root() {
            let sid = get_current_process_session_id().ok_or(anyhow!("failed to get sid"))?;
            (RegKey::predef(HKEY_USERS), format!("{}\\", sid))
        } else {
            (RegKey::predef(HKEY_CURRENT_USER), "".to_string())
        };
        let explorer_key = hkcu.open_subkey_with_flags(
            &format!(
                "{}Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Wallpapers",
                sid
            ),
            KEY_READ,
        )?;
        Ok(explorer_key.get_value("BackgroundHistoryPath0")?)
    }

    fn need_remove() -> bool {
        if let Ok(wallpaper) = wallpaper::get() {
            return !wallpaper.is_empty();
        }
        false
    }

    fn set_wallpaper(path: Option<String>) -> ResultType<()> {
        wallpaper::set_from_path(&path.unwrap_or_default()).map_err(|e| anyhow!(e.to_string()))
    }
}

impl Drop for WallPaperRemover {
    fn drop(&mut self) {
        // If the old background is a slideshow, it will be converted into an image. AnyDesk does the same.
        allow_err!(Self::set_wallpaper(Some(self.old_path.clone())));
    }
}

fn get_uninstall_amyuni_idd() -> String {
    match std::env::current_exe() {
        Ok(path) => format!("\"{}\" --uninstall-amyuni-idd", path.to_str().unwrap_or("")),
        Err(e) => {
            log::warn!("Failed to get current exe path, cannot get command of uninstalling idd, Zzerror: {:?}", e);
            "".to_string()
        }
    }
}

#[inline]
pub fn is_self_service_running() -> bool {
    is_service_running(&crate::get_app_name())
}

/// Whether the service is set up, running or not. True when Windows doesn't
/// say: then the caller acts as if there is one.
fn service_exists(name: &str) -> bool {
    use windows_service::{
        service::ServiceAccess,
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    let service = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(name, ServiceAccess::QUERY_STATUS));
    match service {
        Err(windows_service::Error::Winapi(err)) => {
            err.raw_os_error() != Some(winapi::shared::winerror::ERROR_SERVICE_DOES_NOT_EXIST as i32)
        }
        _ => true,
    }
}

pub fn is_service_running(service_name: &str) -> bool {
    unsafe {
        let service_name = wide_string(service_name);
        is_service_running_w(service_name.as_ptr() as _)
    }
}

pub fn is_x64() -> bool {
    const PROCESSOR_ARCHITECTURE_AMD64: u16 = 9;

    let mut sys_info = SYSTEM_INFO::default();
    unsafe {
        GetNativeSystemInfo(&mut sys_info as _);
    }
    unsafe { sys_info.u.s().wProcessorArchitecture == PROCESSOR_ARCHITECTURE_AMD64 }
}

pub fn try_kill_rustdesk_main_window_process() -> ResultType<()> {
    // Kill rustdesk.exe without extra arg, should only be called by --server
    // We can find the exact process which occupies the ipc, see more from https://github.com/winsiderss/systeminformer
    let app_name = crate::get_exe_name();
    log::info!("try kill main window process");
    let mut sys = System::new();
    sys.refresh_processes();
    let my_uid = sys
        .process((std::process::id() as usize).into())
        .map(|x| x.user_id())
        .unwrap_or_default();
    let my_pid = std::process::id();
    if app_name.is_empty() {
        bail!("app name is empty");
    }
    for (_, p) in sys.processes().iter() {
        let p_name = p.name().to_lowercase();
        // name equal
        if !(p_name == app_name || p_name == app_name.clone() + ".exe") {
            continue;
        }
        // arg more than 1
        if p.cmd().len() < 1 {
            continue;
        }
        // first arg contain app name
        if !p.cmd()[0].to_lowercase().contains(&p_name) {
            continue;
        }
        // only one arg or the second arg is empty uni link
        let is_empty_uni = p.cmd().len() == 2 && crate::common::is_empty_uni_link(&p.cmd()[1]);
        if !(p.cmd().len() == 1 || is_empty_uni) {
            continue;
        }
        // skip self
        if p.pid().as_u32() == my_pid {
            continue;
        }
        // because we call it with --server, so we can check user_id, remove this if call it with user process
        if p.user_id() == my_uid {
            log::info!("user id equal, continue");
            continue;
        }
        log::info!("try kill process: {:?}, pid = {:?}", p.cmd(), p.pid());
        nt_terminate_process(p.pid().as_u32())?;
        log::info!("kill process success: {:?}, pid = {:?}", p.cmd(), p.pid());
        return Ok(());
    }
    bail!("failed to find rustdesk main window process");
}

fn nt_terminate_process(process_id: DWORD) -> ResultType<()> {
    type NtTerminateProcess = unsafe extern "system" fn(HANDLE, DWORD) -> DWORD;
    unsafe {
        let h_module = LoadLibraryExA(
            CString::new("ntdll.dll")?.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if !h_module.is_null() {
            let f_nt_terminate_process: NtTerminateProcess = std::mem::transmute(GetProcAddress(
                h_module,
                CString::new("NtTerminateProcess")?.as_ptr(),
            ));
            let h_token = OpenProcess(PROCESS_ALL_ACCESS, 0, process_id);
            if !h_token.is_null() {
                if f_nt_terminate_process(h_token, 1) == 0 {
                    log::info!("terminate process {} success", process_id);
                    CloseHandle(h_token);
                    return Ok(());
                } else {
                    CloseHandle(h_token);
                    bail!("NtTerminateProcess {} failed", process_id);
                }
            } else {
                bail!("OpenProcess {} failed", process_id);
            }
        } else {
            bail!("Failed to load ntdll.dll");
        }
    }
}

pub fn try_set_window_foreground(window: HWND) {
    let env_key = SET_FOREGROUND_WINDOW;
    if let Ok(value) = std::env::var(env_key) {
        if value == "1" {
            unsafe {
                SetForegroundWindow(window);
            }
            std::env::remove_var(env_key);
        }
    }
}

pub mod reg_display_settings {
    use crate::privacy_mode::reg_recovery_target::{
        connectivity_subkey, REG_CONNECTIVITY_PATH, REG_GRAPHICS_DRIVERS_PATH,
    };
    use hbb_common::{anyhow::anyhow, ResultType};
    use serde_derive::{Deserialize, Serialize};
    use std::collections::HashMap;
    use winreg::{enums::*, RegValue};

    #[derive(Serialize, Deserialize, Debug)]
    pub struct RegRecovery {
        path: String,
        key: String,
        old: (Vec<u8>, isize),
        new: (Vec<u8>, isize),
    }

    pub fn read_reg_connectivity() -> ResultType<HashMap<String, HashMap<String, RegValue>>> {
        let hklm = winreg::RegKey::predef(HKEY_LOCAL_MACHINE);
        let reg_connectivity = hklm.open_subkey_with_flags(
            format!("{}\\{}", REG_GRAPHICS_DRIVERS_PATH, REG_CONNECTIVITY_PATH),
            KEY_READ,
        )?;

        let mut map_connectivity = HashMap::new();
        for key in reg_connectivity.enum_keys() {
            let key = key?;
            let mut map_item = HashMap::new();
            let reg_item = reg_connectivity.open_subkey_with_flags(&key, KEY_READ)?;
            for value in reg_item.enum_values() {
                let (name, value) = value?;
                map_item.insert(name, value);
            }
            map_connectivity.insert(key, map_item);
        }
        Ok(map_connectivity)
    }

    pub fn diff_recent_connectivity(
        map1: HashMap<String, HashMap<String, RegValue>>,
        map2: HashMap<String, HashMap<String, RegValue>>,
    ) -> Option<RegRecovery> {
        for (subkey, map_item2) in map2 {
            if let Some(map_item1) = map1.get(&subkey) {
                let key = crate::privacy_mode::reg_recovery_target::RECENT;
                if let Some(value1) = map_item1.get(key) {
                    if let Some(value2) = map_item2.get(key) {
                        if value1 != value2 {
                            return Some(RegRecovery {
                                path: format!(
                                    "{}\\{}\\{}",
                                    REG_GRAPHICS_DRIVERS_PATH, REG_CONNECTIVITY_PATH, subkey
                                ),
                                key: key.to_owned(),
                                old: (value1.bytes.clone(), value1.vtype.clone() as isize),
                                new: (value2.bytes.clone(), value2.vtype.clone() as isize),
                            });
                        }
                    }
                }
            }
        }
        None
    }

    pub fn restore_reg_connectivity(reg_recovery: RegRecovery, force: bool) -> ResultType<()> {
        // The record comes from the options: only a monitor set's display
        // connectivity, checked before anything beneath HKLM is opened
        connectivity_subkey(&reg_recovery.path, &reg_recovery.key).map_err(|why| anyhow!(why))?;
        let hklm = winreg::RegKey::predef(HKEY_LOCAL_MACHINE);
        let reg_item = hklm.open_subkey_with_flags(&reg_recovery.path, KEY_READ | KEY_WRITE)?;
        if !force {
            let cur_reg_value = reg_item.get_raw_value(&reg_recovery.key)?;
            let new_reg_value = RegValue {
                bytes: reg_recovery.new.0,
                vtype: isize_to_reg_type(reg_recovery.new.1),
            };
            // Compare if the current value is the same as the new value.
            // If they are not the same, the registry value has been changed by other processes.
            // So we do not restore the registry value.
            if cur_reg_value != new_reg_value {
                return Ok(());
            }
        }
        let reg_value = RegValue {
            bytes: reg_recovery.old.0,
            vtype: isize_to_reg_type(reg_recovery.old.1),
        };
        reg_item.set_raw_value(&reg_recovery.key, &reg_value)?;
        Ok(())
    }

    #[inline]
    fn isize_to_reg_type(i: isize) -> RegType {
        match i {
            0 => RegType::REG_NONE,
            1 => RegType::REG_SZ,
            2 => RegType::REG_EXPAND_SZ,
            3 => RegType::REG_BINARY,
            4 => RegType::REG_DWORD,
            5 => RegType::REG_DWORD_BIG_ENDIAN,
            6 => RegType::REG_LINK,
            7 => RegType::REG_MULTI_SZ,
            8 => RegType::REG_RESOURCE_LIST,
            9 => RegType::REG_FULL_RESOURCE_DESCRIPTOR,
            10 => RegType::REG_RESOURCE_REQUIREMENTS_LIST,
            11 => RegType::REG_QWORD,
            _ => RegType::REG_NONE,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The target is checked before anything beneath HKLM is opened, with
        /// and without force: a record naming another key or value fails at
        /// once, whatever that key holds.
        #[test]
        fn registry_recovery_refuses_targets_outside_display_settings() {
            for force in [false, true] {
                for (path, key) in [
                    (r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run", "Recent"),
                    (r"SYSTEM\CurrentControlSet\Services\NeoDesk Desktop", "ImagePath"),
                    (
                        r"SYSTEM\CurrentControlSet\Control\GraphicsDrivers\Connectivity\set",
                        "ImagePath",
                    ),
                ] {
                    let recovery = RegRecovery {
                        path: path.to_owned(),
                        key: key.to_owned(),
                        old: (vec![0x22; 4], RegType::REG_DWORD as isize),
                        new: (vec![0x11; 4], RegType::REG_DWORD as isize),
                    };
                    let error = restore_reg_connectivity(recovery, force).unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        "Invalid display connectivity recovery target",
                        "{path} {key} force={force}"
                    );
                }
            }
        }
    }
}

pub fn get_printer_names() -> ResultType<Vec<String>> {
    let mut needed_bytes = 0;
    let mut returned_count = 0;

    unsafe {
        // First call to get required buffer size
        EnumPrintersW(
            PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS,
            std::ptr::null_mut(),
            1,
            std::ptr::null_mut(),
            0,
            &mut needed_bytes,
            &mut returned_count,
        );

        let mut buffer = vec![0u8; needed_bytes as usize];

        if EnumPrintersW(
            PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS,
            std::ptr::null_mut(),
            1,
            buffer.as_mut_ptr() as *mut _,
            needed_bytes,
            &mut needed_bytes,
            &mut returned_count,
        ) == 0
        {
            return Err(anyhow!("Failed to enumerate printers"));
        }

        let ptr = buffer.as_ptr() as *const PRINTER_INFO_1W;
        let printers = std::slice::from_raw_parts(ptr, returned_count as usize);

        Ok(printers
            .iter()
            .filter_map(|p| {
                let name = p.pName;
                if !name.is_null() {
                    let mut len = 0;
                    while len < 500 {
                        if name.add(len).is_null() || *name.add(len) == 0 {
                            break;
                        }
                        len += 1;
                    }
                    if len > 0 && len < 500 {
                        Some(String::from_utf16_lossy(std::slice::from_raw_parts(
                            name, len,
                        )))
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect())
    }
}

extern "C" {
    fn PrintXPSRawData(printer_name: *const u16, raw_data: *const u8, data_size: c_ulong) -> DWORD;
}

pub fn send_raw_data_to_printer(printer_name: Option<String>, data: Vec<u8>) -> ResultType<()> {
    let mut printer_name = printer_name.unwrap_or_default();
    if printer_name.is_empty() {
        // use GetDefaultPrinter to get the default printer name
        let mut needed_bytes = 0;
        unsafe {
            GetDefaultPrinterW(std::ptr::null_mut(), &mut needed_bytes);
        }
        if needed_bytes > 0 {
            let mut default_printer_name = vec![0u16; needed_bytes as usize];
            unsafe {
                GetDefaultPrinterW(
                    default_printer_name.as_mut_ptr() as *mut _,
                    &mut needed_bytes,
                );
            }
            printer_name = String::from_utf16_lossy(&default_printer_name[..needed_bytes as usize]);
        }
    } else {
        if let Ok(names) = crate::platform::windows::get_printer_names() {
            if !names.contains(&printer_name) {
                // Don't set the first printer as current printer.
                // It may not be the desired printer.
                bail!("Printer name \"{}\" not found", &printer_name);
            }
        }
    }
    if printer_name.is_empty() {
        return Err(anyhow!("Failed to get printer name"));
    }

    log::info!("Sending data to printer: {}", &printer_name);
    let printer_name = wide_string(&printer_name);
    unsafe {
        let res = PrintXPSRawData(
            printer_name.as_ptr(),
            data.as_ptr() as *const u8,
            data.len() as c_ulong,
        );
        if res != 0 {
            bail!("Failed to send data to the printer, see logs in C:\\Windows\\temp\\test_rustdesk.log for more details.");
        } else {
            log::info!("Successfully sent data to the printer");
        }
    }

    Ok(())
}

fn get_pids<S: AsRef<str>>(name: S) -> ResultType<Vec<u32>> {
    let name = name.as_ref().to_lowercase();
    let mut pids = Vec::new();

    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        if snapshot == WinHANDLE::default() {
            return Ok(pids);
        }

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let proc_name = OsString::from_wide(&entry.szExeFile)
                    .to_string_lossy()
                    .to_lowercase();

                if proc_name.contains(&name) {
                    pids.push(entry.th32ProcessID);
                }

                if !Process32NextW(snapshot, &mut entry).is_ok() {
                    break;
                }
            }
        }

        let _ = WinCloseHandle(snapshot);
    }

    Ok(pids)
}

/// The processes of the client's executable that belong to another NeoDesk
/// app installed on this computer, which the commands that end this app's
/// processes leave running ([`install_commands::spares_process`]): NeoDesk
/// Desktop's while the Companion installs, updates or uninstalls, and the
/// other way round (neodeskapp/neodesk#616). `own` are this app's folders.
fn other_apps_pids(own: &[&str]) -> Vec<u32> {
    let program_files: Vec<String> = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .collect();
    let program_files: Vec<&str> = program_files.iter().map(String::as_str).collect();
    let exe = format!("{}.exe", crate::get_exe_name());
    get_pids(&exe)
        .unwrap_or_default()
        .into_iter()
        .filter(|pid| {
            get_process_executable_path(*pid).map_or(false, |path| {
                install_commands::spares_process(&path.to_string_lossy(), own, &program_files)
            })
        })
        .collect()
}

/// The process that started this one, from the process list.
fn parent_pid() -> Option<u32> {
    let me = get_current_pid();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        if snapshot == WinHANDLE::default() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut parent = None;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID == me {
                    parent = Some(entry.th32ParentProcessID);
                    break;
                }
                if !Process32NextW(snapshot, &mut entry).is_ok() {
                    break;
                }
            }
        }
        let _ = WinCloseHandle(snapshot);
        parent
    }
}

/// The portable launcher that started this process and waits for it, as
/// [`install_commands::launcher_to_spare`] checks it.
fn waiting_launcher(own: &[&str]) -> Option<u32> {
    let said = std::env::var(crate::common::PORTABLE_LAUNCHER_PID_ENV_KEY).ok()?;
    install_commands::launcher_to_spare(
        Some(&said),
        parent_pid(),
        |pid| get_process_executable_path(pid).ok().map(|path| path.to_string_lossy().into_owned()),
        own,
    )
}

/// The taskkill filters for the commands that end this app's processes in
/// the folders `own`: all but this process, those of [`other_apps_pids`]
/// and the portable launcher that waits for this one, which a roll-out
/// tool reads the exit status of (#1018).
fn kill_filter(own: &[&str], kill_self: bool) -> String {
    let own_pid = if kill_self {
        String::new()
    } else {
        format!(" /FI \"PID ne {}\"", get_current_pid())
    };
    let mut spared = other_apps_pids(own);
    spared.extend(waiting_launcher(own));
    format!("{own_pid}{}", install_commands::spare_filter(&spared))
}

/// How long a silent install's elevated script may run; the portable
/// launcher waits a few minutes more (libs/portable).
const ELEVATED_SILENT_INSTALL_LIMIT: Duration = Duration::from_secs(10 * 60);

/// How long an update's script may take. Nobody may be there to see what it
/// waits for, and the service is stopped meanwhile.
const ELEVATED_UPDATE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// Whether core_main relaunches the portable app elevated or as SYSTEM
/// ([`install_commands::takes_portable_elevation`]).
pub fn takes_portable_elevation(installed: bool, elevate: bool, command: Option<&str>) -> bool {
    install_commands::takes_portable_elevation(installed, elevate, command)
}

/// The exit status of `--silent-install` (core_main).
pub fn silent_install_status(allowed: bool, installed: bool) -> i32 {
    install_commands::silent_install_status(allowed, installed)
}

pub fn is_msi_installed() -> std::io::Result<bool> {
    let (subkey, _, _, _) = get_install_info();
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let install_key = hklm.open_subkey(subkey.strip_prefix(HKLM_PREFIX).unwrap_or(&subkey))?;
    Ok(MSI_WINDOWS_INSTALLER_VALUE
        == install_key.get_value::<u32, _>(REG_NAME_WINDOWS_INSTALLER)?)
}

pub fn is_cur_exe_the_installed() -> bool {
    let (_, _, _, exe) = get_install_info();
    // Check if is installed, because `exe` is the default path if is not installed.
    if !std::fs::metadata(&exe).is_ok() {
        return false;
    }
    let mut path = std::env::current_exe().unwrap_or_default();
    if let Ok(linked) = path.read_link() {
        path = linked;
    }
    let path = path.to_string_lossy().to_lowercase();
    path == exe.to_lowercase()
}

/// The version the installed exe prints for `--version`, read once a
/// process. None when it doesn't answer within ten seconds or prints no
/// version.
fn installed_version() -> Option<String> {
    let (_, _, _, exe) = get_install_info();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let output = std::process::Command::new(&exe)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        tx.send(output).ok();
    });
    let output = rx.recv_timeout(Duration::from_secs(10)).ok()?.ok()?;
    crate::install_standing::parse_version_output(&String::from_utf8_lossy(&output.stdout))
}

/// How a client installed from another file stands to this exe, with the
/// version it reported; None when nothing is installed or this exe is the
/// installed one.
pub fn installed_standing() -> Option<(crate::install_standing::Standing, Option<String>)> {
    static STANDING: std::sync::OnceLock<
        Option<(crate::install_standing::Standing, Option<String>)>,
    > = std::sync::OnceLock::new();
    STANDING
        .get_or_init(|| {
            if !is_installed() || is_cur_exe_the_installed() {
                return None;
            }
            let installed = installed_version();
            let standing =
                crate::install_standing::standing(crate::VERSION, installed.as_deref());
            log::info!(
                "{} {:?} is installed next to this exe ({}): {}",
                crate::get_app_name(),
                installed,
                crate::VERSION,
                standing.as_str()
            );
            Some((standing, installed))
        })
        .clone()
}

/// For the install page: {"standing": "older" | "same" | "newer" |
/// "unknown", "installed": "1.5.0-rc.6", "this": "1.5.0-rc.7", "msi":
/// bool}, or "" when nothing else is installed.
pub fn installed_standing_json() -> String {
    match installed_standing() {
        Some((standing, installed)) => serde_json::json!({
            "standing": standing.as_str(),
            "installed": installed.unwrap_or_default(),
            "this": crate::VERSION,
            "msi": is_msi_installed().unwrap_or(false),
        })
        .to_string(),
        None => String::new(),
    }
}

/// Updates the client installed from another file to this exe's version,
/// as the in-app update does: the files are replaced, the ID, key, password
/// and settings stay, the service starts again if it ran, then the updated
/// client opens. Only an older exe install is updated.
pub fn update_installed_from_this_exe() -> ResultType<()> {
    if config::is_disable_installation() {
        bail!(crate::lang::translate("nd-install-error-disabled".to_owned()));
    }
    match installed_standing() {
        Some((standing, _)) if crate::install_standing::offers_update(standing) => {}
        other => {
            log::error!("The installed client is not older than this file: {other:?}");
            bail!(crate::lang::translate("nd-install-error-not-older".to_owned()));
        }
    }
    if is_msi_installed().unwrap_or(false) {
        bail!(crate::lang::translate("nd-install-error-msi".to_owned()));
    }
    let (_, path, _, _) = get_install_info();
    let size = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_string_lossy().to_string()))
        .map(|dir| get_directory_size_kb(&dir))
        .unwrap_or(0);
    install_progress::begin(&path, size);
    update_me_with(false, true)?;
    install_progress::script_done();
    run_after_run_cmds(false);
    Ok(())
}

/// How a setup file with an invite opens the installed app: with the link, and
/// the Companion, which takes no such link from a page or a mail, with the
/// word before it that a setup file brings it.
fn invite_arguments() -> Vec<String> {
    let link = crate::onboard::pending_join_deep_link();
    let offer = link.is_some() && crate::onboard::is_companion_package();
    offer.then(|| crate::onboard::companion_move::OFFER.to_owned()).into_iter().chain(link).collect()
}

/// Starts the installed client's window, for an exe of the same version, and
/// hands it the invite of a setup file. The name of this process's own file
/// stays here: with a setup file's name the installed client would open the
/// install page.
pub fn open_installed() {
    use crate::install_standing::Standing;
    let (_, _, _, exe) = get_install_info();
    // An older one, which its MSI updates, knows only links
    let arguments = match installed_standing() {
        Some((Standing::Same | Standing::Newer, _)) => invite_arguments(),
        _ => crate::onboard::pending_join_deep_link().into_iter().collect(),
    };
    allow_err!(std::process::Command::new(&exe)
        .args(arguments)
        .env_remove(PORTABLE_APPNAME_RUNTIME_ENV_KEY)
        .env_remove(crate::onboard::QUICK_SUPPORT_ENV)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn());
}

#[cfg(not(target_pointer_width = "64"))]
pub fn get_pids_with_first_arg_check_session<S1: AsRef<str>, S2: AsRef<str>>(
    name: S1,
    arg: S2,
    same_session_id: bool,
) -> ResultType<Vec<hbb_common::sysinfo::Pid>> {
    // Though `wmic` can return the sessionId, for simplicity we only return processid.
    let pids = get_pids_with_first_arg_by_wmic(name, arg);
    if !same_session_id {
        return Ok(pids);
    }
    let Some(cur_sid) = get_current_process_session_id() else {
        bail!("Can't get current process session id");
    };
    let mut same_session_pids = vec![];
    for pid in pids.into_iter() {
        let mut sid = 0;
        if unsafe { ProcessIdToSessionId(pid.as_u32(), &mut sid) == TRUE } {
            if sid == cur_sid {
                same_session_pids.push(pid);
            }
        } else {
            // Only log here, because this call almost never fails.
            log::warn!(
                "Failed to get session id of the process id, error: {:?}",
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(same_session_pids)
}

#[cfg(not(target_pointer_width = "64"))]
fn get_pids_with_args_from_wmic_output<S2: AsRef<str>>(
    output: std::borrow::Cow<'_, str>,
    name: &str,
    args: &[S2],
) -> Vec<hbb_common::sysinfo::Pid> {
    // CommandLine=
    // ProcessId=33796
    //
    // CommandLine=
    // ProcessId=34668
    //
    // CommandLine="C:\Program Files\RustDesk\RustDesk.exe" --tray
    // ProcessId=13728
    //
    // CommandLine="C:\Program Files\RustDesk\RustDesk.exe"
    // ProcessId=10136
    let mut pids = Vec::new();
    let mut proc_found = false;
    for line in output.lines() {
        if line.starts_with("ProcessId=") {
            if proc_found {
                if let Ok(pid) = line["ProcessId=".len()..].trim().parse::<u32>() {
                    pids.push(hbb_common::sysinfo::Pid::from_u32(pid));
                }
                proc_found = false;
            }
        } else if line.starts_with("CommandLine=") {
            proc_found = false;
            let cmd = line["CommandLine=".len()..].trim().to_lowercase();
            if args.is_empty() {
                if cmd.ends_with(&name) || cmd.ends_with(&format!("{}\"", &name)) {
                    proc_found = true;
                }
            } else {
                proc_found = args.iter().all(|arg| cmd.contains(arg.as_ref()));
            }
        }
    }
    pids
}

// Note the args are not compared strictly, only check if the args are contained in the command line.
// If we want to check the args strictly, we need to parse the command line and compare each arg.
// Maybe we have to introduce some external crate like `shell_words` to do this.
#[cfg(not(target_pointer_width = "64"))]
pub(super) fn get_pids_with_args_by_wmic<S1: AsRef<str>, S2: AsRef<str>>(
    name: S1,
    args: &[S2],
) -> Vec<hbb_common::sysinfo::Pid> {
    let name = name.as_ref().to_lowercase();
    std::process::Command::new("wmic.exe")
        .args([
            "process",
            "where",
            &format!("name='{}'", name),
            "get",
            "commandline,processid",
            "/value",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|output| {
            get_pids_with_args_from_wmic_output::<S2>(
                String::from_utf8_lossy(&output.stdout),
                &name,
                args,
            )
        })
        .unwrap_or_default()
}

#[cfg(not(target_pointer_width = "64"))]
fn get_pids_with_first_arg_from_wmic_output(
    output: std::borrow::Cow<'_, str>,
    name: &str,
    arg: &str,
) -> Vec<hbb_common::sysinfo::Pid> {
    let mut pids = Vec::new();
    let mut proc_found = false;
    for line in output.lines() {
        if line.starts_with("ProcessId=") {
            if proc_found {
                if let Ok(pid) = line["ProcessId=".len()..].trim().parse::<u32>() {
                    pids.push(hbb_common::sysinfo::Pid::from_u32(pid));
                }
                proc_found = false;
            }
        } else if line.starts_with("CommandLine=") {
            proc_found = false;
            let cmd = line["CommandLine=".len()..].trim().to_lowercase();
            if cmd.is_empty() {
                continue;
            }
            if !arg.is_empty() && cmd.starts_with(arg) {
                proc_found = true;
            } else {
                for x in [&format!("{}\"", name), &format!("{}", name)] {
                    if cmd.contains(x) {
                        let cmd = cmd.split(x).collect::<Vec<_>>()[1..].join("");
                        if arg.is_empty() {
                            if cmd.trim().is_empty() {
                                proc_found = true;
                            }
                        } else if cmd.trim().starts_with(arg) {
                            proc_found = true;
                        }
                        break;
                    }
                }
            }
        }
    }
    pids
}

// Note the args are not compared strictly, only check if the args are contained in the command line.
// If we want to check the args strictly, we need to parse the command line and compare each arg.
// Maybe we have to introduce some external crate like `shell_words` to do this.
#[cfg(not(target_pointer_width = "64"))]
pub(super) fn get_pids_with_first_arg_by_wmic<S1: AsRef<str>, S2: AsRef<str>>(
    name: S1,
    arg: S2,
) -> Vec<hbb_common::sysinfo::Pid> {
    let name = name.as_ref().to_lowercase();
    let arg = arg.as_ref().to_lowercase();
    std::process::Command::new("wmic.exe")
        .args([
            "process",
            "where",
            &format!("name='{}'", name),
            "get",
            "commandline,processid",
            "/value",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|output| {
            get_pids_with_first_arg_from_wmic_output(
                String::from_utf8_lossy(&output.stdout),
                &name,
                &arg,
            )
        })
        .unwrap_or_default()
}

/// Whether a NeoDesk is installed: the app `app_name` (the name before
/// quick support renamed the app) or the Companion, each also under its
/// name before the rename.
pub fn neodesk_installed(app_name: &str) -> bool {
    let mut names = vec![app_name, "NeoDesk Companion", "NeoDesk Support Agent"];
    names.extend(hbb_common::config::app_rename::old_app_name(app_name));
    names.iter().any(|name| install_exe_of(name).exists())
}

/// Where the exe install puts the program of the app `app_name`.
pub fn install_exe_of(app_name: &str) -> PathBuf {
    let default = get_default_install_path();
    let folder = PathBuf::from(default)
        .parent()
        .map(|pf| pf.join(app_name))
        .unwrap_or_else(|| PathBuf::from(app_name));
    folder.join(format!("{}.exe", crate::get_exe_name()))
}

/// `--install-Companion <request>`: installs this program, run as the
/// client, as the Companion of the offer after quick support. The request
/// is the install-time file the quick support app wrote; it goes into the
/// install folder with the admission and without anything else that admits
/// a computer. `asks`: the session's server was reached over plain HTTP, so the
/// administrator is asked about it.
pub fn install_companion_from(request: &str, asks: bool) -> ResultType<()> {
    let text = fs::read_to_string(request)?;
    fs::remove_file(request).ok();
    let Some(file) = crate::onboard::install_file::offer_request(&text) else {
        bail!("The request is not a Companion's");
    };
    install_me_with(
        get_silent_install_options(None),
        "".to_owned(),
        true,
        false,
        None,
        &[(crate::onboard::install_file::FILE_NAME, file.render())],
        asks,
    )
}

/// The Companion's install-time file in this app's folder.
pub fn companion_install_file_text() -> Option<String> {
    install_file_text_in(std::env::current_exe().ok()?.parent()?)
}

/// The install-time file in the app's folder `dir` (onboard/install_file.rs),
/// when the app may take it: the folder is below Program Files, neither the
/// folder nor the file is a link, and only the system, administrators and
/// TrustedInstaller can change either.
fn install_file_text_in(dir: &Path) -> Option<String> {
    use crate::onboard::install_file;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86};
    let path = dir.join(install_file::FILE_NAME);
    fs::symlink_metadata(&path).ok()?;
    let roots: Vec<String> = [FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86]
        .iter()
        .filter_map(|id| installer_shell::get_known_folder(id).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    if !install_file::in_program_files(&dir.to_string_lossy(), &roots) {
        log::warn!(
            "Ignored {}: the app's folder is not below Program Files",
            path.display()
        );
        return None;
    }
    admins_file_text(&path)
}

/// The text of the file at `path` when it is a plain file and only the
/// system, administrators and TrustedInstaller can change it and its folder.
pub(crate) fn admins_file_text(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    let checked = if meta.file_type().is_file() {
        admins_alone(path.parent()?).and_then(|()| admins_alone(path))
    } else {
        Err(anyhow!("not a plain file"))
    };
    if let Err(err) = checked {
        log::warn!("Ignored {}: {err}", path.display());
        return None;
    }
    fs::read_to_string(path).ok()
}

/// Reads the Data protection kept copy at `path`, telling apart a copy that is
/// not there yet from one that is but can't be trusted (#1464). `Ok(None)` means
/// no copy yet (absent); `Ok(Some(text))` a copy only the system and
/// administrators can change (owner checked, no link); `Err` a copy that is
/// there but a link, writable by someone else, or unreadable — the caller keeps
/// the last rules and reports it, never reads it as "no rules".
pub(crate) fn read_managed(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("can't be read: {err}")),
        Ok(meta) if !meta.file_type().is_file() => return Err("not a plain file".to_owned()),
        Ok(_) => {}
    }
    let parent = path.parent().ok_or_else(|| "has no folder".to_owned())?;
    admins_alone(parent)
        .and_then(|()| admins_alone(path))
        .map_err(|err| err.to_string())?;
    fs::read_to_string(path).map(Some).map_err(|err| format!("can't be read: {err}"))
}

#[cfg(test)]
mod data_protection_kept_tests {
    use super::*;

    /// #1464: the kept copy is read only from a place a person without
    /// administrator rights can't change, and a copy that is not there yet is
    /// told apart from one that is but can't be trusted.
    #[test]
    fn read_managed_refuses_an_untrusted_copy_and_tells_absent() {
        let dir = std::env::temp_dir().join(format!("nd-dlp-{}", hbb_common::rand::random::<u32>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("neodesk-dataprotection.json");
        // Nothing kept yet: absent, not an error.
        assert!(matches!(read_managed(&path), Ok(None)), "no copy yet is absent");
        // A copy in the per-user temp folder, which a standard user can change:
        // refused, so it is never read as "no rules".
        fs::write(&path, "[]").unwrap();
        assert!(
            read_managed(&path).is_err(),
            "a copy in a folder a person can change must not be trusted"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Whether `object` is no link and only the system, administrators and
/// TrustedInstaller can change it; the error says why not.
pub(crate) fn admins_alone(object: &Path) -> ResultType<()> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    if fs::symlink_metadata(object)?.file_attributes() & REPARSE_POINT != 0 {
        bail!("{} is a link", object.display());
    }
    let (owner, dacl) = acl::owner_and_dacl(object)?;
    if !crate::onboard::install_file::only_admins_can_write(owner.as_deref(), dacl.as_deref()) {
        bail!(
            "someone other than the system and administrators can change {}, its owner is {}",
            object.display(),
            owner.as_deref().unwrap_or("unknown")
        );
    }
    Ok(())
}

/// Writes the install-time file anew (the service, without the token once
/// the server saw it): next to it first, then in its place.
pub fn write_companion_install_file(text: &str) -> ResultType<()> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| anyhow!("The app's folder is unknown"))?;
    let path = dir.join(crate::onboard::install_file::FILE_NAME);
    let next = dir.join(format!("{}.new", crate::onboard::install_file::FILE_NAME));
    fs::write(&next, text)?;
    fs::rename(&next, &path)?;
    Ok(())
}

/// The registry key of this app's entry in Settings › Apps: the MSI's
/// product entry, or the entry the exe install writes.
fn companion_uninstall_key() -> ResultType<String> {
    let (subkey, _, _, _) = get_install_info();
    let state = get_windows_installer_state(&subkey)?;
    if let Some(code) = get_msi_product_code(&subkey, state)? {
        return get_msi_uninstall_subkey(&code);
    }
    Ok(subkey)
}

/// The Start menu shortcut that removes the app, and where it waits while
/// removing is blocked.
fn companion_uninstall_shortcut() -> Option<(PathBuf, PathBuf)> {
    let app = crate::get_app_name();
    let data = installer_shell::get_known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramData).ok()?;
    let shortcut = data
        .join(r"Microsoft\Windows\Start Menu\Programs")
        .join(&app)
        .join(format!("Uninstall {app}.lnk"));
    let (_, path, _, _) = get_install_info();
    Some((shortcut, PathBuf::from(path).join("uninstall-shortcut.lnk.blocked")))
}

/// Shows or hides the app's entry in Settings › Apps and its Start menu
/// shortcut "Uninstall": blocked, the entry gets SystemComponent=1 and
/// NoRemove=1 and the shortcut waits in the app's folder
/// (onboard/companion_policy.rs). Runs in the service's process, which may
/// change both.
pub fn set_companion_uninstall_allowed(allowed: bool) -> ResultType<()> {
    let subkey = companion_uninstall_key()?;
    let path = subkey.strip_prefix(HKLM_PREFIX).unwrap_or(&subkey);
    let key = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey_with_flags(path, KEY_READ | KEY_SET_VALUE)
        .map_err(|err| anyhow!("Failed to open {subkey}: {err}"))?;
    for (name, value) in crate::onboard::companion_policy::uninstall_entry_values(allowed) {
        match value {
            Some(value) => key.set_value(name, &value)?,
            None => match key.delete_value(name) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            },
        }
    }
    if let Some((shortcut, parked)) = companion_uninstall_shortcut() {
        let (from, to) = if allowed {
            (parked, shortcut)
        } else {
            (shortcut, parked)
        };
        if from.exists() {
            if let Err(err) = fs::rename(&from, &to) {
                log::warn!("Failed to move {}: {err}", from.display());
            }
        }
    }
    Ok(())
}

/// Whether the Companion's policy blocks removing the app (NoRemove=1 on its
/// uninstall entry).
pub fn companion_uninstall_blocked() -> bool {
    let Ok(subkey) = companion_uninstall_key() else {
        return false;
    };
    let path = subkey.strip_prefix(HKLM_PREFIX).unwrap_or(&subkey);
    let no_remove = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(path)
        .and_then(|key| key.get_value::<u32, _>("NoRemove"))
        .ok();
    crate::onboard::companion_policy::uninstall_blocked(no_remove)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_box_copies_when_the_caller_asks_whatever_the_text_ends_with() {
        // The text no longer decides: a text ending in "!" is copied too.
        assert!(message_box_copies(true, false));
        assert!(!message_box_copies(false, false));
        // Without a dialog the clipboard is the only place the text is kept.
        assert!(message_box_copies(false, true));
        assert_eq!(
            message_box_text("Done!", true, "This text is also on the clipboard."),
            "Done!\n\nThis text is also on the clipboard."
        );
        assert_eq!(message_box_text("Done!", false, "unused"), "Done!");
    }

    // Test-only reusable Win32 HANDLE RAII helper.
    // If a future non-test path needs the same pattern, move it out of this test module.
    //
    // This struct is similar to `hbb_common::platform::windows::RAIIHandle`,
    // but `RAIIHandle` depends on `WinApi` crate, while this `HandleGuard` only depends on `windows` crate.
    struct HandleGuard(WinHANDLE);

    impl HandleGuard {
        #[inline]
        fn new(handle: WinHANDLE) -> Self {
            Self(handle)
        }

        #[inline]
        fn get(&self) -> WinHANDLE {
            self.0
        }
    }

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_invalid() {
                    let _ = WinCloseHandle(self.0);
                }
            }
        }
    }

    #[test]
    fn remote_profiles_are_copied_for_the_service() {
        // A profile on a server (folder redirection) or a mapped drive: the
        // service can't read it, so the installer copies it as the person.
        assert!(is_remote_path(Path::new(r"\\server\profiles\u\NeoDesk.toml")));
        assert!(is_remote_path(Path::new(r"\\?\UNC\server\profiles\u\NeoDesk.toml")));
        // A local profile stays as it is, also in the verbatim form.
        assert!(!is_remote_path(Path::new(r"C:\Users\u\AppData\Roaming\NeoDesk.toml")));
        assert!(!is_remote_path(Path::new(r"\\?\C:\Users\u\AppData\Roaming\NeoDesk.toml")));
        let local = Config::file();
        assert!(!is_remote_path(&local), "{} should be local", local.display());
        // The copy's path is one the service's import file reader accepts.
        let copy = installer_handoff::directory::stage_settings_for_service(&local)
            .expect("staging a local profile should work");
        assert!(
            install_commands::read_import_file(&install_commands::import_file_text(
                copy.config().to_str().unwrap(),
                false
            ))
            .is_some(),
            "the staged copy's path must be accepted: {}",
            copy.config().display()
        );
    }

    #[test]
    fn test_is_process_running_as_system_invalid_pid_errors() {
        assert!(is_process_running_as_system(u32::MAX).is_err());
    }

    #[test]
    fn test_is_process_running_as_system_matches_current_process_token_user() {
        let pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
        let actual = is_process_running_as_system(pid).unwrap();

        let expected = unsafe {
            // Keep this test consistent: use only the `windows` crate APIs/types.
            let process = HandleGuard::new(
                WinOpenProcess(WIN_PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
                    .expect("WinOpenProcess should succeed for current process"),
            );
            let mut token = WinHANDLE::default();
            WinOpenProcessToken(process.get(), WIN_TOKEN_QUERY, &mut token)
                .expect("WinOpenProcessToken should succeed for current process");
            let token = HandleGuard::new(token);

            let mut token_user_size = 0u32;
            let _ = WinGetTokenInformation(token.get(), TokenUser, None, 0, &mut token_user_size);
            assert_ne!(token_user_size, 0, "TokenUser size should be non-zero");

            let mut buffer = vec![0u8; token_user_size as usize];
            WinGetTokenInformation(
                token.get(),
                TokenUser,
                Some(buffer.as_mut_ptr() as *mut core::ffi::c_void),
                token_user_size,
                &mut token_user_size,
            )
            .expect("WinGetTokenInformation(TokenUser) should succeed for current process");

            let min_size = std::mem::size_of::<TOKEN_USER>();
            assert!(
                buffer.len() >= min_size,
                "TokenUser buffer too small (got {}, need >= {})",
                buffer.len(),
                min_size
            );
            let token_user: TOKEN_USER =
                std::ptr::read_unaligned(buffer.as_ptr() as *const TOKEN_USER);
            let expected = IsWellKnownSid(token_user.User.Sid, WinLocalSystemSid).as_bool();
            expected
        };

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_uninstall_cert() {
        println!("uninstall driver certs: {:?}", cert::uninstall_cert());
    }

    #[test]
    fn test_get_unicode_char_by_vk() {
        let chr = get_char_from_vk(0x41); // VK_A
        assert_eq!(chr, Some('a'));
        let chr = get_char_from_vk(VK_ESCAPE as u32); // VK_ESC
        assert_eq!(chr, None)
    }

    #[test]
    fn vbs_files_use_utf16le_with_bom_and_crlf() {
        const EXPECTED: &[u8] = &[0xFF, 0xFE, b'a', 0, b'\r', 0, b'\n', 0, b'b', 0];
        let tip = format!("vbs_encoding_{}", uuid::Uuid::new_v4().simple());
        let path = write_vbs("a\nb".to_owned(), &tip).expect("VBS file should be written");
        let bytes = std::fs::read(&path).expect("VBS file should be readable");
        std::fs::remove_file(path).expect("VBS file should be removed");

        assert_eq!(bytes, EXPECTED);
    }

    #[cfg(not(target_pointer_width = "64"))]
    #[test]
    fn test_get_pids_with_args_from_wmic_output() {
        let output = r#"
CommandLine=
ProcessId=33796

CommandLine=
ProcessId=34668

CommandLine="C:\Program Files\testapp\TestApp.exe" --tray
ProcessId=13728

CommandLine="C:\Program Files\testapp\TestApp.exe"
ProcessId=10136
"#;
        let name = "testapp.exe";
        let args = vec!["--tray"];
        let pids = super::get_pids_with_args_from_wmic_output(
            String::from_utf8_lossy(output.as_bytes()),
            name,
            &args,
        );
        assert_eq!(pids.len(), 1);
        assert_eq!(pids[0].as_u32(), 13728);

        let args: Vec<&str> = vec![];
        let pids = super::get_pids_with_args_from_wmic_output(
            String::from_utf8_lossy(output.as_bytes()),
            name,
            &args,
        );
        assert_eq!(pids.len(), 1);
        assert_eq!(pids[0].as_u32(), 10136);

        let args = vec!["--other"];
        let pids = super::get_pids_with_args_from_wmic_output(
            String::from_utf8_lossy(output.as_bytes()),
            name,
            &args,
        );
        assert_eq!(pids.len(), 0);
    }

    #[cfg(not(target_pointer_width = "64"))]
    #[test]
    fn test_get_pids_with_first_arg_from_wmic_output() {
        let output = r#"
CommandLine=
ProcessId=33796

CommandLine=
ProcessId=34668

CommandLine="C:\Program Files\testapp\TestApp.exe" --tray
ProcessId=13728

CommandLine="C:\Program Files\testapp\TestApp.exe"
ProcessId=10136
    "#;
        let name = "testapp.exe";
        let arg = "--tray";
        let pids = super::get_pids_with_first_arg_from_wmic_output(
            String::from_utf8_lossy(output.as_bytes()),
            name,
            arg,
        );
        assert_eq!(pids.len(), 1);
        assert_eq!(pids[0].as_u32(), 13728);

        let arg = "";
        let pids = super::get_pids_with_first_arg_from_wmic_output(
            String::from_utf8_lossy(output.as_bytes()),
            name,
            arg,
        );
        assert_eq!(pids.len(), 1);
        assert_eq!(pids[0].as_u32(), 10136);

        let arg = "--other";
        let pids = super::get_pids_with_first_arg_from_wmic_output(
            String::from_utf8_lossy(output.as_bytes()),
            name,
            arg,
        );
        assert_eq!(pids.len(), 0);
    }
}
