use std::{
    collections::HashMap,
    future::Future,
    net::{SocketAddr, ToSocketAddrs},
    sync::{Arc, Mutex, RwLock},
    task::Poll,
};

use serde_json::{json, Map, Value};

#[cfg(not(target_os = "ios"))]
use hbb_common::whoami;
use hbb_common::{
    anyhow::{anyhow, Context},
    async_recursion::async_recursion,
    bail,
    base64::{self, Engine as _},
    bytes::Bytes,
    config::{
        self, keys, use_ws, Config, LocalConfig, CONNECT_TIMEOUT, READ_TIMEOUT, RENDEZVOUS_PORT,
    },
    futures::future::join_all,
    futures_util::future::poll_fn,
    kx2, log,
    message_proto::*,
    protobuf::{Enum, Message as _},
    rendezvous_proto::*,
    socket_client,
    sodiumoxide::crypto::{box_, secretbox, sign},
    timeout,
    tls::{get_cached_tls_accept_invalid_cert, get_cached_tls_type, upsert_tls_cache, TlsType},
    tokio::{
        self,
        net::UdpSocket,
        time::{Duration, Instant, Interval},
    },
    ResultType, Stream,
};

use crate::{
    hbbs_http::{
        create_http_client_async, get_url_for_tls,
        sealed_calls::{no_key_response, NoKey},
    },
    telemetry::ReplyKey,
    ui_interface::{get_api_server as ui_get_api_server, get_option, set_option},
};

#[derive(Debug, Eq, PartialEq)]
pub enum GrabState {
    Ready,
    Run,
    Wait,
    Exit,
}

pub type NotifyMessageBox = fn(String, String, String, String) -> dyn Future<Output = ()>;

// the executable name of the portable version
pub const PORTABLE_APPNAME_RUNTIME_ENV_KEY: &str = "RUSTDESK_APPNAME";
// the portable launcher's process ID, for the app it starts (libs/portable)
#[cfg(windows)]
pub const PORTABLE_LAUNCHER_PID_ENV_KEY: &str = "NEODESK_PORTABLE_LAUNCHER_PID";

pub const PLATFORM_WINDOWS: &str = "Windows";
pub const PLATFORM_LINUX: &str = "Linux";
pub const PLATFORM_MACOS: &str = "Mac OS";
pub const PLATFORM_ANDROID: &str = "Android";

pub const TIMER_OUT: Duration = Duration::from_secs(1);
pub const DEFAULT_KEEP_ALIVE: i32 = 60_000;

const MIN_VER_MULTI_UI_SESSION: &str = "1.2.4";

/// The version the app names in RustDesk's protocol, to other apps and to the
/// signal server. RustDesk reads from it what the other side can do, so
/// NeoDesk's own number (27.1.0) would promise every feature RustDesk adds
/// later. Raise it only to a version whose features this app has, and never
/// below 1.6.0, which auto_login.rs tells the two apps apart by. What only
/// NeoDesk can do is announced in PeerInfo.platform_additions.
pub const PROTOCOL_VERSION: &str = "1.6.1";

pub mod input {
    pub const MOUSE_TYPE_MOVE: i32 = 0;
    pub const MOUSE_TYPE_DOWN: i32 = 1;
    pub const MOUSE_TYPE_UP: i32 = 2;
    pub const MOUSE_TYPE_WHEEL: i32 = 3;
    pub const MOUSE_TYPE_TRACKPAD: i32 = 4;
    /// Relative mouse movement type for gaming/3D applications.
    /// This type sends delta (dx, dy) values instead of absolute coordinates.
    /// NOTE: This is only supported by the Flutter client. The Sciter client (deprecated)
    /// does not support relative mouse mode due to:
    /// 1. Fixed send_mouse() function signature that doesn't allow type differentiation
    /// 2. Lack of pointer lock API in Sciter/TIS
    /// 3. No OS cursor control (hide/show/clip) FFI bindings in Sciter UI
    pub const MOUSE_TYPE_MOVE_RELATIVE: i32 = 5;

    /// Mask to extract the mouse event type from the mask field.
    /// The lower 3 bits contain the event type (MOUSE_TYPE_*), giving a valid range of 0-7.
    /// Currently defined types use values 0-5; values 6 and 7 are reserved for future use.
    pub const MOUSE_TYPE_MASK: i32 = 0x7;

    pub const MOUSE_BUTTON_LEFT: i32 = 0x01;
    pub const MOUSE_BUTTON_RIGHT: i32 = 0x02;
    pub const MOUSE_BUTTON_WHEEL: i32 = 0x04;
    pub const MOUSE_BUTTON_BACK: i32 = 0x08;
    pub const MOUSE_BUTTON_FORWARD: i32 = 0x10;
}

lazy_static::lazy_static! {
    pub static ref SOFTWARE_UPDATE_URL: Arc<Mutex<String>> = Default::default();
    pub static ref DEVICE_ID: Arc<Mutex<String>> = Default::default();
    pub static ref DEVICE_NAME: Arc<Mutex<String>> = Default::default();
    static ref PUBLIC_IPV6_ADDR: Arc<Mutex<(Option<SocketAddr>, Option<Instant>)>> = Default::default();
}

lazy_static::lazy_static! {
    // Is server process, with "--server" args
    static ref IS_SERVER: bool = std::env::args().nth(1) == Some("--server".to_owned());
    // Is server logic running. The server code can invoked to run by the main process if --server is not running.
    static ref SERVER_RUNNING: Arc<RwLock<bool>> = Default::default();
    static ref IS_MAIN: bool = std::env::args().nth(1).map_or(true, |arg| !arg.starts_with("--"));
    static ref IS_CM: bool = std::env::args().nth(1) == Some("--cm".to_owned());
}

pub struct SimpleCallOnReturn {
    pub b: bool,
    pub f: Box<dyn Fn() + Send + 'static>,
}

impl Drop for SimpleCallOnReturn {
    fn drop(&mut self) {
        if self.b {
            (self.f)();
        }
    }
}

// The first thing every process does: the app, the service, --server, the
// connection manager and the library Flutter loads. Libsodium selects its
// implementations during initialization, before any thread uses keys or
// verifies a signed client profile. A TLS client of reqwest panics without a
// provider.
pub fn init_crypto() {
    hbb_common::tls::install_crypto_provider();
    if hbb_common::sodiumoxide::init().is_err() {
        log::error!("Failed to initialize libsodium");
    }
}

pub fn global_init() -> bool {
    // Without a use the linker drops the marker on ARM Linux
    std::hint::black_box(BUILD_KIND_MARKER);
    init_crypto();
    #[cfg(all(target_os = "linux", feature = "drm"))]
    crate::platform::linux::dispatch_wayland_display_probe();
    #[cfg(target_os = "linux")]
    {
        if !crate::platform::linux::is_x11() {
            crate::server::wayland::init();
        }
    }
    true
}

pub fn global_clean() {}

#[inline]
pub fn set_server_running(b: bool) {
    *SERVER_RUNNING.write().unwrap() = b;
}

#[inline]
pub fn is_support_multi_ui_session(ver: &str) -> bool {
    is_support_multi_ui_session_num(hbb_common::get_version_number(ver))
}

#[inline]
pub fn is_support_multi_ui_session_num(ver: i64) -> bool {
    ver >= hbb_common::get_version_number(MIN_VER_MULTI_UI_SESSION)
}

#[inline]
#[cfg(feature = "unix-file-copy-paste")]
pub fn is_support_file_copy_paste(ver: &str) -> bool {
    is_support_file_copy_paste_num(hbb_common::get_version_number(ver))
}

#[inline]
#[cfg(feature = "unix-file-copy-paste")]
pub fn is_support_file_copy_paste_num(ver: i64) -> bool {
    ver >= hbb_common::get_version_number("1.3.8")
}

pub fn is_support_remote_print(ver: &str) -> bool {
    hbb_common::get_version_number(ver) >= hbb_common::get_version_number("1.3.9")
}

pub fn is_support_file_paste_if_macos(ver: &str) -> bool {
    hbb_common::get_version_number(ver) >= hbb_common::get_version_number("1.3.9")
}

#[inline]
pub fn is_support_screenshot(ver: &str) -> bool {
    is_support_multi_ui_session_num(hbb_common::get_version_number(ver))
}

#[inline]
pub fn is_support_screenshot_num(ver: i64) -> bool {
    ver >= hbb_common::get_version_number("1.4.0")
}

#[inline]
pub fn is_support_file_transfer_resume(ver: &str) -> bool {
    is_support_file_transfer_resume_num(hbb_common::get_version_number(ver))
}

#[inline]
pub fn is_support_file_transfer_resume_num(ver: i64) -> bool {
    ver >= hbb_common::get_version_number("1.4.2")
}

/// Minimum server version required for relative mouse mode support.
/// This constant must mirror Flutter's `kMinVersionForRelativeMouseMode` in `consts.dart`.
const MIN_VERSION_RELATIVE_MOUSE_MODE: &str = "1.4.5";

#[inline]
pub fn is_support_relative_mouse_mode(ver: &str) -> bool {
    is_support_relative_mouse_mode_num(hbb_common::get_version_number(ver))
}

#[inline]
pub fn is_support_relative_mouse_mode_num(ver: i64) -> bool {
    ver >= hbb_common::get_version_number(MIN_VERSION_RELATIVE_MOUSE_MODE)
}

// is server process, with "--server" args
#[inline]
pub fn is_server() -> bool {
    *IS_SERVER
}

/// Whether this server process serves the sign-in screen, where nobody is
/// signed in and it can have full rights: on macOS launchd starts it as root
/// there, on Linux the service names a login screen in its arguments. In a
/// person's session it runs as that person. NeoDesk Headless has no sign-in
/// screen, and on Windows the server has full rights in every session.
pub fn serves_sign_in_screen() -> bool {
    #[cfg(target_os = "macos")]
    return is_server() && unsafe { hbb_common::libc::geteuid() == 0 };
    #[cfg(target_os = "linux")]
    return is_server()
        && !crate::headless::ENABLED
        && std::env::args().nth(2).as_deref() == Some(crate::platform::linux::LOGIND_SESSION_ARG);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    false
}

#[inline]
pub fn need_fs_cm_send_files() -> bool {
    #[cfg(windows)]
    {
        is_server()
    }
    // NeoDesk Headless reads files in its helper as the shell account
    // (server/file_helper.rs), never in the root service. The app at a Mac's
    // login window is root too
    #[cfg(not(windows))]
    {
        files_are_read_by_a_helper(crate::headless::ENABLED && is_server(), serves_sign_in_screen())
    }
}

/// Whether the server process leaves a caller's paths alone: as root it would
/// open files that the session's account may not.
#[cfg(not(windows))]
fn files_are_read_by_a_helper(headless: bool, sign_in_screen: bool) -> bool {
    headless || sign_in_screen
}

#[cfg(all(test, not(windows)))]
#[test]
fn root_never_reads_a_callers_files_itself() {
    assert!(files_are_read_by_a_helper(true, false));
    assert!(files_are_read_by_a_helper(false, true));
    // In a person's session the app reads with that person's rights
    assert!(!files_are_read_by_a_helper(false, false));
}

/// Android is scoped-storage only: the peer may never touch anything outside the app
/// workspace (`Config::get_home()`, i.e. the app-specific external files directory).
///
/// Every peer supplied path must be validated with this before it reaches the
/// filesystem, for reads, writes, renames, creations and deletions alike. The path is
/// resolved to its canonical form (of the deepest existing ancestor, so paths that are
/// about to be created are handled too) so symlinks cannot escape the workspace.
///
/// Only the `ReadDir` protocol action treats an empty path as the home directory.
/// Callers must opt in to that protocol-specific behavior with `allow_empty`.
#[cfg(target_os = "android")]
pub fn is_peer_path_allowed(path: &str, allow_empty: bool) -> bool {
    use std::path::{Component, Path, PathBuf};

    // Canonicalize the deepest existing ancestor and re-append the missing tail.
    fn resolve(path: &Path) -> Option<PathBuf> {
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let mut base = path.to_path_buf();
        loop {
            if let Ok(mut resolved) = base.canonicalize() {
                while let Some(component) = tail.pop() {
                    resolved.push(component);
                }
                return Some(resolved);
            }
            tail.push(base.file_name()?.to_os_string());
            if !base.pop() {
                return None;
            }
        }
    }

    if path.is_empty() {
        return allow_empty;
    }
    let path = Path::new(path);
    // `..` is never needed by the protocol and would defeat the prefix check below.
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let home = Config::get_home();
    let home = home.canonicalize().unwrap_or(home);
    if home.as_os_str().is_empty() {
        return false;
    }
    // `Path::starts_with` compares whole components, and is true for equal paths.
    resolve(path).map_or(false, |target| target.starts_with(&home))
}

#[inline]
#[cfg(not(target_os = "android"))]
pub fn is_peer_path_allowed(_path: &str, _allow_empty: bool) -> bool {
    true
}

#[inline]
pub fn is_main() -> bool {
    *IS_MAIN
}

#[inline]
pub fn is_cm() -> bool {
    *IS_CM
}

// Is server logic running.
#[inline]
pub fn is_server_running() -> bool {
    *SERVER_RUNNING.read().unwrap()
}

/// Whether this process seals the device's NeoDesk API requests: the one
/// that runs the server, which holds the device's key and its sequence
/// counter. Any other process has it make its calls
/// (hbbs_http/sealed_calls.rs, L500, L507).
pub fn seals_neodesk_requests() -> bool {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return true;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    is_server_running()
}

#[inline]
pub fn valid_for_numlock(evt: &KeyEvent) -> bool {
    if let Some(key_event::Union::ControlKey(ck)) = evt.union {
        let v = ck.value();
        (v >= ControlKey::Numpad0.value() && v <= ControlKey::Numpad9.value())
            || v == ControlKey::Decimal.value()
    } else {
        false
    }
}

/// Set sound input device.
pub fn set_sound_input(device: String) {
    let prior_device = get_option("audio-input".to_owned());
    if prior_device != device {
        log::info!("switch to audio input device {}", device);
        std::thread::spawn(move || {
            set_option("audio-input".to_owned(), device);
        });
    } else {
        log::info!("audio input is already set to {}", device);
    }
}

/// Get system's default sound input device name.
#[inline]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_default_sound_input() -> Option<String> {
    #[cfg(not(target_os = "linux"))]
    {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        let dev = host.default_input_device();
        return if let Some(dev) = dev {
            match dev.name() {
                Ok(name) => Some(name),
                Err(_) => None,
            }
        } else {
            None
        };
    }
    #[cfg(target_os = "linux")]
    {
        let input = crate::platform::linux::get_default_pa_source();
        return if let Some(input) = input {
            Some(input.1)
        } else {
            None
        };
    }
}

#[inline]
#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn get_default_sound_input() -> Option<String> {
    None
}

#[cfg(feature = "use_rubato")]
pub fn resample_channels(
    data: &[f32],
    sample_rate0: u32,
    sample_rate: u32,
    channels: u16,
) -> Vec<f32> {
    use rubato::{
        InterpolationParameters, InterpolationType, Resampler, SincFixedIn, WindowFunction,
    };
    let params = InterpolationParameters {
        sinc_len: 256,
        f_cutoff: 0.95,
        interpolation: InterpolationType::Nearest,
        oversampling_factor: 160,
        window: WindowFunction::BlackmanHarris2,
    };
    let mut resampler = SincFixedIn::<f64>::new(
        sample_rate as f64 / sample_rate0 as f64,
        params,
        data.len() / (channels as usize),
        channels as _,
    );
    let mut waves_in = Vec::new();
    if channels == 2 {
        waves_in.push(
            data.iter()
                .step_by(2)
                .map(|x| *x as f64)
                .collect::<Vec<_>>(),
        );
        waves_in.push(
            data.iter()
                .skip(1)
                .step_by(2)
                .map(|x| *x as f64)
                .collect::<Vec<_>>(),
        );
    } else {
        waves_in.push(data.iter().map(|x| *x as f64).collect::<Vec<_>>());
    }
    if let Ok(x) = resampler.process(&waves_in) {
        if x.is_empty() {
            Vec::new()
        } else if x.len() == 2 {
            x[0].chunks(1)
                .zip(x[1].chunks(1))
                .flat_map(|(a, b)| a.into_iter().chain(b))
                .map(|x| *x as f32)
                .collect()
        } else {
            x[0].iter().map(|x| *x as f32).collect()
        }
    } else {
        Vec::new()
    }
}

#[cfg(feature = "use_dasp")]
pub fn audio_resample(
    data: &[f32],
    sample_rate0: u32,
    sample_rate: u32,
    channels: u16,
) -> Vec<f32> {
    use dasp::{interpolate::linear::Linear, signal, Signal};
    let n = data.len() / (channels as usize);
    let n = n * sample_rate as usize / sample_rate0 as usize;
    if channels == 2 {
        let mut source = signal::from_interleaved_samples_iter::<_, [_; 2]>(data.iter().cloned());
        let a = source.next();
        let b = source.next();
        let interp = Linear::new(a, b);
        let mut data = Vec::with_capacity(n << 1);
        for x in source
            .from_hz_to_hz(interp, sample_rate0 as _, sample_rate as _)
            .take(n)
        {
            data.push(x[0]);
            data.push(x[1]);
        }
        data
    } else {
        let mut source = signal::from_iter(data.iter().cloned());
        let a = source.next();
        let b = source.next();
        let interp = Linear::new(a, b);
        source
            .from_hz_to_hz(interp, sample_rate0 as _, sample_rate as _)
            .take(n)
            .collect()
    }
}

#[cfg(feature = "use_samplerate")]
pub fn audio_resample(
    data: &[f32],
    sample_rate0: u32,
    sample_rate: u32,
    channels: u16,
) -> Vec<f32> {
    use samplerate::{convert, ConverterType};
    convert(
        sample_rate0 as _,
        sample_rate as _,
        channels as _,
        ConverterType::SincBestQuality,
        data,
    )
    .unwrap_or_default()
}

pub fn audio_rechannel(
    input: Vec<f32>,
    in_hz: u32,
    out_hz: u32,
    in_chan: u16,
    output_chan: u16,
) -> Vec<f32> {
    if in_chan == output_chan {
        return input;
    }
    let mut input = input;
    input.truncate(input.len() / in_chan as usize * in_chan as usize);
    match (in_chan, output_chan) {
        (1, 2) => audio_rechannel_1_2(&input, in_hz, out_hz),
        (1, 3) => audio_rechannel_1_3(&input, in_hz, out_hz),
        (1, 4) => audio_rechannel_1_4(&input, in_hz, out_hz),
        (1, 5) => audio_rechannel_1_5(&input, in_hz, out_hz),
        (1, 6) => audio_rechannel_1_6(&input, in_hz, out_hz),
        (1, 7) => audio_rechannel_1_7(&input, in_hz, out_hz),
        (1, 8) => audio_rechannel_1_8(&input, in_hz, out_hz),
        (2, 1) => audio_rechannel_2_1(&input, in_hz, out_hz),
        (2, 3) => audio_rechannel_2_3(&input, in_hz, out_hz),
        (2, 4) => audio_rechannel_2_4(&input, in_hz, out_hz),
        (2, 5) => audio_rechannel_2_5(&input, in_hz, out_hz),
        (2, 6) => audio_rechannel_2_6(&input, in_hz, out_hz),
        (2, 7) => audio_rechannel_2_7(&input, in_hz, out_hz),
        (2, 8) => audio_rechannel_2_8(&input, in_hz, out_hz),
        (3, 1) => audio_rechannel_3_1(&input, in_hz, out_hz),
        (3, 2) => audio_rechannel_3_2(&input, in_hz, out_hz),
        (3, 4) => audio_rechannel_3_4(&input, in_hz, out_hz),
        (3, 5) => audio_rechannel_3_5(&input, in_hz, out_hz),
        (3, 6) => audio_rechannel_3_6(&input, in_hz, out_hz),
        (3, 7) => audio_rechannel_3_7(&input, in_hz, out_hz),
        (3, 8) => audio_rechannel_3_8(&input, in_hz, out_hz),
        (4, 1) => audio_rechannel_4_1(&input, in_hz, out_hz),
        (4, 2) => audio_rechannel_4_2(&input, in_hz, out_hz),
        (4, 3) => audio_rechannel_4_3(&input, in_hz, out_hz),
        (4, 5) => audio_rechannel_4_5(&input, in_hz, out_hz),
        (4, 6) => audio_rechannel_4_6(&input, in_hz, out_hz),
        (4, 7) => audio_rechannel_4_7(&input, in_hz, out_hz),
        (4, 8) => audio_rechannel_4_8(&input, in_hz, out_hz),
        (5, 1) => audio_rechannel_5_1(&input, in_hz, out_hz),
        (5, 2) => audio_rechannel_5_2(&input, in_hz, out_hz),
        (5, 3) => audio_rechannel_5_3(&input, in_hz, out_hz),
        (5, 4) => audio_rechannel_5_4(&input, in_hz, out_hz),
        (5, 6) => audio_rechannel_5_6(&input, in_hz, out_hz),
        (5, 7) => audio_rechannel_5_7(&input, in_hz, out_hz),
        (5, 8) => audio_rechannel_5_8(&input, in_hz, out_hz),
        (6, 1) => audio_rechannel_6_1(&input, in_hz, out_hz),
        (6, 2) => audio_rechannel_6_2(&input, in_hz, out_hz),
        (6, 3) => audio_rechannel_6_3(&input, in_hz, out_hz),
        (6, 4) => audio_rechannel_6_4(&input, in_hz, out_hz),
        (6, 5) => audio_rechannel_6_5(&input, in_hz, out_hz),
        (6, 7) => audio_rechannel_6_7(&input, in_hz, out_hz),
        (6, 8) => audio_rechannel_6_8(&input, in_hz, out_hz),
        (7, 1) => audio_rechannel_7_1(&input, in_hz, out_hz),
        (7, 2) => audio_rechannel_7_2(&input, in_hz, out_hz),
        (7, 3) => audio_rechannel_7_3(&input, in_hz, out_hz),
        (7, 4) => audio_rechannel_7_4(&input, in_hz, out_hz),
        (7, 5) => audio_rechannel_7_5(&input, in_hz, out_hz),
        (7, 6) => audio_rechannel_7_6(&input, in_hz, out_hz),
        (7, 8) => audio_rechannel_7_8(&input, in_hz, out_hz),
        (8, 1) => audio_rechannel_8_1(&input, in_hz, out_hz),
        (8, 2) => audio_rechannel_8_2(&input, in_hz, out_hz),
        (8, 3) => audio_rechannel_8_3(&input, in_hz, out_hz),
        (8, 4) => audio_rechannel_8_4(&input, in_hz, out_hz),
        (8, 5) => audio_rechannel_8_5(&input, in_hz, out_hz),
        (8, 6) => audio_rechannel_8_6(&input, in_hz, out_hz),
        (8, 7) => audio_rechannel_8_7(&input, in_hz, out_hz),
        _ => input,
    }
}

macro_rules! audio_rechannel {
    ($name:ident, $in_channels:expr, $out_channels:expr) => {
        fn $name(input: &[f32], in_hz: u32, out_hz: u32) -> Vec<f32> {
            use fon::{chan::Ch32, Audio, Frame};
            let mut in_audio =
                Audio::<Ch32, $in_channels>::with_silence(in_hz, input.len() / $in_channels);
            for (x, y) in input.chunks_exact($in_channels).zip(in_audio.iter_mut()) {
                let mut f = Frame::<Ch32, $in_channels>::default();
                let mut i = 0;
                for c in f.channels_mut() {
                    *c = x[i].into();
                    i += 1;
                }
                *y = f;
            }
            Audio::<Ch32, $out_channels>::with_audio(out_hz, &in_audio)
                .as_f32_slice()
                .to_owned()
        }
    };
}

audio_rechannel!(audio_rechannel_1_2, 1, 2);
audio_rechannel!(audio_rechannel_1_3, 1, 3);
audio_rechannel!(audio_rechannel_1_4, 1, 4);
audio_rechannel!(audio_rechannel_1_5, 1, 5);
audio_rechannel!(audio_rechannel_1_6, 1, 6);
audio_rechannel!(audio_rechannel_1_7, 1, 7);
audio_rechannel!(audio_rechannel_1_8, 1, 8);
audio_rechannel!(audio_rechannel_2_1, 2, 1);
audio_rechannel!(audio_rechannel_2_3, 2, 3);
audio_rechannel!(audio_rechannel_2_4, 2, 4);
audio_rechannel!(audio_rechannel_2_5, 2, 5);
audio_rechannel!(audio_rechannel_2_6, 2, 6);
audio_rechannel!(audio_rechannel_2_7, 2, 7);
audio_rechannel!(audio_rechannel_2_8, 2, 8);
audio_rechannel!(audio_rechannel_3_1, 3, 1);
audio_rechannel!(audio_rechannel_3_2, 3, 2);
audio_rechannel!(audio_rechannel_3_4, 3, 4);
audio_rechannel!(audio_rechannel_3_5, 3, 5);
audio_rechannel!(audio_rechannel_3_6, 3, 6);
audio_rechannel!(audio_rechannel_3_7, 3, 7);
audio_rechannel!(audio_rechannel_3_8, 3, 8);
audio_rechannel!(audio_rechannel_4_1, 4, 1);
audio_rechannel!(audio_rechannel_4_2, 4, 2);
audio_rechannel!(audio_rechannel_4_3, 4, 3);
audio_rechannel!(audio_rechannel_4_5, 4, 5);
audio_rechannel!(audio_rechannel_4_6, 4, 6);
audio_rechannel!(audio_rechannel_4_7, 4, 7);
audio_rechannel!(audio_rechannel_4_8, 4, 8);
audio_rechannel!(audio_rechannel_5_1, 5, 1);
audio_rechannel!(audio_rechannel_5_2, 5, 2);
audio_rechannel!(audio_rechannel_5_3, 5, 3);
audio_rechannel!(audio_rechannel_5_4, 5, 4);
audio_rechannel!(audio_rechannel_5_6, 5, 6);
audio_rechannel!(audio_rechannel_5_7, 5, 7);
audio_rechannel!(audio_rechannel_5_8, 5, 8);
audio_rechannel!(audio_rechannel_6_1, 6, 1);
audio_rechannel!(audio_rechannel_6_2, 6, 2);
audio_rechannel!(audio_rechannel_6_3, 6, 3);
audio_rechannel!(audio_rechannel_6_4, 6, 4);
audio_rechannel!(audio_rechannel_6_5, 6, 5);
audio_rechannel!(audio_rechannel_6_7, 6, 7);
audio_rechannel!(audio_rechannel_6_8, 6, 8);
audio_rechannel!(audio_rechannel_7_1, 7, 1);
audio_rechannel!(audio_rechannel_7_2, 7, 2);
audio_rechannel!(audio_rechannel_7_3, 7, 3);
audio_rechannel!(audio_rechannel_7_4, 7, 4);
audio_rechannel!(audio_rechannel_7_5, 7, 5);
audio_rechannel!(audio_rechannel_7_6, 7, 6);
audio_rechannel!(audio_rechannel_7_8, 7, 8);
audio_rechannel!(audio_rechannel_8_1, 8, 1);
audio_rechannel!(audio_rechannel_8_2, 8, 2);
audio_rechannel!(audio_rechannel_8_3, 8, 3);
audio_rechannel!(audio_rechannel_8_4, 8, 4);
audio_rechannel!(audio_rechannel_8_5, 8, 5);
audio_rechannel!(audio_rechannel_8_6, 8, 6);
audio_rechannel!(audio_rechannel_8_7, 8, 7);

pub struct CheckTestNatType {
    is_direct: bool,
}

impl CheckTestNatType {
    pub fn new() -> Self {
        Self {
            is_direct: is_direct_network(),
        }
    }
}

impl Drop for CheckTestNatType {
    fn drop(&mut self) {
        let is_direct = is_direct_network();
        if self.is_direct != is_direct {
            test_nat_type();
        }
    }
}

pub fn test_nat_type() {
    use std::sync::atomic::{AtomicBool, Ordering};
    std::thread::spawn(move || {
        static IS_RUNNING: AtomicBool = AtomicBool::new(false);
        if IS_RUNNING.load(Ordering::SeqCst) {
            return;
        }
        IS_RUNNING.store(true, Ordering::SeqCst);

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        crate::ipc::get_socks_ws();
        if !is_direct_network() {
            Config::set_nat_type(NatType::SYMMETRIC as _);
            IS_RUNNING.store(false, Ordering::SeqCst);
            return;
        }
        let mut i = 0;
        loop {
            match test_nat_type_() {
                Ok(true) => break,
                Err(err) => {
                    log::error!("test nat: {}", err);
                }
                _ => {}
            }
            if Config::get_nat_type() != 0 {
                break;
            }
            i = i * 2 + 1;
            if i > 300 {
                i = 300;
            }
            std::thread::sleep(std::time::Duration::from_secs(i));
        }

        IS_RUNNING.store(false, Ordering::SeqCst);
    });
}

#[tokio::main(flavor = "current_thread")]
async fn test_nat_type_() -> ResultType<bool> {
    let server1 = Config::get_rendezvous_server();
    // No server yet (first start): nothing to test against, and not an error
    if server1.is_empty() {
        return Ok(false);
    }
    log::info!("Testing nat ...");
    let start = std::time::Instant::now();
    let server2 = crate::increase_port(&server1, -1);
    let mut msg_out = RendezvousMessage::new();
    let serial = Config::get_serial();
    msg_out.set_test_nat_request(TestNatRequest {
        serial,
        ..Default::default()
    });
    let mut port1 = 0;
    let mut port2 = 0;
    let mut local_addr = None;
    for i in 0..2 {
        let server = if i == 0 { &*server1 } else { &*server2 };
        let mut socket =
            socket_client::connect_tcp_local(server, local_addr, CONNECT_TIMEOUT).await?;
        if i == 0 {
            // reuse the local addr is required for nat test
            local_addr = Some(socket.local_addr());
            Config::set_option(
                "local-ip-addr".to_owned(),
                socket.local_addr().ip().to_string(),
            );
        }
        socket.send(&msg_out).await?;
        if let Some(msg_in) = get_next_nonkeyexchange_msg(&mut socket, None).await {
            if let Some(rendezvous_message::Union::TestNatResponse(tnr)) = msg_in.union {
                log::debug!("Got nat response from {}: port={}", server, tnr.port);
                if i == 0 {
                    port1 = tnr.port;
                } else {
                    port2 = tnr.port;
                }
            }
        } else {
            break;
        }
    }
    let ok = port1 > 0 && port2 > 0;
    if ok {
        let t = if port1 == port2 {
            NatType::ASYMMETRIC
        } else {
            NatType::SYMMETRIC
        };
        Config::set_nat_type(t as _);
        log::info!("Tested nat type: {:?} in {:?}", t, start.elapsed());
    }
    Ok(ok)
}

pub async fn get_rendezvous_server(ms_timeout: u64) -> (String, Vec<String>, bool) {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let (mut a, mut b) = get_rendezvous_server_(ms_timeout);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let (mut a, mut b) = get_rendezvous_server_(ms_timeout).await;
    #[cfg(windows)]
    if let Ok(lic) = crate::platform::get_license_from_exe_name() {
        if !lic.host.is_empty() {
            a = lic.host;
        }
    }
    let mut b: Vec<String> = b
        .drain(..)
        .map(|x| socket_client::check_port(x, config::RENDEZVOUS_PORT))
        .collect();
    let c = if b.contains(&a) {
        b = b.drain(..).filter(|x| x != &a).collect();
        true
    } else {
        a = b.pop().unwrap_or(a);
        false
    };
    (a, b, c)
}

#[inline]
#[cfg(any(target_os = "android", target_os = "ios"))]
fn get_rendezvous_server_(_ms_timeout: u64) -> (String, Vec<String>) {
    (
        Config::get_rendezvous_server(),
        Config::get_rendezvous_servers(),
    )
}

#[inline]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn get_rendezvous_server_(ms_timeout: u64) -> (String, Vec<String>) {
    crate::ipc::get_rendezvous_server(ms_timeout).await
}

#[inline]
#[cfg(any(target_os = "android", target_os = "ios"))]
pub async fn get_nat_type(_ms_timeout: u64) -> i32 {
    Config::get_nat_type()
}

#[inline]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn get_nat_type(ms_timeout: u64) -> i32 {
    crate::ipc::get_nat_type(ms_timeout).await
}

// used for client to test which server is faster in case stop-servic=Y
#[tokio::main(flavor = "current_thread")]
async fn test_rendezvous_server_() {
    let servers = Config::get_rendezvous_servers();
    if servers.len() <= 1 {
        return;
    }
    let mut futs = Vec::new();
    for host in servers {
        futs.push(tokio::spawn(async move {
            let tm = std::time::Instant::now();
            if socket_client::connect_tcp(
                crate::check_port(&host, RENDEZVOUS_PORT),
                CONNECT_TIMEOUT,
            )
            .await
            .is_ok()
            {
                let elapsed = tm.elapsed().as_micros();
                Config::update_latency(&host, elapsed as _);
            } else {
                Config::update_latency(&host, -1);
            }
        }));
    }
    join_all(futs).await;
    Config::reset_online();
}

pub fn test_rendezvous_server() {
    std::thread::spawn(test_rendezvous_server_);
}

pub fn refresh_rendezvous_server() {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    test_rendezvous_server();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    std::thread::spawn(|| {
        if crate::ipc::test_rendezvous_server().is_err() {
            test_rendezvous_server();
        }
    });
}

pub fn run_me<T: AsRef<std::ffi::OsStr>>(args: Vec<T>) -> std::io::Result<std::process::Child> {
    let cmd = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(cmd);
    #[cfg(windows)]
    let mut force_foreground = false;
    #[cfg(windows)]
    {
        let arg_strs = args
            .iter()
            .map(|x| x.as_ref().to_string_lossy())
            .collect::<Vec<_>>();
        if arg_strs == vec!["--install"] || arg_strs == &["--noinstall"] {
            cmd.env(crate::platform::SET_FOREGROUND_WINDOW, "1");
            force_foreground = true;
        }
    }
    let result = cmd.args(&args).spawn();
    match result.as_ref() {
        Ok(_child) =>
        {
            #[cfg(windows)]
            if force_foreground {
                unsafe { winapi::um::winuser::AllowSetForegroundWindow(_child.id() as u32) };
            }
        }
        Err(err) => log::error!("run_me: {err:?}"),
    }
    result
}

#[inline]
pub fn username() -> String {
    // fix bug of whoami
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return whoami::username().trim_end_matches('\0').to_owned();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return DEVICE_NAME.lock().unwrap().clone();
}

// Exactly the implementation of "whoami::hostname()".
// This wrapper is to suppress warnings.
#[inline(always)]
#[cfg(not(target_os = "ios"))]
pub fn whoami_hostname() -> String {
    let mut hostname = whoami::fallible::hostname().unwrap_or_else(|_| "localhost".to_string());
    hostname.make_ascii_lowercase();
    hostname
}

#[inline]
pub fn hostname() -> String {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        #[allow(unused_mut)]
        let mut name = whoami_hostname();
        // some time, there is .local, some time not, so remove it for osx
        #[cfg(target_os = "macos")]
        if name.ends_with(".local") {
            name = name.trim_end_matches(".local").to_owned();
        }
        name
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return DEVICE_NAME.lock().unwrap().clone();
}

#[inline]
pub fn get_sysinfo() -> serde_json::Value {
    use hbb_common::sysinfo::System;
    let mut system = System::new();
    system.refresh_memory();
    system.refresh_cpu();
    let memory_bytes = system.total_memory();
    let memory = (memory_bytes as f64 / 1024. / 1024. / 1024. * 100.).round() / 100.;
    let cpus = system.cpus();
    let cpu_name = cpus.first().map(|x| x.brand()).unwrap_or_default();
    let cpu_name = cpu_name.trim_end();
    let cpu_freq = cpus.first().map(|x| x.frequency()).unwrap_or_default();
    let cpu_freq = (cpu_freq as f64 / 1024. * 100.).round() / 100.;
    let cpu = if cpu_freq > 0. {
        format!("{}, {}GHz, ", cpu_name, cpu_freq)
    } else {
        "".to_owned() // android
    };
    let num_cpus = num_cpus::get();
    let num_pcpus = num_cpus::get_physical();
    let domain = std::env::var("USERDOMAIN")
        .or_else(|_| std::env::var("DOMAINNAME"))
        .unwrap_or_default();
    let mut os = system.distribution_id();
    os = format!("{} / {}", os, system.long_os_version().unwrap_or_default());
    #[cfg(windows)]
    {
        os = format!("{os} - {}", system.os_version().unwrap_or_default());
    }
    let hostname = hostname(); // sys.hostname() return localhost on android in my test
    let mut out = json!({
        "cpu": format!("{cpu}{num_cpus}/{num_pcpus} cores"),
        "cpu_name": cpu_name,
        "cpu_cores": num_cpus,
        "cpu_physical_cores": num_pcpus,
        "cpu_freq_ghz": cpu_freq,
        "memory_bytes": memory_bytes,
        "memory": format!("{memory}GB"),
        "architecture": std::env::consts::ARCH,
        "os": os,
        "hostname": hostname,
        "app_name": get_app_name(),
        "client_product": hbb_common::config::NEODESK_CLIENT_PRODUCT,
        "client": hbb_common::config::NEODESK_CLIENT_PRODUCT,
        "license": hbb_common::config::LICENSE_SPDX,
        "upstream_project": hbb_common::config::UPSTREAM_PROJECT_NAME,
        "upstream_repo": hbb_common::config::UPSTREAM_REPO_URL,
        "source_repo": hbb_common::config::FORK_REPO_URL,
    });
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if !domain.is_empty() {
        out["domain"] = json!(domain);
    }
    crate::hbbs_http::neodesk::merge_device_identity(&mut out);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let username = crate::platform::get_active_username();
        if !username.is_empty() && (!cfg!(windows) || username != "SYSTEM") {
            out["username"] = json!(username);
        }
    }
    out
}

#[inline]
pub fn check_port<T: std::string::ToString>(host: T, port: i32) -> String {
    hbb_common::socket_client::check_port(host, port)
}

#[inline]
pub fn increase_port<T: std::string::ToString>(host: T, offset: i32) -> String {
    hbb_common::socket_client::increase_port(host, offset)
}

/// The ID of a relay session comes from the network and goes on to the relay.
/// It is a key to pair two sides, so its form is left open.
pub fn check_relay_uuid(uuid: &str) -> ResultType<()> {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    if uuid.is_empty() || uuid.len() > 128 || !uuid.bytes().all(ok) {
        bail!("invalid relay session ID ({} bytes)", uuid.len());
    }
    Ok(())
}

pub const POSTFIX_SERVICE: &'static str = "_service";

#[inline]
pub fn is_control_key(evt: &KeyEvent, key: &ControlKey) -> bool {
    if let Some(key_event::Union::ControlKey(ck)) = evt.union {
        ck.value() == key.value()
    } else {
        false
    }
}

#[inline]
pub fn is_modifier(evt: &KeyEvent) -> bool {
    if let Some(key_event::Union::ControlKey(ck)) = evt.union {
        let v = ck.value();
        v == ControlKey::Alt.value()
            || v == ControlKey::Shift.value()
            || v == ControlKey::Control.value()
            || v == ControlKey::Meta.value()
            || v == ControlKey::RAlt.value()
            || v == ControlKey::RShift.value()
            || v == ControlKey::RControl.value()
            || v == ControlKey::RWin.value()
    } else {
        false
    }
}

/// The plain NeoDesk Desktop build, the one desktop-v* releases update.
/// The Companion, quick support and branded builds (another app name from a
/// custom client config) come from elsewhere and get no update checks. A
/// custom config of a server from before the rename may still name the
/// plain build NeoDesk Client.
pub fn is_neodesk_client_build() -> bool {
    matches!(get_app_name().as_str(), "NeoDesk Desktop" | "NeoDesk Client")
        && !config::is_incoming_only()
        && !is_generic_support_client()
        && EMBEDDED_SUPPORT_CONFIG_B64.map_or(true, |config| config.trim().is_empty())
}

/// Looks for a new release in the background when updates are checked at
/// start (the default), and tells the window when there is one.
pub fn check_software_update() {
    if !is_neodesk_client_build() {
        clear_software_update_url();
        return;
    }
    let opt = LocalConfig::get_option(keys::OPTION_ENABLE_CHECK_UPDATE);
    if config::option2bool(keys::OPTION_ENABLE_CHECK_UPDATE, &opt) {
        std::thread::spawn(move || hbb_common::allow_err!(do_check_software_update()));
    }
}

/// The display version of a stable release id (v1.4.6 is 1.4.6), for the
/// signed offline update metadata on macOS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn display_version_from_release_id(release_id: &str) -> ResultType<String> {
    let display_version = release_id.strip_prefix('v').unwrap_or(release_id);
    let segments = display_version.split('.').collect::<Vec<_>>();
    if segments.len() != 3
        || segments.iter().any(|segment| {
            segment.is_empty()
                || !segment.chars().all(|c| c.is_ascii_digit())
                || segment.parse::<u16>().is_err()
        })
    {
        bail!("Release id is not a stable display version: {}", release_id);
    }
    if hbb_common::get_version_number(display_version) <= 0 {
        bail!("Release id has invalid display version: {}", release_id);
    }
    Ok(display_version.to_owned())
}

fn clear_software_update_url() {
    let mut update_url = SOFTWARE_UPDATE_URL.lock().unwrap();
    *update_url = String::new();
}

/// Checks the NeoDesk Desktop releases for a newer version on this
/// computer's update channel and sets [`SOFTWARE_UPDATE_URL`] to its release
/// page, or clears it. The window hears about a new one through the
/// check_software_update_finish event.
pub fn do_check_software_update() -> hbb_common::ResultType<()> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let release = crate::updater::check_for_new_release()?;
        #[cfg(feature = "flutter")]
        if let Some(release) = &release {
            let url = release.page_url();
            let mut m = HashMap::new();
            m.insert("name", "check_software_update_finish");
            m.insert("url", url.as_str());
            m.insert("version", release.version.as_str());
            if let Ok(data) = serde_json::to_string(&m) {
                let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, data);
            }
        }
        let _ = release;
        Ok(())
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        clear_software_update_url();
        Ok(())
    }
}

#[inline]
pub fn get_app_name() -> String {
    hbb_common::config::APP_NAME.read().unwrap().clone()
}

/// Executable / process stem (`neodesk`), not the display name.
#[inline]
pub fn get_exe_name() -> String {
    hbb_common::config::EXE_NAME.to_owned()
}

#[inline]
pub fn is_rustdesk() -> bool {
    hbb_common::config::APP_NAME.read().unwrap().eq("RustDesk")
}

#[inline]
pub fn get_uri_prefix() -> String {
    format!("{}://", hbb_common::config::URI_SCHEME)
}

/// Byte length of a supported link prefix (`neodesk://` or legacy `rustdesk://`).
/// The scheme is compared case-insensitively.
pub fn uni_link_prefix_len(arg: &str) -> Option<usize> {
    let bytes = arg.as_bytes();
    for scheme in [
        hbb_common::config::URI_SCHEME,
        hbb_common::config::LEGACY_URI_SCHEME,
    ] {
        let prefix_len = scheme.len() + 3;
        if bytes.len() >= prefix_len
            && bytes[..scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
            && &bytes[scheme.len()..prefix_len] == b"://"
        {
            return Some(prefix_len);
        }
    }
    None
}

#[inline]
pub fn is_supported_uni_link(arg: &str) -> bool {
    uni_link_prefix_len(arg).is_some()
}

#[cfg(target_os = "macos")]
pub fn get_full_name() -> String {
    // The Companion's launchd jobs have names of their own (neodesk#812)
    let name = crate::platform::macos::job_stem();
    format!("{}.{}", hbb_common::config::ORG.read().unwrap(), name)
}

pub fn is_setup(name: &str) -> bool {
    !config::is_disable_installation() && name.to_lowercase().ends_with("install.exe")
}

pub fn get_custom_rendezvous_server(custom: String) -> String {
    #[cfg(windows)]
    if let Ok(lic) = crate::platform::windows::get_license_from_exe_name() {
        if !lic.host.is_empty() {
            return lic.host.clone();
        }
    }
    if !custom.is_empty() {
        return custom;
    }
    if !config::PROD_RENDEZVOUS_SERVER.read().unwrap().is_empty() {
        return config::PROD_RENDEZVOUS_SERVER.read().unwrap().clone();
    }
    "".to_owned()
}

/// Runs `future` on a new runtime of this thread; None, with a line in the log
/// that names `what`, when there is none.
pub(crate) fn block_on<F: std::future::Future>(what: &str, future: F) -> Option<F::Output> {
    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => Some(runtime.block_on(future)),
        Err(err) => {
            log::error!("{what}: no runtime: {err}");
            None
        }
    }
}

#[inline]
pub fn get_api_server(api: String, custom: String) -> String {
    if Config::no_register_device() {
        return "".to_owned();
    }
    // The port stays as the admin gave it, also :21114 with https: the
    // server can speak TLS on its API port (TLS_API)
    let mut res = get_api_server_(api, custom);
    if res.ends_with('/') {
        res.pop();
    }
    res
}

fn get_api_server_(api: String, custom: String) -> String {
    #[cfg(windows)]
    if let Ok(lic) = crate::platform::windows::get_license_from_exe_name() {
        if !lic.api.is_empty() {
            return lic.api.clone();
        }
    }
    if !api.is_empty() {
        return api.to_owned();
    }
    let s0 = get_custom_rendezvous_server(custom);
        if !s0.is_empty() {
        return api_server_of_id_server(&s0);
    }
    // NeoDesk: never fall back to public admin.rustdesk.com
    "".to_owned()
}

/// The API port of a NeoDesk server, the same whatever the ID server's port.
pub const NEODESK_API_PORT: i32 = 21121;

/// The API next to the ID server `id_server` (host or host:port) when no API
/// server is set: plain http on [`NEODESK_API_PORT`].
pub fn api_server_of_id_server(id_server: &str) -> String {
    let host = hbb_common::socket_client::split_host_port(id_server)
        .map(|(host, _)| host)
        .unwrap_or_else(|| id_server.to_owned());
    // An IPv6 address without a port comes without brackets
    let host = if hbb_common::is_ipv6_str(&host) { format!("[{host}]") } else { host };
    format!("http://{host}:{NEODESK_API_PORT}")
}

#[inline]
pub fn is_public(url: &str) -> bool {
    let parsed = url::Url::parse(url)
        .ok()
        .filter(|parsed| parsed.has_host())
        .or_else(|| url::Url::parse(&format!("http://{url}")).ok());
    let Some(host) = parsed.as_ref().and_then(url::Url::host_str) else {
        return false;
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    host == "rustdesk.com" || host.ends_with(".rustdesk.com")
}

pub fn get_udp_punch_enabled() -> bool {
    config::option2bool(
        keys::OPTION_ENABLE_UDP_PUNCH,
        &get_local_option(keys::OPTION_ENABLE_UDP_PUNCH),
    )
}

pub fn get_ipv6_punch_enabled() -> bool {
    config::option2bool(
        keys::OPTION_ENABLE_IPV6_PUNCH,
        &get_local_option(keys::OPTION_ENABLE_IPV6_PUNCH),
    )
}

/// Whether connections go out without a proxy and without WebSocket.
pub fn is_direct_network() -> bool {
    Config::get_socks().is_none() && !config::use_ws()
}

/// Whether this app offers its IPv6 address when it connects to a device.
/// The called side answers an offer whatever its own IPv6 option says, so
/// looking the address up asks only [`is_direct_network`].
pub fn should_offer_ipv6() -> bool {
    get_ipv6_punch_enabled() && is_direct_network()
}

pub fn get_local_option(key: &str) -> String {
    let v = LocalConfig::get_option(key);
    if key == keys::OPTION_ENABLE_UDP_PUNCH || key == keys::OPTION_ENABLE_IPV6_PUNCH {
        if v.is_empty() {
            if !is_public(&Config::get_rendezvous_server()) {
                return "N".to_owned();
            }
        }
    }
    v
}

pub fn get_audit_server(api: String, custom: String, typ: String) -> String {
    get_custom_api_endpoint(api, custom, &format!("audit/{}", typ))
}

/// `<api server>/api/<path>`, or empty when no custom api server is configured.
pub fn get_custom_api_endpoint(api: String, custom: String, path: &str) -> String {
    let url = get_api_server(api, custom);
    if url.is_empty() || is_public(&url) {
        return "".to_owned();
    }
    format!("{}/api/{}", url, path)
}

/// Check if we should use raw TCP proxy for API calls.
/// Returns true if USE_RAW_TCP_FOR_API builtin option is "Y", WebSocket is off,
/// and the target URL belongs to the configured non-public API host.
#[inline]
fn should_use_raw_tcp_for_api(url: &str) -> bool {
    get_builtin_option(keys::OPTION_USE_RAW_TCP_FOR_API) == "Y"
        && !use_ws()
        && is_tcp_proxy_api_target(url)
}

/// Check if we can attempt raw TCP proxy fallback for this target URL.
#[inline]
fn can_fallback_to_raw_tcp(url: &str) -> bool {
    !use_ws() && is_tcp_proxy_api_target(url)
}

#[inline]
fn should_use_tcp_proxy_for_api_url(url: &str, api_url: &str) -> bool {
    if api_url.is_empty() || is_public(api_url) {
        return false;
    }

    let target_host = url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.to_ascii_lowercase()));
    let api_host = url::Url::parse(api_url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|host| host.to_ascii_lowercase()));

    matches!((target_host, api_host), (Some(target), Some(api)) if target == api)
}

#[inline]
fn is_tcp_proxy_api_target(url: &str) -> bool {
    should_use_tcp_proxy_for_api_url(url, &ui_get_api_server())
}

fn tcp_proxy_log_target(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .map(|parsed| {
            let mut redacted = format!("{}://", parsed.scheme());
            let Some(host) = parsed.host() else {
                return "<invalid-url>".to_owned();
            };
            redacted.push_str(&host.to_string());
            if let Some(port) = parsed.port() {
                redacted.push(':');
                redacted.push_str(&port.to_string());
            }
            redacted.push_str(parsed.path());
            redacted
        })
        .unwrap_or_else(|| "<invalid-url>".to_owned())
}

fn api_error_for_log(url: &str, detail: impl std::fmt::Display) -> String {
    // Polling URLs carry the login code, and proxy errors can echo credentials.
    // When the initial POST hits reqwest's redirect limit, the error includes the
    // last visited URL. Its query string may contain a login ticket.
    // https://docs.rs/reqwest/0.12.28/src/reqwest/redirect.rs.html#332
    if url::Url::parse(url).is_ok_and(|url| {
        url.path().ends_with("/api/oidc/auth") || url.path().ends_with("/api/oidc/auth-query")
    }) {
        "OIDC error details omitted".to_owned()
    } else {
        detail.to_string()
    }
}

#[inline]
fn get_tcp_proxy_addr() -> String {
    check_port(Config::get_rendezvous_server(), RENDEZVOUS_PORT)
}

/// Send an HTTP request via the rendezvous server's TCP proxy using protobuf.
/// Connects with `connect_tcp` + `secure_tcp`, sends `HttpProxyRequest`,
/// receives `HttpProxyResponse`.
///
/// The entire operation (connect + handshake + send + receive) is wrapped in
/// an overall timeout of `CONNECT_TIMEOUT + READ_TIMEOUT` so that a stall at
/// any stage cannot block the caller indefinitely.
async fn tcp_proxy_request(
    method: &str,
    url: &str,
    body: &[u8],
    headers: Vec<HeaderEntry>,
) -> ResultType<HttpProxyResponse> {
    let tcp_addr = get_tcp_proxy_addr();
    if tcp_addr.is_empty() {
        bail!("No rendezvous server configured for TCP proxy");
    }

    let parsed = url::Url::parse(url)?;
    // The window knows the address from the settings it shows, the server
    // process from its own
    let whole = path_on_api_server(&parsed, "");
    let path = [ui_get_api_server(), configured_api_server()]
        .iter()
        .map(|api| path_on_api_server(&parsed, api))
        .find(|path| *path != whole)
        .unwrap_or(whole);

    log::debug!(
        "Sending {} {} via TCP proxy to {}",
        method,
        parsed.path(),
        tcp_addr
    );

    let overall_timeout = CONNECT_TIMEOUT + READ_TIMEOUT;
    timeout(overall_timeout, async {
        let mut conn = socket_client::connect_tcp(&*tcp_addr, CONNECT_TIMEOUT).await?;
        let key = crate::get_key(true).await;
        secure_tcp_silent(&mut conn, &key).await?;

        let mut req = HttpProxyRequest::new();
        req.method = method.to_uppercase();
        req.path = path;
        req.headers = headers.into();
        req.body = Bytes::from(body.to_vec());

        let mut msg_out = RendezvousMessage::new();
        msg_out.set_http_proxy_request(req);
        conn.send(&msg_out).await?;

        match conn.next().await {
            Some(Ok(bytes)) => {
                let msg_in = RendezvousMessage::parse_from_bytes(&bytes)?;
                match msg_in.union {
                    Some(rendezvous_message::Union::HttpProxyResponse(resp)) => Ok(resp),
                    _ => bail!("Unexpected response from TCP proxy"),
                }
            }
            Some(Err(e)) => bail!("TCP proxy read error: {}", e),
            None => bail!("TCP proxy connection closed without response"),
        }
    })
    .await?
}

/// The headers of a post_request header text: one "Key: Value" per line.
fn simple_header_lines(header: &str) -> impl Iterator<Item = (&str, &str)> {
    header.lines().filter_map(|line| line.split_once(": "))
}

/// Build HeaderEntry list from "Key: Value" style header string (used by post_request).
/// If the caller supplies a Content-Type header it overrides the default `application/json`.
fn parse_simple_header(header: &str) -> Vec<HeaderEntry> {
    let mut entries = Vec::new();
    let mut has_content_type = false;
    for (name, value) in simple_header_lines(header) {
        if name.eq_ignore_ascii_case("Content-Type") {
            has_content_type = true;
        }
        entries.push(HeaderEntry {
            name: name.into(),
            value: value.into(),
            ..Default::default()
        });
    }
    if !has_content_type {
        entries.insert(
            0,
            HeaderEntry {
                name: "Content-Type".into(),
                value: "application/json".into(),
                ..Default::default()
            },
        );
    }
    entries
}

/// POST request via TCP proxy.
async fn post_request_via_tcp_proxy(url: &str, body: &str, header: &str) -> ResultType<String> {
    let headers = parse_simple_header(header);
    let resp = tcp_proxy_request("POST", url, body.as_bytes(), headers).await?;
    if !resp.error.is_empty() {
        bail!("TCP proxy error: {}", resp.error);
    }
    Ok(String::from_utf8_lossy(&resp.body).to_string())
}

fn http_proxy_response_to_json(resp: HttpProxyResponse) -> ResultType<String> {
    if !resp.error.is_empty() {
        bail!("TCP proxy error: {}", resp.error);
    }

    let mut response_headers = Map::new();
    for entry in resp.headers.iter() {
        response_headers.insert(entry.name.to_lowercase(), json!(entry.value));
    }

    let mut result = Map::new();
    result.insert("status_code".to_string(), json!(resp.status));
    result.insert("headers".to_string(), Value::Object(response_headers));
    result.insert(
        "body".to_string(),
        json!(String::from_utf8_lossy(&resp.body)),
    );

    serde_json::to_string(&result).map_err(|e| anyhow!("Failed to serialize response: {}", e))
}

fn parse_json_header_entries(header: &str) -> ResultType<Vec<HeaderEntry>> {
    let v: Value = serde_json::from_str(header)?;
    if let Value::Object(obj) = v {
        Ok(obj
            .iter()
            .map(|(key, value)| HeaderEntry {
                name: key.clone(),
                value: value.as_str().unwrap_or_default().into(),
                ..Default::default()
            })
            .collect())
    } else {
        Err(anyhow!("HTTP header information parsing failed!"))
    }
}

/// Whether a failed request to `url` is tried again with another TLS
/// setting. A plain http URL has no TLS to change.
fn tries_other_tls(url: &str) -> bool {
    !url.trim_start().to_ascii_lowercase().starts_with("http://")
}

/// Returns (status_code, body_text). Separating status so the wrapper can decide on fallback.
async fn post_request_http(url: &str, body: &str, header: &str) -> ResultType<(u16, String)> {
    let proxy_conf = Config::get_socks();
    let tls_url = get_url_for_tls(url, &proxy_conf);
    let tls_type = get_cached_tls_type(tls_url);
    let danger_accept_invalid_cert = get_cached_tls_accept_invalid_cert(tls_url);
    let response = post_request_(
        url,
        tls_url,
        body.to_owned(),
        header,
        tls_type,
        danger_accept_invalid_cert,
        danger_accept_invalid_cert,
    )
    .await?;
    let status = response.status().as_u16();
    let text = response.text().await?;
    Ok((status, text))
}

/// Try `http_fn` first; on connection failure or 5xx, fall back to `tcp_fn`
/// if the URL is eligible. 4xx responses are returned as-is.
async fn with_tcp_proxy_fallback<HttpFut, TcpFut>(
    url: &str,
    method: &str,
    http_fn: HttpFut,
    tcp_fn: TcpFut,
) -> ResultType<String>
where
    HttpFut: Future<Output = ResultType<(u16, String)>>,
    TcpFut: Future<Output = ResultType<String>>,
{
    if should_use_raw_tcp_for_api(url) {
        return tcp_fn.await;
    }
    // The API server did not answer over HTTP a moment ago and the TCP
    // proxy did: ask the proxy first
    if can_fallback_to_raw_tcp(url) && unreachable_over_http(url) {
        match tcp_fn.await {
            Ok(resp) => return Ok(resp),
            Err(tcp_err) => {
                log::warn!("TCP proxy failed, trying HTTP again: {:?}", tcp_err);
                forget_unreachable_over_http();
                return http_fn.await.map(|(_status, text)| text);
            }
        }
    }

    let http_result = http_fn.await;
    let should_fallback = match &http_result {
        Err(_) => true,
        Ok((status, _)) => *status >= 500,
    };

    if should_fallback && can_fallback_to_raw_tcp(url) {
        log::warn!(
            "HTTP {} to {} failed or 5xx (result: {:?}), trying TCP proxy fallback",
            method,
            tcp_proxy_log_target(url),
            http_result
                .as_ref()
                .map(|(s, _)| *s)
                .map_err(|e| api_error_for_log(url, e)),
        );
        match tcp_fn.await {
            Ok(resp) => {
                if http_result.is_err() {
                    note_unreachable_over_http(url);
                }
                return Ok(resp);
            }
            Err(tcp_err) => {
                log::warn!(
                    "TCP proxy fallback also failed: {}",
                    api_error_for_log(url, format_args!("{tcp_err:?}"))
                );
            }
        }
    }

    http_result.map(|(_status, text)| text)
}

/// How long the calls to an API server that did not answer over HTTP go to
/// the TCP proxy first.
const UNREACHABLE_OVER_HTTP_FOR: std::time::Duration = std::time::Duration::from_secs(600);

lazy_static::lazy_static! {
    /// The API server (scheme, host and port) that did not answer over HTTP
    /// while the TCP proxy did, and when.
    static ref UNREACHABLE_OVER_HTTP: Mutex<Option<(String, Instant)>> = Mutex::new(None);
}

/// Scheme, host and port of `url`.
fn api_origin(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    Some(format!(
        "{}://{}:{}",
        parsed.scheme(),
        parsed.host_str()?,
        parsed.port_or_known_default()?
    ))
}

/// Whether the API server of `url` did not answer over HTTP within the last
/// [`UNREACHABLE_OVER_HTTP_FOR`] while the TCP proxy did. A server whose API
/// port is closed (RustDesk Server Pro without an API server set) otherwise
/// costs every call the HTTP timeout.
fn unreachable_over_http(url: &str) -> bool {
    let Some(origin) = api_origin(url) else {
        return false;
    };
    UNREACHABLE_OVER_HTTP
        .lock()
        .unwrap()
        .as_ref()
        .map_or(false, |(noted, at)| {
            *noted == origin && at.elapsed() < UNREACHABLE_OVER_HTTP_FOR
        })
}

fn note_unreachable_over_http(url: &str) {
    if let Some(origin) = api_origin(url) {
        *UNREACHABLE_OVER_HTTP.lock().unwrap() = Some((origin, Instant::now()));
    }
}

fn forget_unreachable_over_http() {
    *UNREACHABLE_OVER_HTTP.lock().unwrap() = None;
}

/// The path and query of `url` after the API address `api`, None for a URL
/// elsewhere. Compared parsed: the window's URLs have the host in lower case
/// and no default port, whatever the settings say.
#[cfg(not(target_os = "ios"))]
fn path_after_api_server<'a>(url: &'a url::Url, api: &str) -> Option<&'a str> {
    let api = url::Url::parse(api).ok()?;
    if url.scheme() != api.scheme()
        || url.host_str() != api.host_str()
        || url.port_or_known_default() != api.port_or_known_default()
    {
        return None;
    }
    url[url::Position::BeforePath..url::Position::AfterQuery]
        .strip_prefix(api.path().trim_end_matches('/'))
        .filter(|rest| rest.starts_with('/'))
}

/// Whether a call to `url` goes to the API server of the settings and is one
/// that is sealed.
#[cfg(not(target_os = "ios"))]
fn neodesk_api_url(url: &str) -> bool {
    is_sealed_api_url(url, &configured_api_server())
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn is_sealed_api_url(url: &str, api: &str) -> bool {
    let on_server = url::Url::parse(url).map_or(false, |parsed| {
        path_after_api_server(&parsed, api).map_or(false, |path| path.contains("/api/"))
    });
    if !on_server {
        return false;
    }
    ![
        "/api/telemetry/key",
        "/api/health",
        "/api/branding",
        "/api/server-key",
        "/api/software",
        "/api/login",
        "/api/login-options",
        "/api/logout",
        "/api/currentUser",
        "/api/ab",
        "/api/oidc/",
        "/api/devices/register",
        "/api/devices/deploy",
        "/api/heartbeat",
        "/api/sysinfo",
        "/api/sysinfo_ver",
    ]
    .iter()
    .any(|suffix| url.contains(suffix))
}

/// The API server this process's own settings name.
pub(crate) fn configured_api_server() -> String {
    get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    )
}

/// The path and query of `url` as the server's own API gets them: without the
/// path the API address has itself (https://example.com/client-api), which the
/// proxy or the console in front of the API takes away.
fn path_on_api_server(url: &url::Url, api: &str) -> String {
    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    url::Url::parse(api)
        .ok()
        .and_then(|api| path.strip_prefix(api.path().trim_end_matches('/')).map(str::to_owned))
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or_else(|| path.to_owned())
}

/// The path and query of `url` as the server's own API gets them, for a
/// sealed call's binding (telemetry_hybrid.rs). Errors when the url isn't a
/// path of the API.
#[cfg(not(target_os = "ios"))]
pub(crate) fn api_path(url: &str) -> ResultType<String> {
    let parsed = url::Url::parse(url)?;
    let path = path_on_api_server(&parsed, &configured_api_server());
    if !path.starts_with("/api/") {
        bail!("not a path of the API: {}", parsed.path());
    }
    Ok(path)
}

/// The API call `method` `url` with `headers` as the server sees it, which a
/// request sealed in format 2 is bound to (telemetry_hybrid.rs). The path is
/// what reqwest and the TCP proxy send: the parsed URL's, not the text of the
/// caller ([`path_on_api_server`]).
#[cfg(not(target_os = "ios"))]
fn sealed_call(
    url: &str,
    method: &str,
    headers: &[HeaderEntry],
) -> ResultType<crate::telemetry_hybrid::Call> {
    let parsed = url::Url::parse(url)?;
    let path = path_on_api_server(&parsed, &configured_api_server());
    if !path.starts_with("/api/") {
        bail!("not a path of the API: {}", parsed.path());
    }
    let authorization = headers
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case("authorization"))
        .map(|entry| entry.value.trim().to_owned())
        .unwrap_or_default();
    Ok(crate::telemetry_hybrid::Call {
        method: method.to_uppercase(),
        path,
        authorization,
        channel: crate::telemetry_hybrid::Channel::App,
    })
}

/// What an answer without an envelope means for a request that was sealed.
/// In format 1 it is passed on as before. In format 2 it is no answer of the
/// server: nobody signed it, so the call failed and the key is fetched again.
/// `Ok(true)` says to send the request once more, which is only right when the
/// server says that it didn't run it.
#[cfg(not(target_os = "ios"))]
fn unsealed_answer(body: &str, reply: &ReplyKey) -> ResultType<bool> {
    if crate::hbbs_http::neodesk::refetch_telemetry_key_if_gone(body) {
        return Ok(true);
    }
    if matches!(reply, ReplyKey::OneTime(_)) {
        crate::hbbs_http::neodesk::refetch_telemetry_key("a sealed request got an unsealed answer");
        bail!("the server did not take the request: {}", body.chars().take(200).collect::<String>());
    }
    Ok(false)
}

#[cfg(not(target_os = "ios"))]
async fn secure_neodesk_post(
    url: &str,
    body: &str,
    header: &str,
) -> ResultType<(String, String, ReplyKey)> {
    if body.trim().is_empty()
        || body.contains("\"neodesk_envelope\"")
        || url.ends_with("/api/telemetry/key")
        || url.ends_with("/api/heartbeat")
        || url.ends_with("/api/sysinfo")
        || url.ends_with("/api/sysinfo_ver")
    {
        return Ok((body.to_owned(), header.to_owned(), ReplyKey::Lasting));
    }
    let payload: Value = serde_json::from_str(body)?;
    if !payload.is_object() {
        return Ok((body.to_owned(), header.to_owned(), ReplyKey::Lasting));
    }
    // A server without a telemetry key is not a NeoDesk server: plain
    let Some(key) = crate::hbbs_http::neodesk::telemetry_server_key().await?
    else {
        return Ok((body.to_owned(), header.to_owned(), ReplyKey::Lasting));
    };
    if !seals_neodesk_requests() {
        bail!("only the device's server process sends sealed POST requests");
    }
    let call = sealed_call(url, "POST", &parse_simple_header(header))?;
    let sealed = crate::telemetry::seal_payload(&payload, &key, &Config::get_id(), &call)
        .map_err(|err| anyhow!("NeoDesk request encryption failed: {err}"))?;
    let secure_body = json!({"neodesk_envelope": sealed.envelope}).to_string();
    let secure_header = if header.is_empty() {
        format!(
            "X-NeoDesk-Envelope: 1\nX-NeoDesk-Device: {}",
            Config::get_id()
        )
    } else {
        format!(
            "{header}\nX-NeoDesk-Envelope: 1\nX-NeoDesk-Device: {}",
            Config::get_id()
        )
    };
    Ok((secure_body, secure_header, sealed.reply))
}

/// The content of the answer to a sealed request, None when the request has to
/// go out once more ([`unsealed_answer`]).
#[cfg(not(target_os = "ios"))]
fn unwrap_neodesk_response(body: String, reply: &ReplyKey) -> ResultType<Option<String>> {
    let value = serde_json::from_str::<Value>(&body).unwrap_or_default();
    let Some(envelope) = value.get("neodesk_envelope") else {
        return Ok((!unsealed_answer(&body, reply)?).then_some(body));
    };
    Ok(Some(open_neodesk_answer(envelope, reply)?.1))
}

/// The HTTP status and the body inside a sealed answer. Status 0 stands for an
/// answer that has none.
#[cfg(not(target_os = "ios"))]
fn open_neodesk_answer(envelope: &Value, reply: &ReplyKey) -> ResultType<(u16, String)> {
    let response = crate::telemetry::open_response(envelope, reply)
        .map_err(|err| anyhow!("NeoDesk response decryption failed: {err}"))?;
    if response
        .get("__neodesk_http")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let encoded = response
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("NeoDesk secure response body missing"))?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
        let status = response.get("status_code").and_then(Value::as_u64).unwrap_or_default();
        return Ok((status as u16, String::from_utf8_lossy(&bytes).to_string()));
    }
    Ok((0, serde_json::to_string(&response)?))
}

/// What became of a [`post_sealed_record`].
#[derive(Debug)]
pub enum SealedPost {
    /// The server's own HTTP status and answer: from inside an envelope, or
    /// from a server that has no key.
    Answer(u16, String),
    /// The server had no way to read it, which says nothing about the content:
    /// its key is refused or can't be had, or it turned the envelope away. It
    /// does that when it doesn't know the device's key (the enrollment waits,
    /// or the key changed) and when a request with a higher number was faster.
    NotOpened(String),
    /// The limits in front of the server take no more just now.
    Busy(String),
    /// They take nothing of this size.
    TooLarge(String),
    /// Nothing was sent: the URL isn't one of the API server of the settings.
    OtherServer,
    /// Nothing was sent: the server has no key, and the record goes sealed or
    /// not at all.
    OnlySealed,
    /// Nothing was sent: the server doesn't take the time of so old a record,
    /// and would store it as newer than it is.
    TooOld,
    /// Nobody answered, or a proxy said that nobody is behind it.
    Unreachable(String),
    Failed(String),
}

/// `record` as a server without a key gets it: without where a tunnel leads
/// and how much it was used, which go out sealed or not at all.
#[cfg(not(target_os = "ios"))]
fn in_the_clear(record: &Value) -> Value {
    let mut record = record.clone();
    if let Some(fields) = record.as_object_mut() {
        fields.remove("target");
        fields.remove("connections");
    }
    record
}

/// POST an audit record to the NeoDesk API at `url`, sealed and in its turn
/// (hbbs_http/sealed_turn.rs), and as it is only to a server that has no key
/// ([`crate::hbbs_http::neodesk::telemetry_server_key`]).
#[cfg(not(target_os = "ios"))]
pub async fn post_sealed_record(url: &str, record: &Value) -> SealedPost {
    use crate::hbbs_http::record_age::{self, Takes};
    if configured_api_server().is_empty() {
        return SealedPost::Unreachable("no server is set".to_owned());
    }
    if !neodesk_api_url(url) {
        return SealedPost::OtherServer;
    }
    for _ in 0..2 {
        let key = match crate::hbbs_http::neodesk::telemetry_server_key().await {
            Ok(key) => {
                let hybrid = key.as_ref().map(|key| key.hybrid.is_some());
                match record_age::takes(&configured_api_server(), record, hybrid) {
                    Takes::Yes => key,
                    Takes::TooOld => return SealedPost::TooOld,
                    Takes::NotKnown => {
                        return SealedPost::NotOpened(
                            "the server hasn't said yet how old a record it takes".to_owned(),
                        );
                    }
                }
            }
            Err(err) => return SealedPost::NotOpened(err.to_string()),
        };
        let key = match key {
            Some(key) => key,
            None if crate::server_rights_audit::is_report(record) => return SealedPost::OnlySealed,
            None => {
                return match post_request_with_status(url.to_owned(), in_the_clear(record).to_string(), "").await {
                    Ok((status, text)) => SealedPost::Answer(status, text),
                    Err(err) => SealedPost::Unreachable(err.to_string()),
                };
            }
        };
        let exchange = async {
            let id = Config::get_id();
            let call = sealed_call(url, "POST", &[])?;
            let sealed = crate::telemetry::seal_payload(record, &key, &id, &call)
                .map_err(|err| anyhow!("NeoDesk request encryption failed: {err}"))?;
            // With the ID beside the envelope the limits in front of the server
            // count per device and not per address
            let body = json!({"id": id, "neodesk_envelope": sealed.envelope}).to_string();
            let header = format!("X-NeoDesk-Envelope: 1\nX-NeoDesk-Device: {id}");
            let (status, text) = post_request_with_status(url.to_owned(), body, &header).await?;
            ResultType::<_>::Ok((status, text, sealed.reply))
        };
        let (status, text, reply) = match crate::hbbs_http::sealed_turn::one_record(exchange).await {
            Ok(answer) => answer,
            Err(err) => return SealedPost::Unreachable(err.to_string()),
        };
        let answer = serde_json::from_str::<Value>(&text).unwrap_or_default();
        if let Some(envelope) = answer.get("neodesk_envelope") {
            return match open_neodesk_answer(envelope, &reply) {
                Ok((0, _)) => SealedPost::Failed("a sealed answer without a status".to_owned()),
                Ok((status, text)) => SealedPost::Answer(status, text),
                Err(err) => SealedPost::Failed(err.to_string()),
            };
        }
        // The server renewed its key: the next round fetches it
        if crate::hbbs_http::neodesk::refetch_telemetry_key_if_gone(&text) {
            continue;
        }
        let told = format!("status {status}: {}", text.chars().take(128).collect::<String>());
        match unsealed_verdict(status, &answer) {
            Unsealed::Busy => return SealedPost::Busy(told),
            Unsealed::TooLarge => return SealedPost::TooLarge(told),
            Unsealed::Nobody => return SealedPost::Unreachable(told),
            verdict => {
                if matches!(reply, ReplyKey::OneTime(_)) {
                    crate::hbbs_http::neodesk::refetch_telemetry_key("a sealed record got an unsealed answer");
                }
                return if verdict == Unsealed::NotOpened {
                    SealedPost::NotOpened(told)
                } else {
                    SealedPost::Failed(told)
                };
            }
        }
    }
    SealedPost::NotOpened("the server has no key for it".to_owned())
}

#[derive(Debug, PartialEq)]
enum Unsealed {
    Busy,
    TooLarge,
    NotOpened,
    /// A proxy has no server behind it.
    Nobody,
    /// Whoever answered, it wasn't about the content.
    Other,
}

/// What an answer without an envelope says about a sealed request. Nobody
/// signed it, so it never counts as the server's word about the content: it
/// neither stores nor refuses anything.
#[cfg(not(target_os = "ios"))]
fn unsealed_verdict(status: u16, answer: &Value) -> Unsealed {
    match status {
        429 => Unsealed::Busy,
        413 => Unsealed::TooLarge,
        502..=504 => Unsealed::Nobody,
        401 if answer.get("error").and_then(Value::as_str) == Some("secure_envelope_rejected") => {
            Unsealed::NotOpened
        }
        _ => Unsealed::Other,
    }
}

/// POST request with raw TCP proxy support.
/// - If `USE_RAW_TCP_FOR_API` is "Y" and WS is off, goes directly through TCP proxy.
/// - Otherwise tries HTTP first; on connection failure or 5xx status,
///   falls back to TCP proxy if WS is off.
/// - 4xx responses are returned as-is (server is reachable, business logic error).
/// - If fallback also fails, returns the original HTTP result (text or error).
pub async fn post_request(url: String, body: String, header: &str) -> ResultType<String> {
    #[cfg(not(target_os = "ios"))]
    if neodesk_api_url(&url) {
        for _ in 0..2 {
            let exchange = async {
                let (body, header, reply) = secure_neodesk_post(&url, &body, header).await?;
                let response = with_tcp_proxy_fallback(
                    &url,
                    "POST",
                    post_request_http(&url, &body, &header),
                    post_request_via_tcp_proxy(&url, &body, &header),
                )
                .await?;
                ResultType::<_>::Ok((response, reply))
            };
            let (response, reply) = crate::hbbs_http::sealed_turn::in_turn(exchange).await?;
            if let Some(answer) = unwrap_neodesk_response(response, &reply)? {
                return Ok(answer);
            }
        }
        bail!("the server did not take the request, it has no key for it");
    }
    with_tcp_proxy_fallback(
        &url,
        "POST",
        post_request_http(&url, &body, header),
        post_request_via_tcp_proxy(&url, &body, header),
    )
    .await
}

/// POST request via TCP proxy, preserving the HTTP status code.
async fn post_request_via_tcp_proxy_status(
    url: &str,
    body: &str,
    header: &str,
) -> ResultType<(u16, String)> {
    let headers = parse_simple_header(header);
    let resp = tcp_proxy_request("POST", url, body.as_bytes(), headers).await?;
    if !resp.error.is_empty() {
        bail!("TCP proxy error: {}", resp.error);
    }
    Ok((
        resp.status as u16,
        String::from_utf8_lossy(&resp.body).to_string(),
    ))
}

/// Like `post_request`, but returns the HTTP status code so callers can tell
/// a server-side failure from success. Same fallback rules: on connection
/// failure or 5xx, retry once through the raw TCP proxy when eligible.
pub async fn post_request_with_status(
    url: String,
    body: String,
    header: &str,
) -> ResultType<(u16, String)> {
    if should_use_raw_tcp_for_api(&url) {
        return post_request_via_tcp_proxy_status(&url, &body, header).await;
    }
    if can_fallback_to_raw_tcp(&url) && unreachable_over_http(&url) {
        match post_request_via_tcp_proxy_status(&url, &body, header).await {
            Ok(resp) => return Ok(resp),
            Err(tcp_err) => {
                log::warn!("TCP proxy failed, trying HTTP again: {:?}", tcp_err);
                forget_unreachable_over_http();
                return post_request_http(&url, &body, header).await;
            }
        }
    }
    let http_result = post_request_http(&url, &body, header).await;
    let should_fallback = match &http_result {
        Err(_) => true,
        Ok((status, _)) => *status >= 500,
    };
    if should_fallback && can_fallback_to_raw_tcp(&url) {
        log::warn!(
            "HTTP POST to {} failed or 5xx (result: {:?}), trying TCP proxy fallback",
            tcp_proxy_log_target(&url),
            http_result
                .as_ref()
                .map(|(s, _)| *s)
                .map_err(|e| e.to_string()),
        );
        match post_request_via_tcp_proxy_status(&url, &body, header).await {
            Ok(resp) => {
                if http_result.is_err() {
                    note_unreachable_over_http(&url);
                }
                return Ok(resp);
            }
            Err(tcp_err) => {
                log::warn!("TCP proxy fallback also failed: {:?}", tcp_err);
            }
        }
    }
    http_result
}

#[async_recursion]
async fn post_request_(
    url: &str,
    tls_url: &str,
    body: String,
    header: &str,
    tls_type: Option<TlsType>,
    danger_accept_invalid_cert: Option<bool>,
    original_danger_accept_invalid_cert: Option<bool>,
) -> ResultType<reqwest::Response> {
    let mut req = create_http_client_async(
        tls_type.unwrap_or(TlsType::Rustls),
        danger_accept_invalid_cert.unwrap_or(false),
    )
    .post(url);
    for (name, value) in simple_header_lines(header) {
        req = req.header(name, value);
    }
    req = req.header("Content-Type", "application/json");
    let to = std::time::Duration::from_secs(12);
    if tls_type.is_some() && danger_accept_invalid_cert.is_some() {
        // This branch is used to reduce a `clone()` when both `tls_type` and
        // `danger_accept_invalid_cert` are cached.
        match req.body(body.clone()).timeout(to).send().await {
            Ok(resp) => {
                upsert_tls_cache(
                    tls_url,
                    tls_type.unwrap_or(TlsType::Rustls),
                    danger_accept_invalid_cert.unwrap_or(false),
                );
                Ok(resp)
            }
            Err(e) => Err(anyhow!("{:?}", e)),
        }
    } else {
        match req.body(body.clone()).timeout(to).send().await {
            Ok(resp) => {
                upsert_tls_cache(
                    tls_url,
                    tls_type.unwrap_or(TlsType::Rustls),
                    danger_accept_invalid_cert.unwrap_or(false),
                );
                Ok(resp)
            }
            Err(e) => {
                if (tls_type.is_none() || danger_accept_invalid_cert.is_none())
                    && e.is_request()
                    && tries_other_tls(url)
                {
                    if danger_accept_invalid_cert.is_none() {
                        log::warn!(
                            "HTTP request failed: {}, try again, danger accept invalid cert",
                            api_error_for_log(url, format_args!("{e:?}"))
                        );
                        post_request_(
                            url,
                            tls_url,
                            body,
                            header,
                            tls_type,
                            Some(true),
                            original_danger_accept_invalid_cert,
                        )
                        .await
                    } else {
                        log::warn!(
                            "HTTP request failed: {}, try again with native-tls",
                            api_error_for_log(url, format_args!("{e:?}"))
                        );
                        post_request_(
                            url,
                            tls_url,
                            body,
                            header,
                            Some(TlsType::NativeTls),
                            original_danger_accept_invalid_cert,
                            original_danger_accept_invalid_cert,
                        )
                        .await
                    }
                } else {
                    Err(anyhow!("{:?}", e))
                }
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn post_request_sync(url: String, body: String, header: &str) -> ResultType<String> {
    post_request(url, body, header).await
}

/// [`post_request_with_status`] for callers outside a runtime: the request
/// as it is, never sealed, with the answer's status.
#[tokio::main(flavor = "current_thread")]
pub async fn post_request_with_status_sync(
    url: String,
    body: String,
    header: &str,
) -> ResultType<(u16, String)> {
    post_request_with_status(url, body, header).await
}

#[async_recursion]
async fn get_http_response_async(
    url: &str,
    tls_url: &str,
    method: &str,
    body: Option<String>,
    header: &str,
    tls_type: Option<TlsType>,
    danger_accept_invalid_cert: Option<bool>,
    original_danger_accept_invalid_cert: Option<bool>,
) -> ResultType<reqwest::Response> {
    let http_client = create_http_client_async(
        tls_type.unwrap_or(TlsType::Rustls),
        danger_accept_invalid_cert.unwrap_or(false),
    );
    let normalized_method = method.to_ascii_lowercase();
    let mut http_client = match normalized_method.as_str() {
        "get" => http_client.get(url),
        "post" => http_client.post(url),
        "put" => http_client.put(url),
        "delete" => http_client.delete(url),
        _ => return Err(anyhow!("The HTTP request method is not supported!")),
    };
    for entry in parse_json_header_entries(header)? {
        http_client = http_client.header(entry.name, entry.value);
    }

    if tls_type.is_some() && danger_accept_invalid_cert.is_some() {
        if let Some(b) = body {
            http_client = http_client.body(b);
        }
        match http_client
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
        {
            Ok(resp) => {
                upsert_tls_cache(
                    tls_url,
                    tls_type.unwrap_or(TlsType::Rustls),
                    danger_accept_invalid_cert.unwrap_or(false),
                );
                Ok(resp)
            }
            Err(e) => Err(anyhow!("{:?}", e)),
        }
    } else {
        if let Some(b) = body.clone() {
            http_client = http_client.body(b);
        }

        match http_client
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
        {
            Ok(resp) => {
                upsert_tls_cache(
                    tls_url,
                    tls_type.unwrap_or(TlsType::Rustls),
                    danger_accept_invalid_cert.unwrap_or(false),
                );
                Ok(resp)
            }
            Err(e) => {
                if (tls_type.is_none() || danger_accept_invalid_cert.is_none())
                    && e.is_request()
                    && tries_other_tls(url)
                {
                    if danger_accept_invalid_cert.is_none() {
                        log::warn!(
                            "HTTP request failed: {}, try again, danger accept invalid cert",
                            api_error_for_log(url, format_args!("{e:?}"))
                        );
                        get_http_response_async(
                            url,
                            tls_url,
                            method,
                            body,
                            header,
                            tls_type,
                            Some(true),
                            original_danger_accept_invalid_cert,
                        )
                        .await
                    } else {
                        log::warn!(
                            "HTTP request failed: {}, try again with native-tls",
                            api_error_for_log(url, format_args!("{e:?}"))
                        );
                        get_http_response_async(
                            url,
                            tls_url,
                            method,
                            body,
                            header,
                            Some(TlsType::NativeTls),
                            original_danger_accept_invalid_cert,
                            original_danger_accept_invalid_cert,
                        )
                        .await
                    }
                } else {
                    Err(anyhow!("{:?}", e))
                }
            }
        }
    }
}

/// Returns (status_code, json_string) so the caller can inspect the status
/// without re-parsing the serialized JSON.
async fn http_request_http(
    url: &str,
    method: &str,
    body: Option<String>,
    header: &str,
) -> ResultType<(u16, String)> {
    let proxy_conf = Config::get_socks();
    let tls_url = get_url_for_tls(url, &proxy_conf);
    let tls_type = get_cached_tls_type(tls_url);
    let danger_accept_invalid_cert = get_cached_tls_accept_invalid_cert(tls_url);
    let response = get_http_response_async(
        url,
        tls_url,
        method,
        body,
        header,
        tls_type,
        danger_accept_invalid_cert,
        danger_accept_invalid_cert,
    )
    .await?;
    // Serialize response headers
    let mut response_headers = Map::new();
    for (key, value) in response.headers() {
        response_headers.insert(key.to_string(), json!(value.to_str().unwrap_or("")));
    }

    let status_code = response.status().as_u16();
    let response_body = response.text().await?;

    // Construct the JSON object
    let mut result = Map::new();
    result.insert("status_code".to_string(), json!(status_code));
    result.insert("headers".to_string(), Value::Object(response_headers));
    result.insert("body".to_string(), json!(response_body));

    // Convert map to JSON string
    let json_str = serde_json::to_string(&result)
        .map_err(|e| anyhow!("Failed to serialize response: {}", e))?;
    Ok((status_code, json_str))
}

/// HTTP request with raw TCP proxy support.
#[tokio::main(flavor = "current_thread")]
pub async fn http_request_sync(
    url: String,
    method: String,
    body: Option<String>,
    header: String,
) -> ResultType<String> {
    #[cfg(not(target_os = "ios"))]
    if neodesk_api_url(&url) {
        // A server without a telemetry key takes the call unsealed, from
        // any process
        if matches!(
            crate::hbbs_http::neodesk::telemetry_server_key().await,
            Ok(None)
        ) {
            return unsealed_http_request(&url, &method, body, &header).await;
        }
        if !seals_neodesk_requests() {
            return call_through_server_process(
                &url,
                &method,
                &header,
                |method, path, authorization| async move {
                    crate::ipc::sealed_call(&method, &path, &authorization).await
                },
            )
            .await;
        }
        return sealed_http_request(&url, &method, body, &header).await;
    }
    with_tcp_proxy_fallback(
        &url,
        &method,
        http_request_http(&url, &method, body.clone(), &header),
        http_request_via_tcp_proxy(&url, &method, body.as_deref(), &header),
    )
    .await
}

/// The API request as it is, for a server without a telemetry key (RustDesk
/// Server Pro): no envelope, no device headers.
async fn unsealed_http_request(
    url: &str,
    method: &str,
    body: Option<String>,
    header: &str,
) -> ResultType<String> {
    let header = if header.trim().is_empty() { "{}" } else { header };
    with_tcp_proxy_fallback(
        url,
        method,
        http_request_http(url, method, body.clone(), header),
        http_request_via_tcp_proxy(url, method, body.as_deref(), header),
    )
    .await
}

/// GET `url` on the API server without sealing: the status and the body.
pub(crate) async fn plain_api_get(url: &str) -> ResultType<(u16, String)> {
    let answer: Value = serde_json::from_str(&unsealed_http_request(url, "GET", None, "{}").await?)?;
    let status = answer
        .get("status_code")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("the answer has no status"))? as u16;
    let body = answer
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok((status, body))
}

/// Seals the NeoDesk API request with the device's key and sequence number,
/// sends it and opens the answer. In the process that seals only
/// ([`seals_neodesk_requests`]).
#[cfg(not(target_os = "ios"))]
async fn sealed_http_request(
    url: &str,
    method: &str,
    body: Option<String>,
    header: &str,
) -> ResultType<String> {
    for _ in 0..2 {
        if let Some(answer) = sealed_http_request_once(url, method, body.clone(), header).await? {
            return Ok(answer);
        }
    }
    bail!("the server did not take the request, it has no key for it");
}

#[cfg(not(target_os = "ios"))]
async fn sealed_http_request_once(
    url: &str,
    method: &str,
    body: Option<String>,
    header: &str,
) -> ResultType<Option<String>> {
    let payload = body
        .as_deref()
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}));
    let key = match crate::hbbs_http::neodesk::telemetry_server_key().await {
        Ok(Some(key)) => key,
        Ok(None) => return unsealed_http_request(url, method, body, header).await.map(Some),
        // The window says what to do about these
        Err(err) => {
            let Some(why) = err.downcast_ref::<NoKey>() else {
                return Err(err);
            };
            log::warn!("{method} {} not sent: {why}", tcp_proxy_log_target(url));
            return Ok(Some(no_key_response(why)));
        }
    };
    let entries = if header.trim().is_empty() { Vec::new() } else { parse_json_header_entries(header)? };
    let call = sealed_call(url, method, &entries)?;
    let mut headers: Map<String, Value> = if header.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(header)?
    };
    headers.insert("X-NeoDesk-Envelope".to_owned(), json!("1"));
    headers.insert("X-NeoDesk-Device".to_owned(), json!(Config::get_id()));
    let secure_header = serde_json::to_string(&headers)?;
    let exchange = async {
        let sealed = crate::telemetry::seal_payload(&payload, &key, &Config::get_id(), &call)
            .map_err(|err| anyhow!("NeoDesk request encryption failed: {err}"))?;
        let secure_body = json!({"neodesk_envelope": sealed.envelope}).to_string();
        let response = with_tcp_proxy_fallback(
            url,
            method,
            http_request_http(url, method, Some(secure_body.clone()), &secure_header),
            http_request_via_tcp_proxy(url, method, Some(&secure_body), &secure_header),
        )
        .await?;
        ResultType::<_>::Ok((response, sealed.reply))
    };
    let (response, reply) = crate::hbbs_http::sealed_turn::in_turn(exchange).await?;
    unwrap_neodesk_http_response(response, &reply)
}

/// A NeoDesk API call of a process that does not seal (the window of an
/// installed client, the window next to a running `--server`): `ask` has the
/// server process make it, for the calls it makes for others only
/// (hbbs_http/sealed_calls.rs). The answer reads as an HTTP answer; without a
/// server process to ask it is a 503 the Devices tab explains.
#[cfg(not(target_os = "ios"))]
async fn call_through_server_process<F, Fut>(
    url: &str,
    method: &str,
    header: &str,
    ask: F,
) -> ResultType<String>
where
    F: FnOnce(String, String, String) -> Fut,
    Fut: Future<Output = Option<Result<String, String>>>,
{
    use crate::hbbs_http::sealed_calls;
    let parsed = url::Url::parse(url)?;
    let Some(path) = path_after_api_server(&parsed, &configured_api_server())
        .filter(|path| sealed_calls::allows(method, path))
    else {
        bail!(
            "only the device's server process sends sealed requests like {method} {}",
            tcp_proxy_log_target(url)
        );
    };
    let authorization = parse_json_header_entries(header)
        .unwrap_or_default()
        .into_iter()
        .find(|entry| entry.name.eq_ignore_ascii_case("authorization"))
        .map(|entry| entry.value)
        .unwrap_or_default();
    match ask(method.to_owned(), path.to_owned(), authorization).await {
        Some(Ok(response)) => Ok(response),
        Some(Err(err)) => bail!("{err}"),
        None => Ok(sealed_calls::service_unavailable_response()),
    }
}

/// The server process's side of [`call_through_server_process`]: makes the
/// call `method` `path` on its own API server with the caller's account
/// token, when it is one the server process makes for others.
#[cfg(not(target_os = "ios"))]
pub(crate) async fn sealed_call_for_other_process(
    method: &str,
    path: &str,
    authorization: &str,
) -> Result<String, String> {
    use crate::hbbs_http::sealed_calls;
    if !sealed_calls::allows(method, path) {
        return Err("the server process makes no such call for another process".to_owned());
    }
    if !sealed_calls::authorization_ok(authorization) {
        return Err("the call needs an account token".to_owned());
    }
    if !seals_neodesk_requests() {
        return Err("this process does not seal requests".to_owned());
    }
    let api = configured_api_server();
    if api.is_empty() {
        return Err("no API server is set up".to_owned());
    }
    let url = format!("{}{path}", api.trim_end_matches('/'));
    let header = json!({ "Authorization": authorization }).to_string();
    sealed_http_request(&url, method, None, &header)
        .await
        .map_err(|err| err.to_string())
}

#[cfg(not(target_os = "ios"))]
fn unwrap_neodesk_http_response(response: String, reply: &ReplyKey) -> ResultType<Option<String>> {
    let mut outer: Value = serde_json::from_str(&response)?;
    let body = outer
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let envelope = serde_json::from_str::<Value>(body).unwrap_or_default();
    let Some(envelope) = envelope.get("neodesk_envelope") else {
        let status = outer.get("status_code").and_then(Value::as_u64).unwrap_or_default() as u16;
        // Two answers without content: the window tells the person what they
        // mean, and neither signs anybody out
        return Ok(match unsealed_verdict(status, &envelope) {
            Unsealed::Busy => Some(response),
            Unsealed::NotOpened => match unsealed_answer(body, reply) {
                Ok(true) => None,
                _ => Some(response),
            },
            _ => (!unsealed_answer(body, reply)?).then_some(response),
        });
    };
    let decrypted = crate::telemetry::open_response(envelope, reply)
        .map_err(|err| anyhow!("NeoDesk response decryption failed: {err}"))?;
    if decrypted
        .get("__neodesk_http")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        if let Some(status) = decrypted.get("status_code") {
            outer["status_code"] = status.clone();
        }
        if let Some(content_type) = decrypted.get("content_type") {
            if let Some(headers) = outer.get_mut("headers").and_then(Value::as_object_mut) {
                headers.insert("content-type".to_owned(), content_type.clone());
            }
        }
        let encoded = decrypted
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("NeoDesk secure response body missing"))?;
        outer["body"] = json!(String::from_utf8_lossy(
            &base64::engine::general_purpose::STANDARD.decode(encoded)?
        ));
        return Ok(Some(serde_json::to_string(&outer)?));
    }
    outer["body"] = json!(serde_json::to_string(&decrypted)?);
    Ok(Some(serde_json::to_string(&outer)?))
}

/// General HTTP request via TCP proxy. Header is a JSON string (used by http_request_sync).
/// Returns a JSON string with status_code, headers, body (same format as http_request_sync).
async fn http_request_via_tcp_proxy(
    url: &str,
    method: &str,
    body: Option<&str>,
    header: &str,
) -> ResultType<String> {
    let headers = parse_json_header_entries(header)?;
    let body_bytes = body.unwrap_or("").as_bytes();

    let resp = tcp_proxy_request(method, url, body_bytes, headers).await?;
    http_proxy_response_to_json(resp)
}

#[inline]
pub fn make_privacy_mode_msg_with_details(
    state: back_notification::PrivacyModeState,
    details: String,
    impl_key: String,
) -> Message {
    let mut misc = Misc::new();
    let mut back_notification = BackNotification {
        details,
        impl_key,
        ..Default::default()
    };
    back_notification.set_privacy_mode_state(state);
    misc.set_back_notification(back_notification);
    let mut msg_out = Message::new();
    msg_out.set_misc(misc);
    msg_out
}

#[inline]
pub fn make_privacy_mode_msg(
    state: back_notification::PrivacyModeState,
    impl_key: String,
) -> Message {
    make_privacy_mode_msg_with_details(state, "".to_owned(), impl_key)
}

pub fn is_keyboard_mode_supported(
    keyboard_mode: &KeyboardMode,
    version_number: i64,
    peer_platform: &str,
) -> bool {
    match keyboard_mode {
        KeyboardMode::Legacy => true,
        KeyboardMode::Map => {
            if peer_platform.to_lowercase() == crate::PLATFORM_ANDROID.to_lowercase() {
                false
            } else {
                version_number >= hbb_common::get_version_number("1.2.0")
            }
        }
        KeyboardMode::Translate => version_number >= hbb_common::get_version_number("1.2.0"),
        KeyboardMode::Auto => version_number >= hbb_common::get_version_number("1.2.0"),
    }
}

pub fn get_supported_keyboard_modes(version: i64, peer_platform: &str) -> Vec<KeyboardMode> {
    KeyboardMode::iter()
        .filter(|&mode| is_keyboard_mode_supported(mode, version, peer_platform))
        .map(|&mode| mode)
        .collect::<Vec<_>>()
}

#[cfg(any(test, all(feature = "flutter", not(any(target_os = "android", target_os = "ios")))))]
pub(crate) fn resolve_flutter_keyboard_mode(
    saved: KeyboardMode,
    flutter_source: bool,
    peer_version: i64,
    peer_platform: &str,
) -> KeyboardMode {
    if !flutter_source || matches!(saved, KeyboardMode::Map | KeyboardMode::Legacy) {
        return saved;
    }
    if is_keyboard_mode_supported(&KeyboardMode::Map, peer_version, peer_platform) {
        KeyboardMode::Map
    } else {
        KeyboardMode::Legacy
    }
}

#[test]
fn flutter_input_uses_a_supported_mode_without_changing_the_saved_mode() {
    let version = hbb_common::get_version_number("1.2.0");
    let saved = KeyboardMode::Translate;
    assert_eq!(
        resolve_flutter_keyboard_mode(saved, true, version, "Windows"),
        KeyboardMode::Map
    );
    assert_eq!(
        resolve_flutter_keyboard_mode(saved, false, version, "Windows"),
        saved
    );
    assert_eq!(
        resolve_flutter_keyboard_mode(KeyboardMode::Legacy, true, version, "Windows"),
        KeyboardMode::Legacy
    );
    assert_eq!(
        resolve_flutter_keyboard_mode(KeyboardMode::Translate, true, version, "Android"),
        KeyboardMode::Legacy
    );
}

pub fn make_fd_to_json(id: i32, path: String, entries: &Vec<FileEntry>) -> String {
    let fd_json = _make_fd_to_json(id, path, entries);
    serde_json::to_string(&fd_json).unwrap_or("".into())
}

pub fn _make_fd_to_json(id: i32, path: String, entries: &Vec<FileEntry>) -> Map<String, Value> {
    let mut fd_json = serde_json::Map::new();
    fd_json.insert("id".into(), json!(id));
    fd_json.insert("path".into(), json!(path));

    let mut entries_out = vec![];
    for entry in entries {
        let mut entry_map = serde_json::Map::new();
        entry_map.insert("entry_type".into(), json!(entry.entry_type.value()));
        entry_map.insert("name".into(), json!(entry.name));
        entry_map.insert("size".into(), json!(entry.size));
        entry_map.insert("modified_time".into(), json!(entry.modified_time));
        entries_out.push(entry_map);
    }
    fd_json.insert("entries".into(), json!(entries_out));
    fd_json
}

pub fn make_vec_fd_to_json(fds: &[FileDirectory]) -> String {
    let mut fd_jsons = vec![];

    for fd in fds.iter() {
        let fd_json = _make_fd_to_json(fd.id, fd.path.clone(), &fd.entries);
        fd_jsons.push(fd_json);
    }

    serde_json::to_string(&fd_jsons).unwrap_or("".into())
}

pub fn make_empty_dirs_response_to_json(res: &ReadEmptyDirsResponse) -> String {
    let mut map: Map<String, Value> = serde_json::Map::new();
    map.insert("path".into(), json!(res.path));

    let mut fd_jsons = vec![];

    for fd in res.empty_dirs.iter() {
        let fd_json = _make_fd_to_json(fd.id, fd.path.clone(), &fd.entries);
        fd_jsons.push(fd_json);
    }
    map.insert("empty_dirs".into(), fd_jsons.into());

    serde_json::to_string(&map).unwrap_or("".into())
}

/// The function to handle the url scheme sent by the system.
///
/// 1. Try to send the url scheme from ipc.
/// 2. If failed to send the url scheme, we open a new main window to handle this url scheme.
pub fn handle_url_scheme(url: String) {
    #[cfg(not(target_os = "ios"))]
    if let Err(err) = crate::ipc::send_url_scheme(url.clone()) {
        log::debug!("Send the url to the existing flutter process failed, {}. Let's open a new program to handle this.", err);
        let _ = crate::run_me(vec![url]);
    }
}

#[inline]
pub fn encode64<T: AsRef<[u8]>>(input: T) -> String {
    base64::engine::general_purpose::STANDARD.encode(input)
}

#[inline]
pub fn decode64<T: AsRef<[u8]>>(input: T) -> Result<Vec<u8>, base64::DecodeError> {
    base64::engine::general_purpose::STANDARD.decode(input)
}

pub async fn get_key(sync: bool) -> String {
    #[cfg(windows)]
    if let Ok(lic) = crate::platform::windows::get_license_from_exe_name() {
        if !lic.key.is_empty() {
            return lic.key;
        }
    }
    #[cfg(target_os = "ios")]
    let mut key = Config::get_option("key");
    #[cfg(not(target_os = "ios"))]
    let key = if sync {
        Config::get_option("key")
    } else {
        let mut options = crate::ipc::get_options_async().await;
        options.remove("key").unwrap_or_default()
    };
    if key.is_empty() {
        // NeoDesk: never fall back to public RS_PUB_KEY; require Network / custom.txt / deploy key
        return key;
    }
    key
}

pub fn pk_to_fingerprint(pk: Vec<u8>) -> String {
    let s: String = pk.iter().map(|u| format!("{:02x}", u)).collect();
    s.chars()
        .enumerate()
        .map(|(i, c)| {
            if i > 0 && i % 4 == 0 {
                format!(" {}", c)
            } else {
                format!("{}", c)
            }
        })
        .collect()
}

#[inline]
pub async fn get_next_nonkeyexchange_msg(
    conn: &mut Stream,
    timeout: Option<u64>,
) -> Option<RendezvousMessage> {
    let timeout = timeout.unwrap_or(READ_TIMEOUT);
    for _ in 0..2 {
        if let Some(Ok(bytes)) = conn.next_timeout(timeout).await {
            if let Ok(msg_in) = RendezvousMessage::parse_from_bytes(&bytes) {
                match &msg_in.union {
                    Some(rendezvous_message::Union::KeyExchange(_)) => {
                        continue;
                    }
                    _ => {
                        return Some(msg_in);
                    }
                }
            }
        }
        break;
    }
    None
}

#[cfg(all(target_os = "windows", not(target_pointer_width = "64")))]
pub fn check_process(arg: &str, same_session_id: bool) -> bool {
    let mut path = std::env::current_exe().unwrap_or_default();
    if let Ok(linked) = path.read_link() {
        path = linked;
    }
    let Some(filename) = path.file_name() else {
        return false;
    };
    let filename = filename.to_string_lossy().to_string();
    match crate::platform::windows::get_pids_with_first_arg_check_session(
        &filename,
        arg,
        same_session_id,
    ) {
        Ok(pids) => {
            let self_pid = hbb_common::sysinfo::Pid::from_u32(std::process::id());
            pids.into_iter().filter(|pid| *pid != self_pid).count() > 0
        }
        Err(e) => {
            log::error!("Failed to check process with arg: \"{}\", {}", arg, e);
            false
        }
    }
}

#[allow(unused_mut)]
#[cfg(not(all(target_os = "windows", not(target_pointer_width = "64"))))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn check_process(arg: &str, mut same_uid: bool) -> bool {
    #[cfg(target_os = "macos")]
    if !crate::platform::is_root() && !same_uid {
        log::warn!("Can not get other process's command line arguments on macos without root");
        same_uid = true;
    }
    use hbb_common::sysinfo::System;
    let mut sys = System::new();
    sys.refresh_processes();
    let mut path = std::env::current_exe().unwrap_or_default();
    if let Ok(linked) = path.read_link() {
        path = linked;
    }
    let path = path.to_string_lossy().to_lowercase();
    let my_uid = sys
        .process((std::process::id() as usize).into())
        .map(|x| x.user_id())
        .unwrap_or_default();
    for (_, p) in sys.processes().iter() {
        let mut cur_path = p.exe().to_path_buf();
        if let Ok(linked) = cur_path.read_link() {
            cur_path = linked;
        }
        if cur_path.to_string_lossy().to_lowercase() != path {
            continue;
        }
        if p.pid().to_string() == std::process::id().to_string() {
            continue;
        }
        if same_uid && p.user_id() != my_uid {
            continue;
        }
        // on mac, p.cmd() get "/Applications/RustDesk.app/Contents/MacOS/RustDesk", "XPC_SERVICE_NAME=com.carriez.RustDesk_server"
        let parg = if p.cmd().len() <= 1 { "" } else { &p.cmd()[1] };
        if arg.is_empty() {
            if !parg.starts_with("--") {
                return true;
            }
        } else if arg == parg {
            return true;
        }
    }
    false
}

/// Encrypts the connection to the server with its key exchange, checked
/// against the server key `key`. Ok means the exchange completed, or that the
/// app talks to the server over WebSocket.
async fn secure_tcp_impl(conn: &mut Stream, key: &str, log_on_success: bool) -> ResultType<()> {
    // Skip additional encryption when using WebSocket connections (wss://)
    // as WebSocket Secure (wss://) already provides transport layer encryption.
    // This doesn't affect the end-to-end encryption between clients,
    // it only avoids redundant encryption between client and server.
    if use_ws() {
        return Ok(());
    }
    let rs_pk = get_rs_pk(key);
    let Some(rs_pk) = rs_pk else {
        bail!("Handshake failed: invalid public key from rendezvous server");
    };
    // The server speaks first. Nothing goes out before its key exchange
    // completed: whatever else arrives here ends the connection
    let bytes = match timeout(READ_TIMEOUT, conn.next()).await? {
        Some(Ok(bytes)) => bytes,
        Some(Err(err)) => bail!("Handshake failed: {err}"),
        None => bail!("Handshake failed: the server closed the connection"),
    };
    let Some(rendezvous_message::Union::KeyExchange(ex)) = RendezvousMessage::parse_from_bytes(&bytes)
        .ok()
        .and_then(|msg| msg.union)
    else {
        bail!("Handshake failed: the server sent no key exchange");
    };
    if ex.keys.len() != 1 {
        bail!("Handshake failed: invalid key exchange message");
    }
    let their_pk_b = sign::verify(&ex.keys[0], &rs_pk)
        .map_err(|_| anyhow!("Signature mismatch in key exchange"))?;
    let their_pk_b = get_pk(&their_pk_b).context("Wrong their public length in key exchange")?;
    let (picked, kem_pk) = check_server_kx_version(&ex, &their_pk_b, &rs_pk)?;
    if picked == kx2::VERSION {
        // The hybrid exchange whenever the server offers it, and then no key
        // of an older version goes out. The server's minimum is its own to
        // enforce: the app refuses no version here, or it could not reach a
        // server that was put back to an older one
        let (ciphertext, keys) = kx2::initiate(&kem_pk, kx2::signed_bytes(&ex.signed_params))
            .map_err(|err| anyhow!("Handshake failed: the server's key is not usable: {err}"))?;
        let mut msg_out = RendezvousMessage::new();
        msg_out.set_key_exchange(KeyExchange {
            nd_kem_ct: ciphertext.into(),
            ..Default::default()
        });
        timeout(CONNECT_TIMEOUT, conn.send(&msg_out)).await??;
        conn.set_session_keys(keys)?;
        if log_on_success {
            log::info!("Connection secured with key exchange version {picked}");
        }
        return Ok(());
    }
    let (asymmetric_value, symmetric_value, key) = create_symmetric_key_msg(their_pk_b);
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_key_exchange(KeyExchange {
        keys: vec![asymmetric_value.clone(), symmetric_value],
        version: picked,
        ..Default::default()
    });
    timeout(CONNECT_TIMEOUT, conn.send(&msg_out)).await??;
    conn.set_negotiated_key(
        key,
        true,
        &hbb_common::tcp::KxTranscript {
            initiator_pk: &asymmetric_value,
            responder_pk: &their_pk_b,
            advertised: ex.version,
            picked,
        },
    )?;
    if log_on_success {
        log::info!("Connection secured with key exchange version {}", picked);
    }
    Ok(())
}

/// The key exchange version to run with the signal server, from its `KeyExchange` whose signed
/// key `their_pk_b` has been verified under `rs_pk`, and the server's hybrid key when that is
/// version 2 (hbb_common's kx2.rs).
///
/// A server that signs its version sets bit 255 of the signed X25519 key; X25519 ignores that
/// bit, so clients from before versions use the key unchanged, and the bytes stay as signed since
/// the transcript and `KxParams` carry them so. Once the bit or `signed_params` is there, the
/// version must come with the server's signature over `KX_PARAMS_DOMAIN || KxParams`, so a
/// version lowered or stripped in transit is refused before anything goes back. The bit is
/// inside the key's own signature, so nobody in the middle can clear it.
pub(crate) fn check_server_kx_version(
    ex: &KeyExchange,
    their_pk_b: &[u8; 32],
    rs_pk: &sign::PublicKey,
) -> ResultType<(u32, Vec<u8>)> {
    let mut kem_pk = Vec::new();
    if their_pk_b[31] & 0x80 != 0 || !ex.signed_params.is_empty() {
        let params = sign::verify(&ex.signed_params, rs_pk)
            .ok()
            .and_then(|signed| {
                let params = signed.strip_prefix(hbb_common::tcp::KX_PARAMS_DOMAIN)?;
                KxParams::parse_from_bytes(params).ok()
            })
            .ok_or_else(|| anyhow!("Missing or invalid signed key exchange parameters"))?;
        if params.pk[..] != their_pk_b[..] || params.version != ex.version {
            bail!("Key exchange version or public key does not match its signature");
        }
        kem_pk = params.nd_kem_pk.to_vec();
    }
    Ok((kx2::offered(ex.version, &kem_pk)?, kem_pk))
}

pub async fn secure_tcp(conn: &mut Stream, key: &str) -> ResultType<()> {
    secure_tcp_impl(conn, key, true).await
}

async fn secure_tcp_silent(conn: &mut Stream, key: &str) -> ResultType<()> {
    secure_tcp_impl(conn, key, false).await
}

#[inline]
fn get_pk(pk: &[u8]) -> Option<[u8; 32]> {
    if pk.len() == 32 {
        let mut tmp = [0u8; 32];
        tmp[..].copy_from_slice(&pk);
        Some(tmp)
    } else {
        None
    }
}

#[inline]
pub fn get_rs_pk(str_base64: &str) -> Option<sign::PublicKey> {
    if let Ok(pk) = crate::decode64(str_base64) {
        get_pk(&pk).map(|x| sign::PublicKey(x))
    } else {
        None
    }
}

pub fn decode_id_pk(signed: &[u8], key: &sign::PublicKey) -> ResultType<(String, [u8; 32])> {
    let (id, pk, _, _) = decode_id_pk_kx(signed, key)?;
    Ok((id, pk))
}

/// Like [`decode_id_pk`], and also the newest key exchange version the signer speaks (0, the
/// original scheme, for a peer from before versions) and its hybrid key, empty when it offers no
/// version 2. Both are inside the signature, so a relay or rendezvous server cannot lower or
/// remove them.
pub fn decode_id_pk_kx(
    signed: &[u8],
    key: &sign::PublicKey,
) -> ResultType<(String, [u8; 32], u32, Vec<u8>)> {
    let res = IdPk::parse_from_bytes(
        &sign::verify(signed, key).map_err(|_| anyhow!("Signature mismatch"))?,
    )?;
    if let Some(pk) = get_pk(&res.pk) {
        Ok((res.id, pk, res.kx_version, res.nd_kem_pk.to_vec()))
    } else {
        bail!("Wrong their public length");
    }
}

pub fn create_symmetric_key_msg(their_pk_b: [u8; 32]) -> (Bytes, Bytes, secretbox::Key) {
    let their_pk_b = box_::PublicKey(their_pk_b);
    let (our_pk_b, out_sk_b) = box_::gen_keypair();
    let key = secretbox::gen_key();
    let nonce = box_::Nonce([0u8; box_::NONCEBYTES]);
    let sealed_key = box_::seal(&key.0, &nonce, &their_pk_b, &out_sk_b);
    (Vec::from(our_pk_b.0).into(), sealed_key.into(), key)
}

#[inline]
pub fn using_public_server() -> bool {
    crate::get_custom_rendezvous_server(get_option("custom-rendezvous-server")).is_empty()
}

pub struct ThrottledInterval {
    interval: Interval,
    next_tick: Instant,
    min_interval: Duration,
}

impl ThrottledInterval {
    pub fn new(i: Interval) -> ThrottledInterval {
        let period = i.period();
        ThrottledInterval {
            interval: i,
            next_tick: Instant::now(),
            min_interval: Duration::from_secs_f64(period.as_secs_f64() * 0.9),
        }
    }

    pub async fn tick(&mut self) -> Instant {
        let instant = poll_fn(|cx| self.poll_tick(cx));
        instant.await
    }

    pub fn poll_tick(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Instant> {
        match self.interval.poll_tick(cx) {
            Poll::Ready(instant) => {
                let now = Instant::now();
                if self.next_tick <= now {
                    self.next_tick = now + self.min_interval;
                    Poll::Ready(instant)
                } else {
                    // This call is required since tokio 1.27
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub type RustDeskInterval = ThrottledInterval;

#[inline]
pub fn rustdesk_interval(i: Interval) -> ThrottledInterval {
    ThrottledInterval::new(i)
}

const EMBEDDED_SUPPORT_CONFIG_B64: Option<&str> = option_env!("NEODESK_SUPPORT_CONFIG_B64");
const GENERIC_SUPPORT_BUILD: Option<&str> = option_env!("NEODESK_GENERIC_SUPPORT");

/// A marker kept in the compiled library so a build check can read what kind of
/// build this is (build.rs sets `companion_build` from the same two variables
/// as [`is_generic_support_client`] and [`has_embedded_support_config`]). It
/// catches a Companion build that came out as Desktop because its variables
/// never reached cargo (e.g. the Linux container not seeing the job's
/// environment). Only the chosen branch is compiled, so the library carries one.
/// [`global_init`] uses it, which keeps it in the library.
#[cfg(companion_build)]
#[used]
pub(crate) static BUILD_KIND_MARKER: &[u8] = b"NEODESK_BUILD_KIND=companion";
#[cfg(not(companion_build))]
#[used]
pub(crate) static BUILD_KIND_MARKER: &[u8] = b"NEODESK_BUILD_KIND=desktop";

/// Returns true for the GitHub-built generic Companion. It is permanently
/// incoming-only, but receives its server endpoints during first-run pairing.
pub fn is_generic_support_client() -> bool {
    matches!(GENERIC_SUPPORT_BUILD.map(str::trim), Some("1" | "true" | "yes"))
}

/// Whether this binary has a signed Companion configuration compiled in (an
/// embedded build of the console's generator).
pub fn has_embedded_support_config() -> bool {
    EMBEDDED_SUPPORT_CONFIG_B64.is_some_and(|config| !config.trim().is_empty())
}

/// Loads the signed Companion configuration compiled into this binary.
///
/// The payload is intentionally supplied only at build time. A non-empty
/// value takes precedence over every filesystem or caller-provided config so
/// a generated incoming-only client cannot be reconfigured into a full client
/// by placing a `custom.txt` beside it or passing a startup argument.
pub fn load_embedded_support_client() -> bool {
    let Some(config) = EMBEDDED_SUPPORT_CONFIG_B64.map(str::trim) else {
        return false;
    };
    if config.is_empty() {
        return false;
    }

    read_custom_client(config);
    if !config::is_permanent_incoming_only() {
        log::error!(
            "Embedded Companion config was rejected: \
             the binary did not enter permanent incoming-only mode"
        );
    }
    true
}

pub fn load_custom_client() {
    load_signed_client_config();
    // The Companion's install-time file next to the app, after the signed
    // config, whose settings win (onboard/companion.rs). A quick support
    // process started from the Companion's folder is not the Companion.
    // On a Mac it is the file only root writes (platform/macos/managed_file.rs)
    #[cfg(any(windows, target_os = "macos"))]
    if !crate::onboard::is_quick_support() {
        crate::onboard::companion::load_install_file();
    }
    // NeoDesk Headless: the root-only file `neodesk --enroll` writes; the
    // installed Desktop: the root-only file a managed `sudo neodesk --join`
    // wrote (root_channel.rs), so every process of it fixes that server and
    // lists it as managed. A quick support process is not the Desktop.
    #[cfg(target_os = "linux")]
    if crate::headless::ENABLED
        || (!crate::onboard::is_quick_support() && crate::platform::is_installed())
    {
        crate::onboard::companion::load_install_file();
    }
}

pub(crate) fn load_signed_client_config() {
    if load_embedded_support_client() {
        return;
    }
    if is_generic_support_client() {
        apply_custom_client_map(
            br#"{"app-name":"NeoDesk Companion","conn-type":"incoming","disable-settings":"N","override-settings":{"hide-server-settings":"N","hide-help-cards":"N"}}"#,
        );
        return;
    }

    #[cfg(debug_assertions)]
    if let Ok(data) = std::fs::read_to_string("./custom.txt") {
        read_custom_client(data.trim());
        return;
    }
    let Some(path) = std::env::current_exe().map_or(None, |x| x.parent().map(|x| x.to_path_buf()))
    else {
        return;
    };
    #[cfg(target_os = "macos")]
    let path = path.join("../Resources");
    let path = path.join("custom.txt");
    if path.is_file() {
        let Ok(data) = std::fs::read_to_string(&path) else {
            log::error!("Failed to read custom client config");
            return;
        };
        read_custom_client(&data.trim());
    }
}

fn read_custom_client_advanced_settings(
    settings: serde_json::Value,
    map_display_settings: &HashMap<String, &&str>,
    map_local_settings: &HashMap<String, &&str>,
    map_settings: &HashMap<String, &&str>,
    map_buildin_settings: &HashMap<String, &&str>,
    is_override: bool,
) {
    let mut display_settings = if is_override {
        config::OVERWRITE_DISPLAY_SETTINGS.write().unwrap()
    } else {
        config::DEFAULT_DISPLAY_SETTINGS.write().unwrap()
    };
    let mut local_settings = if is_override {
        config::OVERWRITE_LOCAL_SETTINGS.write().unwrap()
    } else {
        config::DEFAULT_LOCAL_SETTINGS.write().unwrap()
    };
    let mut server_settings = if is_override {
        config::OVERWRITE_SETTINGS.write().unwrap()
    } else {
        config::DEFAULT_SETTINGS.write().unwrap()
    };
    let mut buildin_settings = config::BUILTIN_SETTINGS.write().unwrap();

    if let Some(settings) = settings.as_object() {
        for (k, v) in settings {
            let Some(v) = v.as_str() else {
                continue;
            };
            if let Some(k2) = map_display_settings.get(k) {
                display_settings.insert(k2.to_string(), v.to_owned());
            } else if let Some(k2) = map_local_settings.get(k) {
                local_settings.insert(k2.to_string(), v.to_owned());
            } else if let Some(k2) = map_settings.get(k) {
                server_settings.insert(k2.to_string(), v.to_owned());
            } else if let Some(k2) = map_buildin_settings.get(k) {
                buildin_settings.insert(k2.to_string(), v.to_owned());
            } else {
                let k2 = k.replace("_", "-");
                let k = k2.replace("-", "_");
                // display
                display_settings.insert(k.clone(), v.to_owned());
                display_settings.insert(k2.clone(), v.to_owned());
                // local
                local_settings.insert(k.clone(), v.to_owned());
                local_settings.insert(k2.clone(), v.to_owned());
                // server
                server_settings.insert(k.clone(), v.to_owned());
                server_settings.insert(k2.clone(), v.to_owned());
                // buildin
                buildin_settings.insert(k.clone(), v.to_owned());
                buildin_settings.insert(k2.clone(), v.to_owned());
            }
        }
    }
}

#[inline]
#[cfg(target_os = "macos")]
pub fn get_dst_align_rgba() -> usize {
    // https://developer.apple.com/forums/thread/712709
    // Memory alignment should be multiple of 64.
    if crate::ui_interface::use_texture_render() {
        64
    } else {
        1
    }
}

#[inline]
#[cfg(not(target_os = "macos"))]
pub fn get_dst_align_rgba() -> usize {
    1
}

pub fn read_custom_client(config: &str) {
    let config = config.trim();
    if config.is_empty() {
        return;
    }
    if config.starts_with('{') {
        #[cfg(debug_assertions)]
        apply_custom_client_map(config.as_bytes());
        #[cfg(not(debug_assertions))]
        log::error!("Unsigned custom client config is disabled in release builds");
        return;
    }
    let Ok(data) = decode64(config) else {
        log::error!("Failed to decode custom client config");
        return;
    };
    // Prefer NeoDesk OEM pubkey (res/neodesk/custom-client-signing.pub).
    // Generate with scripts/generate_custom_client_signing_key.py for the panel Generator.
    const NEODESK_KEY: &str =
        include_str!("../res/neodesk/custom-client-signing.pub");
    let key = NEODESK_KEY.trim();
    if key.is_empty() {
        log::error!("NeoDesk custom-client signing public key is empty; use plain JSON custom.txt or generate keys");
        return;
    }
    let Some(pk) = get_rs_pk(key) else {
        log::error!("Failed to parse public key of custom client");
        return;
    };
    let Ok(data) = sign::verify(&data, &pk) else {
        log::error!("Failed to verify custom client config signature");
        return;
    };
    apply_custom_client_map(&data);
}

fn apply_custom_client_map(data: &[u8]) {
    let Ok(mut data) =
        serde_json::from_slice::<std::collections::HashMap<String, serde_json::Value>>(data)
    else {
        log::error!("Failed to parse custom client config");
        return;
    };

    if let Some(app_name) = data.remove("app-name") {
        if let Some(app_name) = app_name.as_str() {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            crate::onboard::take_config_app_name(app_name);
            #[cfg(any(target_os = "android", target_os = "ios"))]
            {
                *config::APP_NAME.write().unwrap() = app_name.to_owned();
            }
        }
    }

    let mut map_display_settings = HashMap::new();
    for s in keys::KEYS_DISPLAY_SETTINGS {
        map_display_settings.insert(s.replace("_", "-"), s);
    }
    let mut map_local_settings = HashMap::new();
    for s in keys::KEYS_LOCAL_SETTINGS {
        map_local_settings.insert(s.replace("_", "-"), s);
    }
    let mut map_settings = HashMap::new();
    for s in keys::KEYS_SETTINGS.iter().chain(&["ip-blacklist"]) {
        map_settings.insert(s.replace("_", "-"), s);
    }
    let mut buildin_settings = HashMap::new();
    for s in keys::KEYS_BUILDIN_SETTINGS {
        buildin_settings.insert(s.replace("_", "-"), s);
    }
    if let Some(default_settings) = data.remove("default-settings") {
        read_custom_client_advanced_settings(
            default_settings,
            &map_display_settings,
            &map_local_settings,
            &map_settings,
            &buildin_settings,
            false,
        );
    }
    if let Some(overwrite_settings) = data.remove("override-settings") {
        read_custom_client_advanced_settings(
            overwrite_settings,
            &map_display_settings,
            &map_local_settings,
            &map_settings,
            &buildin_settings,
            true,
        );
    }
    for (k, v) in data {
        if let Some(v) = v.as_str() {
            config::HARD_SETTINGS
                .write()
                .unwrap()
                .insert(k, v.to_owned());
        };
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    crate::onboard::keep_quick_support_mode();
}

#[inline]
pub fn is_empty_uni_link(arg: &str) -> bool {
    match uni_link_prefix_len(arg) {
        Some(len) => arg[len..].chars().all(|c| c == '/'),
        None => false,
    }
}

pub fn get_hwid() -> Bytes {
    use hbb_common::sha2::{Digest, Sha256};

    let uuid = hbb_common::get_uuid();
    let mut hasher = Sha256::new();
    hasher.update(&uuid);
    Bytes::from(hasher.finalize().to_vec())
}

#[inline]
pub fn get_builtin_option(key: &str) -> String {
    config::BUILTIN_SETTINGS
        .read()
        .unwrap()
        .get(key)
        .cloned()
        .unwrap_or_default()
}

#[inline]
pub fn is_custom_client() -> bool {
    get_app_name() != "RustDesk"
}

pub fn verify_login(_raw: &str, _id: &str) -> bool {
    true
    /*
    if is_custom_client() {
        return true;
    }
    #[cfg(debug_assertions)]
    return true;
    let Ok(pk) = crate::decode64("IycjQd4TmWvjjLnYd796Rd+XkK+KG+7GU1Ia7u4+vSw=") else {
        return false;
    };
    let Some(key) = get_pk(&pk).map(|x| sign::PublicKey(x)) else {
        return false;
    };
    let Ok(v) = crate::decode64(raw) else {
        return false;
    };
    let raw = sign::verify(&v, &key).unwrap_or_default();
    let v_str = std::str::from_utf8(&raw)
        .unwrap_or_default()
        .split(":")
        .next()
        .unwrap_or_default();
    v_str == id
    */
}

#[inline]
pub fn is_udp_disabled() -> bool {
    Config::get_option(keys::OPTION_DISABLE_UDP) == "Y"
}

// this crate https://github.com/yoshd/stun-client supports nat type
async fn stun_ipv6_test(stun_server: &str) -> ResultType<(SocketAddr, String)> {
    use stunclient::StunClient;
    let local_addr = SocketAddr::from(([0u16; 8], 0)); // [::]:0
    let socket = UdpSocket::bind(&local_addr).await?;
    let Some(stun_addr) = stun_server
        .to_socket_addrs()?
        .filter(|x| x.is_ipv6())
        .next()
    else {
        bail!(
            "Failed to resolve STUN ipv6 server address: {}",
            stun_server
        );
    };
    let client = StunClient::new(stun_addr);
    let addr = client.query_external_address_async(&socket).await?;
    Ok(if addr.ip().is_ipv6() {
        (addr, stun_server.to_owned())
    } else {
        bail!("STUN server returned non-IPv6 address: {}", addr)
    })
}

async fn stun_ipv4_test(stun_server: &str) -> ResultType<(SocketAddr, String)> {
    use stunclient::StunClient;
    let local_addr = SocketAddr::from(([0u8; 4], 0));
    let socket = UdpSocket::bind(&local_addr).await?;
    let Some(stun_addr) = stun_server
        .to_socket_addrs()?
        .filter(|x| x.is_ipv4())
        .next()
    else {
        bail!(
            "Failed to resolve STUN ipv4 server address: {}",
            stun_server
        );
    };
    let client = StunClient::new(stun_addr);
    let addr = client.query_external_address_async(&socket).await?;
    Ok(if addr.ip().is_ipv4() {
        (addr, stun_server.to_owned())
    } else {
        bail!("STUN server returned non-IPv6 address: {}", addr)
    })
}

static STUNS_V4: [&str; 3] = [
    "stun.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun.nextcloud.com:3478",
];

static STUNS_V6: [&str; 3] = [
    "stun.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun.nextcloud.com:3478",
];

pub async fn test_nat_ipv4() -> ResultType<(SocketAddr, String)> {
    use hbb_common::futures::future::{select_ok, FutureExt};
    let tests = STUNS_V4
        .iter()
        .map(|&stun| stun_ipv4_test(stun).boxed())
        .collect::<Vec<_>>();

    match select_ok(tests).await {
        Ok(res) => {
            return Ok(res.0);
        }
        Err(e) => {
            bail!(
                "Failed to get public IPv4 address via public STUN servers: {}",
                e
            );
        }
    };
}

async fn test_bind_ipv6() -> ResultType<SocketAddr> {
    let local_addr = SocketAddr::from(([0u16; 8], 0)); // [::]:0
    let socket = UdpSocket::bind(local_addr).await?;
    let addr = STUNS_V6[0]
        .to_socket_addrs()?
        .filter(|x| x.is_ipv6())
        .next()
        .ok_or_else(|| {
            anyhow!(
                "Failed to resolve STUN ipv6 server address: {}",
                STUNS_V6[0]
            )
        })?;
    socket.connect(addr).await?;
    Ok(socket.local_addr()?)
}

/// Looks up the public IPv6 address, unless a proxy or WebSocket is in use.
/// It asks servers of others, so only a connection that can use the address
/// calls it, never the start of the app.
pub async fn test_ipv6() -> Option<tokio::task::JoinHandle<()>> {
    if !is_direct_network() {
        return None;
    }
    if PUBLIC_IPV6_ADDR
        .lock()
        .unwrap()
        .1
        .map(|x| x.elapsed().as_secs() < 60)
        .unwrap_or(false)
    {
        return None;
    }
    PUBLIC_IPV6_ADDR.lock().unwrap().1 = Some(Instant::now());

    match test_bind_ipv6().await {
        Ok(mut addr) => {
            if let std::net::IpAddr::V6(ip) = addr.ip() {
                if !ip.is_loopback()
                    && !ip.is_unspecified()
                    && !ip.is_multicast()
                    && (ip.segments()[0] & 0xe000) == 0x2000
                {
                    addr.set_port(0);
                    PUBLIC_IPV6_ADDR.lock().unwrap().0 = Some(addr);
                    log::debug!("Found public IPv6 address locally: {}", addr);
                }
            }
        }
        Err(e) => {
            log::warn!("Failed to bind IPv6 socket: {}", e);
        }
    }
    // Interestingly, on my macOS, sometimes my ipv6 works, sometimes not (test with ping6 or https://test-ipv6.com/).
    // I checked ifconfig, could not see any difference. Both secure ipv6 and temporary ipv6 are there.
    // So we can not rely on the local ipv6 address queries with if_addrs.
    // above test_bind_ipv6 is safer, because it can fail in this case.
    /*
    std::thread::spawn(|| {
        if let Ok(ifaces) = if_addrs::get_if_addrs() {
            for iface in ifaces {
                if let if_addrs::IfAddr::V6(v6) = iface.addr {
                    let ip = v6.ip;
                    if !ip.is_loopback()
                        && !ip.is_unspecified()
                        && !ip.is_multicast()
                        && !ip.is_unique_local()
                        && !ip.is_unicast_link_local()
                        && (ip.segments()[0] & 0xe000) == 0x2000
                    {
                        // only use the first one, on mac, the first one is the stable
                        // one, the last one is the temporary one. The middle ones are deperecated.
                        *PUBLIC_IPV6_ADDR.lock().unwrap() =
                            Some((SocketAddr::from((ip, 0)), Instant::now()));
                        log::debug!("Found public IPv6 address locally: {}", ip);
                        break;
                    }
                }
            }
        }
    });
    */

    Some(tokio::spawn(async {
        use hbb_common::futures::future::{select_ok, FutureExt};
        let tests = STUNS_V6
            .iter()
            .map(|&stun| stun_ipv6_test(stun).boxed())
            .collect::<Vec<_>>();

        match select_ok(tests).await {
            Ok(res) => {
                let mut addr = res.0 .0;
                addr.set_port(0); // Set port to 0 to avoid conflicts
                PUBLIC_IPV6_ADDR.lock().unwrap().0 = Some(addr);
                log::debug!(
                    "Found public IPv6 address via STUN server {}: {}",
                    res.0 .1,
                    addr
                );
            }
            Err(e) => {
                log::error!("Failed to get public IPv6 address: {}", e);
            }
        };
    }))
}

/// RustDesk from 1.5 on opens the way with numbered probes and goes on only
/// once one of its own came back as an answer. Apps before it, and ours, send
/// empty packets.
fn punch_probe_answer(packet: &[u8]) -> Option<[u8; 12]> {
    let mut answer: [u8; 12] = packet.try_into().ok()?;
    if !answer.starts_with(b"RDP?") {
        return None;
    }
    answer[3] = b'!';
    Some(answer)
}

pub async fn punch_udp(
    socket: Arc<UdpSocket>,
    listen: bool,
) -> ResultType<Option<bytes::BytesMut>> {
    let mut retry_interval = Duration::from_millis(20);
    const MAX_INTERVAL: Duration = Duration::from_millis(200);
    // A test waits for a peer that never comes
    const MAX_TIME: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 20 });
    let mut packets_sent = 0;
    socket.send(&[]).await.ok();
    packets_sent += 1;
    let mut last_send_time = Instant::now();
    let tm = Instant::now();
    let mut data = [0u8; 1500];
    if !listen {
        // The server's answers to the question for the port are no word from the peer
        while socket.try_recv(&mut data).is_ok() {}
    }

    loop {
        tokio::select! {
            _ = hbb_common::sleep(retry_interval.as_secs_f32()) => {
                if tm.elapsed() > MAX_TIME {
                    bail!("UDP punch is timed out, stop sending packets after {:?} packets", packets_sent);
                }
                let elapsed = last_send_time.elapsed();

                if elapsed >= retry_interval {
                    socket.send(&[]).await.ok();
                    packets_sent += 1;

                    // Exponentially increase interval to reduce network pressure
                    retry_interval = std::cmp::min(
                        Duration::from_millis((retry_interval.as_millis() as f64 * 1.5) as u64),
                        MAX_INTERVAL
                    );
                    last_send_time = Instant::now();
                }
            }
            res = socket.recv(&mut data) => match res {
                Err(e) => {
                    // "Nobody listens on this port", as before the peer's end is open:
                    // a lost packet like any other
                    log::trace!("UDP punch, {packets_sent} packets sent: {e}");
                    hbb_common::sleep(0.01).await;
                }
                Ok(n) => {
                    // log::debug!("UDP punch succeeded after sending {} packets after {:?}", packets_sent, tm.elapsed());
                    let answer = punch_probe_answer(&data[..n]);
                    if let Some(answer) = answer {
                        socket.send(&answer).await.ok();
                    }
                    if listen {
                        if n == 0 || answer.is_some() {
                            continue;
                        }
                        return Ok(Some(bytes::BytesMut::from(&data[..n])));
                    }
                    return Ok(None);
                }
            }
        }
    }
}

/// A socket on the public IPv6 address and that address to offer. None with a
/// proxy or WebSocket, also when an address is known.
pub async fn get_ipv6_socket() -> Option<(Arc<UdpSocket>, bytes::Bytes)> {
    if !is_direct_network() {
        return None;
    }
    let Some(addr) = PUBLIC_IPV6_ADDR.lock().unwrap().0 else {
        return None;
    };

    match UdpSocket::bind(addr).await {
        Err(err) => {
            log::warn!("Failed to create UDP socket for IPv6: {err}");
        }
        Ok(socket) => {
            if let Ok(local_addr_v6) = socket.local_addr() {
                return Some((
                    Arc::new(socket),
                    hbb_common::AddrMangle::encode(local_addr_v6).into(),
                ));
            }
        }
    }
    None
}

// The color is the same to `str2color()` in flutter.
pub fn str2color(s: &str, alpha: u8) -> u32 {
    let bytes = s.as_bytes();
    // dart code `160 << 16 + 114 << 8 + 91` results `0`.
    let mut hash: u32 = 0;
    for &byte in bytes {
        let code = byte as u32;
        hash = code.wrapping_add((hash << 5).wrapping_sub(hash));
    }

    hash = hash % 16777216;
    let rgb = hash & 0xFF7FFF;

    (alpha as u32) << 24 | rgb
}

/// Check control permission state from a u64 bitmap.
/// Each permission uses 2 bits: 0 = not set, 1 = disable, 2 = enable, 3 = invalid.
/// The server can only take a permission away for a session: enable reads as not set,
/// so the device's own setting decides. A server that passes on bits the controller
/// chose cannot switch on what the device has off.
/// Returns: Some(false) = disabled by the server, None = the device decides
pub fn get_control_permission(
    permissions: u64,
    permission: hbb_common::rendezvous_proto::control_permissions::Permission,
) -> Option<bool> {
    let index = permission.value();
    if index >= 0 && index < 32 {
        let shift = index * 2;
        let value = (permissions >> shift) & 0b11;
        match value {
            1 => Some(false), // disable
            _ => None,        // 0 = not set, 2 = enable (ignored), 3 = invalid
        }
    } else {
        None
    }
}

/// The control permission behind a permission switch of the connection manager, by the
/// name the switch sends (`ipc::Data::SwitchPermission`).
pub fn cm_switch_control_permission(
    name: &str,
) -> Option<hbb_common::rendezvous_proto::control_permissions::Permission> {
    use hbb_common::rendezvous_proto::control_permissions::Permission;
    match name {
        "keyboard" => Some(Permission::keyboard),
        "clipboard" => Some(Permission::clipboard),
        "audio" => Some(Permission::audio),
        "file" => Some(Permission::file),
        "restart" => Some(Permission::restart),
        "recording" => Some(Permission::recording),
        "block_input" => Some(Permission::block_input),
        "privacy_mode" => Some(Permission::privacy_mode),
        _ => None,
    }
}

/// Whether the server turned off, for this session, the permission a switch of the
/// connection manager names. Such a switch cannot turn it on: neither the person at the
/// device nor a controller who clicks the connection manager through the session.
pub fn cm_switch_blocked_by_server(control_permissions: Option<u64>, name: &str) -> bool {
    match (control_permissions, cm_switch_control_permission(name)) {
        (Some(bits), Some(permission)) => get_control_permission(bits, permission) == Some(false),
        _ => false,
    }
}

pub fn is_direct_ip_access(peer: &str) -> bool {
    hbb_common::is_ip_str(peer) || hbb_common::is_domain_port_str(peer)
}

// Align the maximum length of the peer id to the maximum length of the peer id in the server.
const MAX_UNTRUSTED_PEER_ID_LEN: usize = 253;
const UNTRUSTED_PEER_ID_FORBIDDEN_CHARS: &[char] = &['"', '<', '>', '/', '\\', '|', '?', '*'];

// Shared validation for peer/connect ids that cross untrusted boundaries before
// they are stored or written into command/script contexts.
pub fn is_valid_untrusted_peer_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_UNTRUSTED_PEER_ID_LEN
        && !id.chars().any(|ch| {
            ch.is_control() || ch.is_whitespace() || UNTRUSTED_PEER_ID_FORBIDDEN_CHARS.contains(&ch)
        })
}

/// Says which form an address has, shown under a bracketed one that lacks it.
pub const ADDRESS_FORM_KEY: &str = "nd-address-form";

/// Host and port of an address that starts with a bracket: "[host]" or
/// "[host]:port", the port empty when there is none. None for anything else,
/// such as "[fd00::1]3128".
pub fn split_bracketed_address(address: &str) -> Option<(&str, &str)> {
    let (host, after) = address.strip_prefix('[')?.split_once(']')?;
    if after.is_empty() {
        return Some((host, ""));
    }
    after.strip_prefix(':').map(|port| (host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RustDesk sends nothing but probes until one is answered, and what comes
    /// after them is the connection's first packet.
    #[tokio::test]
    async fn a_listener_answers_rustdesks_probes_and_waits_for_the_first_packet() {
        let ours = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let theirs = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        ours.connect(theirs.local_addr().unwrap()).await.unwrap();
        theirs.connect(ours.local_addr().unwrap()).await.unwrap();
        let listener = tokio::spawn(punch_udp(ours, true));
        theirs.send(b"RDP?12345678").await.unwrap();
        let mut buf = [0u8; 64];
        let answer = async {
            loop {
                match theirs.recv(&mut buf).await.unwrap() {
                    0 => continue,
                    n => return buf[..n].to_vec(),
                }
            }
        };
        let answer = tokio::time::timeout(Duration::from_secs(5), answer).await.expect("no answer");
        assert_eq!(answer, b"RDP!12345678");
        theirs.send(b"the connection's first packet").await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), listener).await.unwrap().unwrap().unwrap();
        assert_eq!(&first.unwrap()[..], b"the connection's first packet");
    }

    #[test]
    fn a_relay_session_id_has_only_letters_digits_and_dashes() {
        for uuid in [
            "e4c181d0-41c7-4ae6-8ef0-36581b6b2b12",
            "E4C181D0-41C7-4AE6-8EF0-36581B6B2B12",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
        ] {
            assert!(check_relay_uuid(uuid).is_ok(), "refused {uuid:?}");
        }
        let too_long = "a".repeat(129);
        for uuid in ["", "\r\nPING\r\n", "a b", "a\0", too_long.as_str()] {
            assert!(check_relay_uuid(uuid).is_err(), "taken {uuid:?}");
        }
    }
    use hbb_common::tokio::{
        self,
        time::{interval, interval_at, sleep, Duration, Instant, Interval},
    };

    use hbb_common::rendezvous_proto::control_permissions::Permission;

    /// With a proxy or WebSocket the app neither looks for its IPv6 address
    /// nor offers one it knows. The settings are in memory only.
    #[test]
    fn ipv6_is_not_looked_up_or_offered_with_a_proxy_or_websocket() {
        if crate::hbbs_http::ran_in_own_process(
            "common::tests::ipv6_is_not_looked_up_or_offered_with_a_proxy_or_websocket",
        ) {
            return;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let set_ipv6 = |value: &str| {
            config::OVERWRITE_LOCAL_SETTINGS
                .write()
                .unwrap()
                .insert(keys::OPTION_ENABLE_IPV6_PUNCH.to_owned(), value.to_owned());
        };
        // Any address of this computer will do, and not every one has IPv6
        let known = Some("127.0.0.1:0".parse().unwrap());
        *PUBLIC_IPV6_ADDR.lock().unwrap() = (known, None);

        set_ipv6("N");
        assert!(!should_offer_ipv6());
        set_ipv6("Y");
        assert!(should_offer_ipv6());
        assert!(runtime.block_on(get_ipv6_socket()).is_some());

        for (key, value) in [
            (keys::OPTION_PROXY_URL, "socks5://127.0.0.1:9"),
            (keys::OPTION_ALLOW_WEBSOCKET, "Y"),
        ] {
            config::OVERWRITE_SETTINGS
                .write()
                .unwrap()
                .insert(key.to_owned(), value.to_owned());
            assert!(!should_offer_ipv6(), "{key}");
            assert!(runtime.block_on(get_ipv6_socket()).is_none(), "{key}");
            assert!(runtime.block_on(test_ipv6()).is_none(), "{key}");
            // The time of the last lookup
            assert!(PUBLIC_IPV6_ADDR.lock().unwrap().1.is_none(), "{key}");
            config::OVERWRITE_SETTINGS.write().unwrap().remove(key);
        }
        assert!(should_offer_ipv6());
    }

    /// Without a server (first start) the NAT test waits for one instead
    /// of logging "test nat: invalid socket address" again and again.
    #[test]
    fn the_nat_test_waits_for_a_server() {
        if !Config::get_rendezvous_server().is_empty() {
            eprintln!("skipped: this test run has a server set");
            return;
        }
        assert!(matches!(super::test_nat_type_(), Ok(false)));
    }

    #[test]
    fn an_id_server_without_api_server_uses_the_neodesk_api_port() {
        for (id_server, api) in [
            ("desk.example.com", "http://desk.example.com:21121"),
            ("desk.example.com:21116", "http://desk.example.com:21121"),
            ("10.0.0.5:25116", "http://10.0.0.5:21121"),
            ("[2001:db8::1]:21116", "http://[2001:db8::1]:21121"),
            ("2001:db8::1", "http://[2001:db8::1]:21121"),
        ] {
            assert_eq!(get_api_server_(String::new(), id_server.to_owned()), api, "{id_server}");
        }
        assert_eq!(
            get_api_server_("https://api.example.com".to_owned(), "desk.example.com".to_owned()),
            "https://api.example.com"
        );
    }

    /// An https API address keeps the port the admin gave: a server with
    /// TLS on its API port is reached there, not on 443.
    #[test]
    fn an_https_api_address_keeps_its_port() {
        for api in [
            "https://desk.example.com:21114",
            "https://desk.example.com:21443",
            "http://desk.example.com:21114",
            "https://[2001:db8::1]:21114",
        ] {
            assert_eq!(get_api_server(api.to_owned(), String::new()), api);
            assert_eq!(get_api_server(format!("{api}/"), String::new()), api);
        }
    }

    /// The control_permissions bits that set each permission to `value` (1 off, 2 on).
    fn control_bits(permissions: &[Permission], value: u64) -> u64 {
        permissions
            .iter()
            .fold(0, |bits, p| bits | value << (2 * p.value() as u64))
    }

    #[test]
    fn control_permissions_from_the_server_only_turn_permissions_off() {
        let off = control_bits(&[Permission::file, Permission::clipboard], 1);
        assert_eq!(get_control_permission(off, Permission::file), Some(false));
        assert_eq!(get_control_permission(off, Permission::clipboard), Some(false));
        assert_eq!(get_control_permission(off, Permission::keyboard), None);

        // An enable bit leaves the permission to the device's own setting.
        let on = control_bits(&[Permission::file, Permission::keyboard, Permission::privacy_mode], 2);
        assert_eq!(get_control_permission(on, Permission::file), None);
        assert_eq!(get_control_permission(on, Permission::keyboard), None);
        assert_eq!(get_control_permission(on, Permission::privacy_mode), None);

        // 3 is invalid and reads as not set.
        let invalid = control_bits(&[Permission::audio], 3);
        assert_eq!(get_control_permission(invalid, Permission::audio), None);
    }

    #[test]
    fn connection_manager_switches_cannot_turn_on_what_the_server_turned_off() {
        let names = [
            ("keyboard", Permission::keyboard),
            ("clipboard", Permission::clipboard),
            ("audio", Permission::audio),
            ("file", Permission::file),
            ("restart", Permission::restart),
            ("recording", Permission::recording),
            ("block_input", Permission::block_input),
            ("privacy_mode", Permission::privacy_mode),
        ];
        for (name, permission) in names {
            assert_eq!(cm_switch_control_permission(name), Some(permission), "{name}");
            let off = control_bits(&[permission], 1);
            assert!(cm_switch_blocked_by_server(Some(off), name), "{name} off");
            let on = control_bits(&[permission], 2);
            assert!(!cm_switch_blocked_by_server(Some(on), name), "{name} on");
            assert!(!cm_switch_blocked_by_server(Some(0), name), "{name} not set");
            assert!(!cm_switch_blocked_by_server(None, name), "{name} without server permissions");
        }
        // Another permission turned off does not block this switch.
        let file_off = control_bits(&[Permission::file], 1);
        assert!(!cm_switch_blocked_by_server(Some(file_off), "clipboard"));
        // A name without a control permission is never blocked.
        assert!(!cm_switch_blocked_by_server(Some(u64::MAX), "unknown"));
    }

    #[test]
    fn display_versions_are_stable_releases_only() {
        assert_eq!(display_version_from_release_id("v1.4.6").unwrap(), "1.4.6");
        for release_id in ["v1.4.6-rc1", "nightly", "v9223372036854775807.1.1"] {
            assert!(display_version_from_release_id(release_id).is_err());
        }
    }

    /// The interval of the tests below.
    const TICK: Duration = Duration::from_millis(200);

    fn interval_maker() -> Interval {
        interval(TICK)
    }

    fn interval_at_maker() -> Interval {
        interval_at(Instant::now() + TICK, TICK)
    }

    #[test]
    fn untrusted_peer_id_validation() {
        let cases = [
            ("123456789", true),
            ("m\u{00FC}nchen-pc", true),
            ("192.168.1.10:21118", true),
            ("9123456234@public", true),
            (
                r#"1" & oWS.Run("cmd.exe /k whoami /priv",1,False) & ""#,
                false,
            ),
            ("", false),
            ("peer id", false),
            ("peer\nid", false),
            ("peer/id", false),
            ("peer?id", false),
        ];

        for (id, expected) in cases {
            assert_eq!(is_valid_untrusted_peer_id(id), expected, "{id:?}");
        }
    }

    // ThrottledInterval tick at the same time as tokio interval, if no sleeps
    #[allow(non_snake_case)]
    #[tokio::test]
    async fn test_RustDesk_interval() {
        let base_intervals = [interval_maker, interval_at_maker];
        for maker in base_intervals.into_iter() {
            let mut tokio_timer = maker();
            let mut tokio_times = Vec::new();
            let mut timer = rustdesk_interval(maker());
            let mut times = Vec::new();
            while tokio_times.len() < 10 || times.len() < 10 {
                tokio::select! {
                    _ = timer.tick() => times.push(Instant::now()),
                    _ = tokio_timer.tick() => tokio_times.push(Instant::now()),
                }
            }
            let apart = |(a, b): (&Instant, &Instant)| (*a).max(*b) - (*a).min(*b);
            assert!(
                times.len().abs_diff(tokio_times.len()) <= 1
                    && times.iter().zip(&tokio_times).all(|pair| apart(pair) <= TICK),
                "{times:?} {tokio_times:?}"
            );
        }
    }

    // After a sleep tokio's interval makes up for the ticks it missed, all at
    // once. ThrottledInterval never ticks twice within one interval.
    #[allow(non_snake_case)]
    #[tokio::test]
    async fn test_RustDesk_interval_sleep() {
        let base_intervals = [interval_maker, interval_at_maker];
        for (i, maker) in base_intervals.into_iter().enumerate() {
            let mut timer = rustdesk_interval(maker());
            let mut times = Vec::new();
            sleep(TICK * 3).await;
            while times.len() < 5 {
                timer.tick().await;
                times.push(Instant::now());
            }
            // Half an interval leaves room for a busy computer
            assert!(
                times.windows(2).all(|t| t[1] - t[0] >= TICK / 2),
                "test: {i}, {times:?}"
            );
        }
    }

    #[test]
    fn test_is_public() {
        // Test URLs containing "rustdesk.com/"
        assert!(is_public("https://rustdesk.com/"));
        assert!(is_public("https://www.rustdesk.com/"));
        assert!(is_public("https://api.rustdesk.com/v1"));
        assert!(is_public("https://API.RUSTDESK.COM/v1"));
        assert!(is_public("https://rustdesk.com/path"));

        // Test URLs ending with "rustdesk.com"
        assert!(is_public("rustdesk.com"));
        assert!(is_public("https://rustdesk.com"));
        assert!(is_public("https://RustDesk.com"));
        assert!(is_public("http://www.rustdesk.com"));
        assert!(is_public("https://api.rustdesk.com"));

        // Test non-public URLs
        assert!(!is_public("https://example.com"));
        assert!(!is_public("https://custom-server.com"));
        assert!(!is_public("http://192.168.1.1"));
        assert!(!is_public("localhost"));
        assert!(!is_public("https://rustdesk.computer.com"));
        assert!(!is_public("rustdesk.comhello.com"));
    }

    #[test]
    fn test_is_public_matches_rustdesk_root_domain() {
        assert!(is_public("rustdesk.com/"));
        assert!(is_public("rustdesk.com:21117"));
        assert!(is_public("api.rustdesk.com:21117"));
        assert!(!is_public("hello-rustdesk.com"));
        assert!(!is_public("api.rustdesk.com.evil.test"));
        assert!(!is_public("https://rustdesk.com@evil.test"));
    }

    #[test]
    fn oidc_retry_logs_omit_error_details() {
        let auth_url = "https://example.test/tenant/api/oidc/auth";
        let redirect_error = "too many redirects for https://idp.test/login?ticket=sample-ticket";
        assert!(!api_error_for_log(auth_url, redirect_error).contains("sample-ticket"));

        let detail = "failed to poll https://example.test/?code=sample-code";
        let url = "https://example.test/tenant/api/oidc/auth-query?id=sample-id";
        assert!(!api_error_for_log(url, detail).contains("sample-code"));
        assert_eq!(
            api_error_for_log("https://example.test/api/version", detail),
            detail
        );
    }

    #[test]
    fn test_should_use_tcp_proxy_for_api_url() {
        assert!(should_use_tcp_proxy_for_api_url(
            "https://admin.example.com/api/login",
            "https://admin.example.com"
        ));
        assert!(should_use_tcp_proxy_for_api_url(
            "https://admin.example.com:21114/api/login",
            "https://admin.example.com"
        ));
        assert!(!should_use_tcp_proxy_for_api_url(
            "https://api.telegram.org/bot123/sendMessage",
            "https://admin.example.com"
        ));
        assert!(!should_use_tcp_proxy_for_api_url(
            "https://admin.rustdesk.com/api/login",
            "https://admin.rustdesk.com"
        ));
        assert!(!should_use_tcp_proxy_for_api_url(
            "https://admin.example.com/api/login",
            "not a url"
        ));
        assert!(!should_use_tcp_proxy_for_api_url(
            "not a url",
            "https://admin.example.com"
        ));
    }

    #[test]
    fn test_get_tcp_proxy_addr_normalizes_bare_ipv6_host() {
        let _config = crate::ipc::device_key_tests::lock();
        struct RestoreCustomRendezvousServer(String);

        impl Drop for RestoreCustomRendezvousServer {
            fn drop(&mut self) {
                Config::set_option(
                    keys::OPTION_CUSTOM_RENDEZVOUS_SERVER.to_string(),
                    self.0.clone(),
                );
            }
        }

        let _restore = RestoreCustomRendezvousServer(Config::get_option(
            keys::OPTION_CUSTOM_RENDEZVOUS_SERVER,
        ));
        Config::set_option(
            keys::OPTION_CUSTOM_RENDEZVOUS_SERVER.to_string(),
            "1:2".to_string(),
        );

        assert_eq!(get_tcp_proxy_addr(), format!("[1:2]:{RENDEZVOUS_PORT}"));
    }

    #[tokio::test]
    async fn test_http_request_via_tcp_proxy_rejects_invalid_header_json() {
        let result = http_request_via_tcp_proxy("not a url", "get", None, "{").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_http_request_via_tcp_proxy_rejects_non_object_header_json() {
        let err = http_request_via_tcp_proxy("not a url", "get", None, "[]")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP header information parsing failed!"));
    }

    #[test]
    fn test_parse_json_header_entries_preserves_single_content_type() {
        let headers = parse_json_header_entries(
            r#"{"Content-Type":"text/plain","Authorization":"Bearer token"}"#,
        )
        .unwrap();

        assert_eq!(
            headers
                .iter()
                .filter(|entry| entry.name.eq_ignore_ascii_case("Content-Type"))
                .count(),
            1
        );
        assert_eq!(
            headers
                .iter()
                .find(|entry| entry.name.eq_ignore_ascii_case("Content-Type"))
                .map(|entry| entry.value.as_str()),
            Some("text/plain")
        );
    }

    #[test]
    fn test_parse_json_header_entries_does_not_add_default_content_type() {
        let headers = parse_json_header_entries(r#"{"Authorization":"Bearer token"}"#).unwrap();

        assert!(!headers
            .iter()
            .any(|entry| entry.name.eq_ignore_ascii_case("Content-Type")));
    }

    #[test]
    fn test_parse_simple_header_respects_custom_content_type() {
        let headers = parse_simple_header("Content-Type: text/plain");

        assert_eq!(
            headers
                .iter()
                .filter(|entry| entry.name.eq_ignore_ascii_case("Content-Type"))
                .count(),
            1
        );
        assert_eq!(
            headers
                .iter()
                .find(|entry| entry.name.eq_ignore_ascii_case("Content-Type"))
                .map(|entry| entry.value.as_str()),
            Some("text/plain")
        );
    }

    #[test]
    fn test_parse_simple_header_preserves_non_content_type_header() {
        let headers = parse_simple_header("Authorization: Bearer token");

        assert!(headers.iter().any(|entry| {
            entry.name.eq_ignore_ascii_case("Authorization")
                && entry.value.as_str() == "Bearer token"
        }));
        assert_eq!(
            headers
                .iter()
                .filter(|entry| entry.name.eq_ignore_ascii_case("Content-Type"))
                .count(),
            1
        );
        assert_eq!(
            headers
                .iter()
                .find(|entry| entry.name.eq_ignore_ascii_case("Content-Type"))
                .map(|entry| entry.value.as_str()),
            Some("application/json")
        );
    }

    const ENVELOPE_HEADER: &str =
        "Authorization: Bearer token\nX-NeoDesk-Envelope: 1\nX-NeoDesk-Device: 123456789";

    #[test]
    fn test_parse_simple_header_keeps_every_line() {
        let headers = parse_simple_header(ENVELOPE_HEADER);

        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|entry| (entry.name.as_str(), entry.value.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("Content-Type", "application/json"),
                ("Authorization", "Bearer token"),
                ("X-NeoDesk-Envelope", "1"),
                ("X-NeoDesk-Device", "123456789"),
            ]
        );
    }

    #[tokio::test]
    async fn test_post_request_sends_every_header_line() {
        use hbb_common::tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/devices/cli", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut buf).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&request).to_ascii_lowercase()
        });

        post_request_(
            &url,
            &url,
            "{}".to_owned(),
            ENVELOPE_HEADER,
            Some(TlsType::Rustls),
            Some(false),
            Some(false),
        )
        .await
        .unwrap();

        let request = server.await.unwrap();
        for line in [
            "\r\nauthorization: bearer token\r\n",
            "\r\nx-neodesk-envelope: 1\r\n",
            "\r\nx-neodesk-device: 123456789\r\n",
        ] {
            assert!(request.contains(line), "{line:?} missing in {request:?}");
        }
    }

    #[test]
    fn test_tcp_proxy_log_target_redacts_query_only() {
        assert_eq!(
            tcp_proxy_log_target("https://example.com/api/heartbeat?token=secret"),
            "https://example.com/api/heartbeat"
        );
    }

    #[test]
    fn test_tcp_proxy_log_target_brackets_ipv6_host_with_port() {
        assert_eq!(
            tcp_proxy_log_target("https://[2001:db8::1]:21114/api/heartbeat?token=secret"),
            "https://[2001:db8::1]:21114/api/heartbeat"
        );
    }

    #[test]
    fn test_http_proxy_response_to_json() {
        let mut resp = HttpProxyResponse {
            status: 200,
            body: br#"{"ok":true}"#.to_vec().into(),
            ..Default::default()
        };
        resp.headers.push(HeaderEntry {
            name: "Content-Type".into(),
            value: "application/json".into(),
            ..Default::default()
        });

        let json = http_proxy_response_to_json(resp).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["status_code"], 200);
        assert_eq!(value["headers"]["content-type"], "application/json");
        assert_eq!(value["body"], r#"{"ok":true}"#);

        let err = http_proxy_response_to_json(HttpProxyResponse {
            error: "dial failed".into(),
            ..Default::default()
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("TCP proxy error: dial failed"));
    }

    #[test]
    fn test_uni_link_accepts_legacy_rustdesk_scheme() {
        assert!(is_supported_uni_link("neodesk://123456789"));
        assert!(is_supported_uni_link("rustdesk://123456789"));
        assert!(is_supported_uni_link("RustDesk://123456789/r"));
        assert!(!is_supported_uni_link("https://example.com"));
        assert!(!is_supported_uni_link("rustdesk:123"));
        assert!(is_empty_uni_link("neodesk://"));
        assert!(is_empty_uni_link("rustdesk:///"));
        assert!(!is_empty_uni_link("rustdesk://123"));
    }

    #[test]
    fn test_mouse_event_constants_and_mask_layout() {
        use super::input::*;

        // Verify MOUSE_TYPE constants are unique and within the mask range.
        let types = [
            MOUSE_TYPE_MOVE,
            MOUSE_TYPE_DOWN,
            MOUSE_TYPE_UP,
            MOUSE_TYPE_WHEEL,
            MOUSE_TYPE_TRACKPAD,
            MOUSE_TYPE_MOVE_RELATIVE,
        ];

        let mut seen = std::collections::HashSet::new();
        for t in types.iter() {
            assert!(seen.insert(*t), "Duplicate mouse type: {}", t);
            assert_eq!(
                *t & MOUSE_TYPE_MASK,
                *t,
                "Mouse type {} exceeds mask {}",
                t,
                MOUSE_TYPE_MASK
            );
        }

        // The mask layout is: lower 3 bits for type, upper bits for buttons (shifted by 3).
        let combined_mask = MOUSE_TYPE_DOWN | ((MOUSE_BUTTON_LEFT | MOUSE_BUTTON_RIGHT) << 3);
        assert_eq!(combined_mask & MOUSE_TYPE_MASK, MOUSE_TYPE_DOWN);
        assert_eq!(combined_mask >> 3, MOUSE_BUTTON_LEFT | MOUSE_BUTTON_RIGHT);
    }

    /// An API server for one test at a time, set in memory only. Nothing
    /// listens on port 9, so a request that leaves this process fails.
    struct TestApiServer(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    const TEST_API: &str = "http://127.0.0.1:9";

    impl TestApiServer {
        fn set() -> Self {
            Self::set_to(TEST_API)
        }

        fn set_to(api: &str) -> Self {
            let guard = crate::ipc::device_key_tests::lock();
            config::OVERWRITE_SETTINGS
                .write()
                .unwrap()
                .insert("api-server".to_owned(), api.to_owned());
            // The fallback decision reads the api server from ui_interface's
            // options cache, so it has to reflect the overwrite we just set.
            crate::ui_interface::refresh_options();
            TestApiServer(guard)
        }
    }

    /// An API server that did not answer over HTTP while the TCP proxy did
    /// is asked through the proxy first from then on, without waiting for
    /// HTTP again. When the proxy fails, HTTP is tried again.
    #[tokio::test]
    async fn calls_go_to_the_tcp_proxy_first_after_http_did_not_answer() {
        let _api = TestApiServer::set();
        forget_unreachable_over_http();
        let url = format!("{TEST_API}/api/ab/settings");
        let http_calls = Arc::new(Mutex::new(0));
        let call = |http_ok: bool, tcp_ok: bool| {
            let http_calls = http_calls.clone();
            let url = url.clone();
            async move {
                with_tcp_proxy_fallback(
                    &url,
                    "POST",
                    async {
                        *http_calls.lock().unwrap() += 1;
                        if http_ok {
                            Ok((200, "http".to_owned()))
                        } else {
                            Err(anyhow!("no answer"))
                        }
                    },
                    async {
                        if tcp_ok {
                            Ok("tcp".to_owned())
                        } else {
                            Err(anyhow!("proxy down"))
                        }
                    },
                )
                .await
            }
        };

        // HTTP answers: nothing is remembered
        assert_eq!(call(true, true).await.unwrap(), "http");
        assert_eq!(call(true, true).await.unwrap(), "http");
        assert_eq!(*http_calls.lock().unwrap(), 2);

        // HTTP does not answer, the proxy does: the next call skips HTTP
        assert_eq!(call(false, true).await.unwrap(), "tcp");
        assert_eq!(*http_calls.lock().unwrap(), 3);
        assert_eq!(call(true, true).await.unwrap(), "tcp");
        assert_eq!(*http_calls.lock().unwrap(), 3, "HTTP was tried again");
        // Another server's calls are not affected
        assert!(!unreachable_over_http("http://127.0.0.1:10/api/ab/settings"));

        // The proxy fails: HTTP is tried, and first again from then on
        assert_eq!(call(true, false).await.unwrap(), "http");
        assert_eq!(*http_calls.lock().unwrap(), 4);
        assert_eq!(call(true, true).await.unwrap(), "http");
        assert_eq!(*http_calls.lock().unwrap(), 5);
    }

    /// A request to a plain http URL that fails is not sent again with other
    /// TLS settings: one connection, not three.
    #[tokio::test]
    async fn a_failed_plain_http_request_is_not_repeated_for_tls() {
        assert!(tries_other_tls("https://desk.example.com/api/ab"));
        assert!(!tries_other_tls("http://desk.example.com:21121/api/ab"));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/ab", listener.local_addr().unwrap());
        let (seen, connections) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                // Closed without an answer
                drop(stream);
                if seen.send(()).is_err() {
                    break;
                }
            }
        });
        let answer = get_http_response_async(&url, &url, "get", None, "{}", None, None, None).await;
        assert!(answer.is_err());
        let answer = post_request_(&url, &url, "{}".to_owned(), "", None, None, None).await;
        assert!(answer.is_err());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(connections.try_iter().count(), 2);
    }

    /// A server without a telemetry key (RustDesk Server Pro answers 404)
    /// gets the Devices tab's calls as they are: from the window itself,
    /// with the account token, without an envelope. The key is not asked
    /// for again with the next call.
    #[test]
    fn a_server_without_a_telemetry_key_gets_the_calls_unsealed() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let _api = TestApiServer::set_to(&api);
        assert!(!seals_neodesk_requests());
        let (seen, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = stream.read(&mut buf).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..read]);
                }
                let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                let answer = if request.starts_with("get /api/telemetry/key?nonce=") {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    let body = r#"{"total":1,"data":[{"id":"525129550"}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                // Noted before the answer goes out: the test reads the
                // requests as soon as the last answer is in
                if seen.send(request).is_err() {
                    break;
                }
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });

        let header = json!({"Authorization": "Bearer t0k"}).to_string();
        for path in [
            "/api/peers?current=1&pageSize=100",
            "/api/users?current=1&pageSize=100",
        ] {
            let answer =
                http_request_sync(format!("{api}{path}"), "get".to_owned(), None, header.clone())
                    .expect("an answer, not an error");
            let answer: Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(answer["status_code"], 200, "{path}: {answer}");
            assert_eq!(
                answer["body"],
                r#"{"total":1,"data":[{"id":"525129550"}]}"#,
                "{path}"
            );
        }
        let requests: Vec<String> = requests.try_iter().collect();
        let lines: Vec<&str> = requests
            .iter()
            .map(|request| request.lines().next().unwrap_or(""))
            .collect();
        assert!(lines[0].starts_with("get /api/telemetry/key?nonce="), "{}", lines[0]);
        assert_eq!(
            lines[1..],
            [
                "get /api/peers?current=1&pagesize=100 http/1.1",
                "get /api/users?current=1&pagesize=100 http/1.1",
            ]
        );
        for request in &requests[1..] {
            assert!(
                request.contains("\r\nauthorization: bearer t0k\r\n"),
                "{request:?}"
            );
            assert!(!request.contains("x-neodesk-"), "{request:?}");
            assert!(!request.contains("neodesk_envelope"), "{request:?}");
        }
    }

    /// A key that can't be verified and a 429 reach the window as answers it
    /// has a sentence for; whatever else stops the key stays an error.
    #[tokio::test]
    async fn the_window_learns_why_there_is_no_key_to_seal_with() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let _api = TestApiServer::set_to(&api);
        let set_key = |value: Option<&str>| {
            let mut settings = config::OVERWRITE_SETTINGS.write().unwrap();
            match value {
                Some(value) => settings.insert("key".to_owned(), value.to_owned()),
                None => settings.remove("key"),
            };
        };
        let (other_server, _) = sign::gen_keypair();
        set_key(Some(&base64::engine::general_purpose::STANDARD.encode(other_server.0)));
        let signed_by_somebody = json!({
            "key_id": "1",
            "public_key": "AAAA",
            "signature": base64::engine::general_purpose::STANDARD.encode([7u8; 80]),
        })
        .to_string();
        let answers = [
            ("200 OK", signed_by_somebody.as_str()),
            ("429 Too Many Requests", "slow down"),
            ("200 OK", "<html>Sign in to the guest network</html>"),
            ("403 Forbidden", ""),
        ]
        .map(|(status, body)| {
            format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
        });
        std::thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let read = stream.read(&mut [0u8; 4096]).unwrap();
                assert!(read > 0);
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        let url = format!("{api}/api/peers");
        let mut told = Vec::new();
        for _ in 0..4 {
            crate::hbbs_http::neodesk::forget_telemetry_server_key();
            told.push(sealed_http_request(&url, "GET", None, "{}").await.ok().map(|answer| {
                let answer: Value = serde_json::from_str(&answer).unwrap();
                (answer["status_code"].as_u64().unwrap(), answer["body"].as_str().unwrap().to_owned())
            }));
        }
        set_key(None);
        assert_eq!(
            told[0],
            Some((503, json!({"error": "neodesk_key_refused"}).to_string()))
        );
        assert_eq!(told[1].as_ref().map(|(status, _)| *status), Some(429));
        assert_eq!(told[2..], [None, None]);
    }

    /// In format 2 nobody signed these answers. The window gets to see the two
    /// that only say that nothing was done, and no other.
    #[test]
    fn only_a_busy_and_a_rejected_unsealed_answer_reach_the_window() {
        let _api = TestApiServer::set();
        let reply = ReplyKey::OneTime(crate::telemetry_hybrid::Reply {
            key: hbb_common::hybrid::PrivateKey::generate().unwrap(),
            server_key: [0; 32],
        });
        for (status, body, shown) in [
            (429, "slow down", true),
            (401, r#"{"error":"secure_envelope_rejected"}"#, true),
            (401, r#"{"error":"Invalid token"}"#, false),
            (200, r#"{"total":0,"data":[]}"#, false),
            (502, "", false),
        ] {
            let answer = json!({"status_code": status, "headers": {}, "body": body}).to_string();
            let seen = unwrap_neodesk_http_response(answer.clone(), &reply);
            assert_eq!(seen.ok(), shown.then_some(Some(answer)), "{status} {body}");
        }
    }

    /// The same answer from a server whose signed key the app had today is an
    /// error: the call is not sent, and the next one asks for the key again.
    #[test]
    fn a_server_that_had_a_telemetry_key_gets_no_call_without_it() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let _api = TestApiServer::set_to(&api);
        crate::hbbs_http::neodesk::forget_telemetry_server_key();
        let set = |settings: &std::sync::RwLock<std::collections::HashMap<String, String>>, name: &str, value: Option<String>| {
            let mut settings = settings.write().unwrap();
            match value {
                Some(value) => settings.insert(name.to_owned(), value),
                None => settings.remove(name),
            };
        };
        let now = hbb_common::get_time() / 1000;
        set(&config::OVERWRITE_SETTINGS, "key", Some("server=".to_owned()));
        set(
            &config::OVERWRITE_LOCAL_SETTINGS,
            "neodesk-telemetry-key-signed",
            Some(format!("server= {now}")),
        );
        let (seen, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut buf = [0u8; 4096];
                let read = stream.read(&mut buf).unwrap();
                let line = String::from_utf8_lossy(&buf[..read]).lines().next().unwrap_or("").to_owned();
                if seen.send(line).is_err() {
                    break;
                }
                stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
        });
        let header = json!({"Authorization": "Bearer t0k"}).to_string();
        let answers: Vec<_> = (0..2)
            .map(|_| http_request_sync(format!("{api}/api/peers"), "get".to_owned(), None, header.clone()))
            .collect();
        set(&config::OVERWRITE_SETTINGS, "key", None);
        set(&config::OVERWRITE_LOCAL_SETTINGS, "neodesk-telemetry-key-signed", None);
        assert!(!answers.iter().any(|answer| {
            answer.as_ref().map_or(false, |text| text.contains("\"status_code\":404") || text.contains("\"status_code\":200"))
        }));
        let requests: Vec<String> = requests.try_iter().collect();
        assert!(requests.len() >= 2, "{requests:?}");
        for line in requests {
            assert!(line.starts_with("GET /api/telemetry/key?nonce="), "{line}");
        }
    }

    impl Drop for TestApiServer {
        fn drop(&mut self) {
            config::OVERWRITE_SETTINGS
                .write()
                .unwrap()
                .remove("api-server");
            crate::ui_interface::refresh_options();
        }
    }

    fn sequence_now() -> (String, u64) {
        let file = Config::path(format!("{}_sequence", *config::APP_NAME.read().unwrap()));
        (
            LocalConfig::get_option("neodesk-telemetry-sequence"),
            crate::hbbs_http::seal_sequence::read(&file),
        )
    }

    /// L500, L507: a process that does not run the server (the window) has
    /// the server process make the Devices tab's calls, with the account
    /// token and nothing else, and hands on its answer.
    #[tokio::test]
    async fn a_window_call_is_made_by_the_server_process() {
        let _api = TestApiServer::set();
        assert!(!seals_neodesk_requests());
        let before = sequence_now();
        let url = format!("{TEST_API}/api/users?current=1&pageSize=100&accessible=&status=1");
        let header =
            json!({"Authorization": "Bearer t0k", "Content-Type": "application/json"}).to_string();
        let asked = Arc::new(Mutex::new(None));
        let record = asked.clone();
        let answer = call_through_server_process(&url, "get", &header, |method, path, token| {
            *record.lock().unwrap() = Some((method, path, token));
            async {
                Some(Ok(
                    r#"{"status_code":200,"headers":{},"body":"{\"total\":0}"}"#.to_owned(),
                ))
            }
        })
        .await
        .unwrap();
        assert_eq!(
            asked.lock().unwrap().clone(),
            Some((
                "get".to_owned(),
                "/api/users?current=1&pageSize=100&accessible=&status=1".to_owned(),
                "Bearer t0k".to_owned()
            ))
        );
        assert!(answer.contains(r#"\"total\":0"#));
        assert_eq!(sequence_now(), before);
    }

    /// L500, L507: without a server process to ask, the window's call is not
    /// sealed here (no counter is read or written, no "device signing key
    /// unavailable") but answers with the 503 the Devices tab explains.
    #[test]
    fn a_window_call_without_a_server_process_says_so() {
        let _api = TestApiServer::set();
        let before = sequence_now();
        let answer = http_request_sync(
            format!("{TEST_API}/api/device-group/accessible?current=1&pageSize=100"),
            "get".to_owned(),
            None,
            json!({"Authorization": "Bearer t0k"}).to_string(),
        )
        .expect("an answer, not an error");
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["status_code"], 503);
        assert_eq!(
            answer["body"],
            json!({"error": "neodesk_service_unavailable"}).to_string()
        );
        assert_eq!(sequence_now(), before);
    }

    /// The window has the server process make the Devices tab's reads only,
    /// and the server process makes no other call for another process.
    #[tokio::test]
    async fn only_the_devices_tab_calls_are_made_for_another_process() {
        let _api = TestApiServer::set();
        for (method, url) in [
            ("post", format!("{TEST_API}/api/audit/conn")),
            (
                "get",
                format!("{TEST_API}/api/peers/525129550/connect-password"),
            ),
            ("put", format!("{TEST_API}/api/users")),
            ("get", format!("{TEST_API}/api/peers?id=1")),
        ] {
            let asked = Arc::new(Mutex::new(false));
            let record = asked.clone();
            let answer = call_through_server_process(&url, method, "{}", |_, _, _| {
                *record.lock().unwrap() = true;
                async { Some(Ok(String::new())) }
            })
            .await;
            assert!(answer.is_err(), "{method} {url}");
            assert!(
                !*asked.lock().unwrap(),
                "{method} {url} went to the server process"
            );
        }
        for (method, path) in [
            ("POST", "/api/audit/conn"),
            ("GET", "/api/peers/525129550/connect-password"),
            ("GET", "/api/heartbeat"),
            ("GET", "/api/onboard/join"),
            ("DELETE", "/api/peers"),
        ] {
            let refused = sealed_call_for_other_process(method, path, "Bearer t0k")
                .await
                .unwrap_err();
            assert!(
                refused.contains("no such call"),
                "{method} {path}: {refused}"
            );
        }
        let refused = sealed_call_for_other_process("GET", "/api/peers", "")
            .await
            .unwrap_err();
        assert!(refused.contains("account token"), "{refused}");
    }
}

/// Key exchange versions toward the signal server (neodeskapp/neodesk#728), against stand-ins
/// for a server from before versions, one at version 1 and one from the future.
#[cfg(test)]
mod kx_tests {
    use super::*;
    use hbb_common::tcp::{Encrypt, FramedStream, KxTranscript, KX_PARAMS_DOMAIN};

    async fn rendezvous_stub<F, Fut>(serve: F) -> String
    where
        F: FnOnce(FramedStream) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let host = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            if let Ok((stream, addr)) = listener.accept().await {
                serve(FramedStream::from(stream, addr)).await;
            }
        });
        host
    }

    fn server_key() -> (String, sign::SecretKey) {
        let (pk, sk) = sign::gen_keypair();
        (crate::encode64(pk.0), sk)
    }

    fn signed_key_exchange(pk: &box_::PublicKey, sk: &sign::SecretKey, version: u32) -> KeyExchange {
        let params = KxParams {
            pk: pk.0.to_vec().into(),
            version,
            ..Default::default()
        };
        let mut payload = KX_PARAMS_DOMAIN.to_vec();
        payload.extend_from_slice(&params.write_to_bytes().unwrap());
        KeyExchange {
            keys: vec![sign::sign(&pk.0, sk).into()],
            version,
            signed_params: sign::sign(&payload, sk).into(),
            ..Default::default()
        }
    }

    async fn connect(host: &str) -> Stream {
        hbb_common::socket_client::connect_tcp(host.to_owned(), 3000)
            .await
            .unwrap()
    }

    /// A signal server that advertises `advertised` (signed when `signed`), runs the version the
    /// client picked as neodesk-server does, and answers one TestNatRequest with its serial.
    /// Returns the host and the version the client picked.
    async fn signal_stub(
        sk: sign::SecretKey,
        advertised: u32,
        signed: bool,
    ) -> (String, tokio::sync::oneshot::Receiver<u32>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let host = rendezvous_stub(move |mut s| async move {
            let (mut eph_pk, eph_sk) = box_::gen_keypair();
            let ex = if signed {
                eph_pk.0[31] |= 0x80;
                signed_key_exchange(&eph_pk, &sk, advertised)
            } else {
                KeyExchange {
                    keys: vec![sign::sign(&eph_pk.0, &sk).into()],
                    ..Default::default()
                }
            };
            let mut msg = RendezvousMessage::new();
            msg.set_key_exchange(ex);
            s.send(&msg).await.unwrap();
            let reply = s.next_timeout(3000).await.unwrap().unwrap();
            let Some(rendezvous_message::Union::KeyExchange(ex)) =
                RendezvousMessage::parse_from_bytes(&reply).unwrap().union
            else {
                panic!("expected the client's key exchange");
            };
            let shared = Encrypt::decode(&ex.keys[1], &ex.keys[0], &eph_sk).unwrap();
            let t = KxTranscript {
                initiator_pk: &ex.keys[0],
                responder_pk: &eph_pk.0,
                advertised,
                picked: ex.version,
            };
            if ex.version == 0 {
                s.set_key(shared);
            } else {
                s.set_key_split(shared, false, &t).unwrap();
            }
            tx.send(ex.version).ok();
            let request = s.next_timeout(3000).await.unwrap().unwrap();
            let Some(rendezvous_message::Union::TestNatRequest(nat)) =
                RendezvousMessage::parse_from_bytes(&request).unwrap().union
            else {
                panic!("expected the client's nat request");
            };
            let mut msg = RendezvousMessage::new();
            msg.set_test_nat_response(TestNatResponse {
                port: nat.serial,
                ..Default::default()
            });
            s.send(&msg).await.unwrap();
        })
        .await;
        (host, rx)
    }

    /// One request and its answer through the secured stream: both directions decrypt.
    async fn round_trip(conn: &mut Stream) {
        let mut msg = RendezvousMessage::new();
        msg.set_test_nat_request(TestNatRequest {
            serial: 7,
            ..Default::default()
        });
        conn.send(&msg).await.unwrap();
        let reply = conn.next_timeout(3000).await.unwrap().unwrap();
        let Some(rendezvous_message::Union::TestNatResponse(nat)) =
            RendezvousMessage::parse_from_bytes(&reply).unwrap().union
        else {
            panic!("expected the server's nat response");
        };
        assert_eq!(nat.port, 7);
    }

    #[tokio::test]
    async fn a_version_1_server_gets_version_1_and_data_crosses_both_ways() {
        let (key, sk) = server_key();
        let (host, picked) = signal_stub(sk, 1, true).await;
        let mut conn = connect(&host).await;
        secure_tcp(&mut conn, &key).await.unwrap();
        assert!(conn.is_secured());
        assert_eq!(picked.await.unwrap(), 1);
        round_trip(&mut conn).await;
    }

    /// Whatever arrives in place of the server's key exchange ends the
    /// connection, and nothing goes out on it.
    #[tokio::test]
    async fn without_the_servers_key_exchange_the_connection_ends() {
        let (key, _) = server_key();
        let mut other = RendezvousMessage::new();
        other.set_test_nat_response(TestNatResponse::default());
        for (case, first) in [
            ("another message", Some(other.write_to_bytes().unwrap())),
            ("an empty message", Some(Vec::new())),
            ("no message of the protocol", Some(vec![0xff; 40])),
            ("the connection's end", None),
        ] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let host = rendezvous_stub(move |mut s| async move {
                if let Some(first) = first {
                    s.send_raw(first).await.unwrap();
                    tx.send(s.next_timeout(3000).await.is_none()).unwrap();
                } else {
                    tx.send(true).unwrap();
                }
            })
            .await;
            let mut conn = connect(&host).await;
            let err = secure_tcp(&mut conn, &key).await.expect_err(case).to_string();
            // The words that keep the window from trying again by itself
            assert!(err.starts_with("Handshake failed"), "{case}: {err}");
            assert!(!conn.is_secured(), "{case}");
            drop(conn);
            assert!(rx.await.unwrap(), "something went out after {case}");
        }
    }

    #[tokio::test]
    async fn a_server_from_before_versions_still_connects_at_version_0() {
        let (key, sk) = server_key();
        let (host, picked) = signal_stub(sk, 0, false).await;
        let mut conn = connect(&host).await;
        secure_tcp(&mut conn, &key).await.unwrap();
        assert_eq!(picked.await.unwrap(), 0);
        round_trip(&mut conn).await;
    }

    #[tokio::test]
    async fn a_newer_server_gets_the_highest_version_both_speak() {
        let (key, sk) = server_key();
        let (host, picked) = signal_stub(sk, 3, true).await;
        let mut conn = connect(&host).await;
        secure_tcp(&mut conn, &key).await.unwrap();
        assert_eq!(picked.await.unwrap(), hbb_common::tcp::KX_VERSION_LATEST);
        round_trip(&mut conn).await;
    }

    /// Every way of lowering or forging the server's version is refused before the client
    /// answers, so nothing goes out under a version the server did not sign.
    #[tokio::test]
    async fn a_tampered_version_is_refused_before_the_reply() {
        let (key, sk) = server_key();
        let (mut eph_pk, _) = box_::gen_keypair();
        eph_pk.0[31] |= 0x80;
        let (other_pk, _) = box_::gen_keypair();
        let (_, other_sk) = sign::gen_keypair();
        for case in [
            "missing_signature",
            "stripped_version_and_signature",
            "lowered_version",
            "raised_version",
            "replaced_public_key",
            "invalid_signature",
            "wrong_signer",
            "undomained_params",
            "signed_id_pk_as_params",
        ] {
            let mut ex = signed_key_exchange(&eph_pk, &sk, 1);
            match case {
                "missing_signature" => ex.signed_params = Default::default(),
                "stripped_version_and_signature" => {
                    ex.signed_params = Default::default();
                    ex.version = 0;
                }
                "lowered_version" => ex.version = 0,
                "raised_version" => ex.version = 2,
                "replaced_public_key" => ex.keys[0] = sign::sign(&other_pk.0, &sk).into(),
                "invalid_signature" => {
                    let mut signed = ex.signed_params.to_vec();
                    signed[0] ^= 1;
                    ex.signed_params = signed.into();
                }
                "wrong_signer" => {
                    ex.signed_params = signed_key_exchange(&eph_pk, &other_sk, 1).signed_params
                }
                "undomained_params" => {
                    let params = KxParams {
                        pk: eph_pk.0.to_vec().into(),
                        version: 1,
                        ..Default::default()
                    };
                    ex.signed_params = sign::sign(&params.write_to_bytes().unwrap(), &sk).into();
                }
                "signed_id_pk_as_params" => {
                    // The server signs IdPk with the same key; its `id` sits where `pk` does.
                    let mut pk = [0x2au8; 32];
                    pk[30] = 0xc2;
                    pk[31] = 0xaa;
                    let id_pk = IdPk {
                        id: String::from_utf8(pk.to_vec()).unwrap(),
                        pk: vec![7u8; 32].into(),
                        ..Default::default()
                    };
                    ex.keys[0] = sign::sign(&pk, &sk).into();
                    ex.version = 0;
                    ex.signed_params = sign::sign(&id_pk.write_to_bytes().unwrap(), &sk).into();
                }
                _ => unreachable!(),
            }
            let mut msg = RendezvousMessage::new();
            msg.set_key_exchange(ex);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let host = rendezvous_stub(move |mut s| async move {
                s.send(&msg).await.unwrap();
                tx.send(s.next_timeout(3000).await.is_none()).unwrap();
            })
            .await;
            let mut conn = connect(&host).await;
            assert!(secure_tcp(&mut conn, &key).await.is_err(), "accepted {case}");
            assert!(!conn.is_secured());
            drop(conn);
            assert!(rx.await.unwrap(), "replied to {case}");
        }
    }

    /// A server that offers version 2 beside version 1.
    #[tokio::test]
    async fn a_server_that_offers_version_2_gets_it() {
        // The app doesn't enforce the minimum here, whatever it is
        let _min = crate::kx_minimum::test_minimum(3);
        let (key, sk) = server_key();
        let host = rendezvous_stub(move |mut s| async move {
            let (mut eph_pk, _) = box_::gen_keypair();
            eph_pk.0[31] |= 0x80;
            let kem = hbb_common::hybrid::PrivateKey::generate().unwrap();
            let params = KxParams {
                pk: eph_pk.0.to_vec().into(),
                version: 1,
                nd_kem_pk: kem.public_key().to_vec().into(),
                ..Default::default()
            };
            let payload = [KX_PARAMS_DOMAIN, &params.write_to_bytes().unwrap()].concat();
            let signed_params = sign::sign(&payload, &sk);
            let mut msg = RendezvousMessage::new();
            msg.set_key_exchange(KeyExchange {
                keys: vec![sign::sign(&eph_pk.0, &sk).into()],
                version: 1,
                signed_params: signed_params.clone().into(),
                ..Default::default()
            });
            s.send(&msg).await.unwrap();
            let reply = s.next_timeout(3000).await.unwrap().unwrap();
            let Some(rendezvous_message::Union::KeyExchange(ex)) =
                RendezvousMessage::parse_from_bytes(&reply).unwrap().union
            else {
                panic!("expected the client's key exchange");
            };
            assert!(ex.keys.is_empty() && ex.version == 0);
            let keys = kx2::respond(&kem, kx2::signed_bytes(&signed_params), &ex.nd_kem_ct).unwrap();
            s.set_session_keys(keys);
            let request = s.next_timeout(3000).await.unwrap().unwrap();
            assert!(RendezvousMessage::parse_from_bytes(&request).unwrap().has_test_nat_request());
            let mut msg = RendezvousMessage::new();
            msg.set_test_nat_response(TestNatResponse { port: 7, ..Default::default() });
            s.send(&msg).await.unwrap();
        })
        .await;
        let mut conn = connect(&host).await;
        secure_tcp(&mut conn, &key).await.unwrap();
        assert!(conn.is_secured());
        round_trip(&mut conn).await;
    }

    /// The KeyExchange neodesk-server sends for the shared vectors' fixed keys
    /// (libs/hbb_common/src/testdata/kx_vectors.json, made by neodesk-server/crypto) passes this
    /// client's check at version 1.
    #[test]
    fn the_servers_vector_key_exchange_passes_at_version_1() {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../libs/hbb_common/src/testdata/kx_vectors.json"))
                .unwrap();
        let unhex = |s: &serde_json::Value| -> Vec<u8> {
            let s = s.as_str().unwrap();
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        };
        let h = &v["handshake"];
        let Some(rendezvous_message::Union::KeyExchange(ex)) =
            RendezvousMessage::parse_from_bytes(&unhex(&h["server_message"]))
                .unwrap()
                .union
        else {
            panic!("expected a key exchange");
        };
        let rs_pk = sign::PublicKey(unhex(&h["server_sign_pk"]).try_into().unwrap());
        let their_pk = get_pk(&sign::verify(&ex.keys[0], &rs_pk).unwrap()).unwrap();
        assert_eq!(check_server_kx_version(&ex, &their_pk, &rs_pk).unwrap(), (1, Vec::new()));
        let mut lowered = ex.clone();
        lowered.version = 0;
        assert!(check_server_kx_version(&lowered, &their_pk, &rs_pk).is_err());
    }

    /// The settings keep the API address as it was typed; the window's URLs
    /// come in the form Dart gives them. Both mean the same server, and a call
    /// that isn't recognised as one to it goes out unsealed.
    #[test]
    fn a_call_is_sealed_however_the_api_address_is_written() {
        for (api, url, sealed) in [
            ("https://desk.example.com", "https://desk.example.com/api/peers?current=1", true),
            ("https://Desk.Example.com", "https://desk.example.com/api/peers", true),
            ("HTTPS://desk.example.com", "https://desk.example.com/api/peers", true),
            ("https://desk.example.com:443", "https://desk.example.com/api/peers", true),
            ("http://desk.example.com:80", "http://desk.example.com/api/peers", true),
            ("https://Desk.example.com:443/client-api", "https://desk.example.com/client-api/api/peers", true),
            ("http://10.10.10.74:21121", "http://10.10.10.74:21121/api/users", true),
            // Another server, or another place on the same one
            ("https://desk.example.com", "http://desk.example.com/api/peers", false),
            ("https://desk.example.com", "https://desk.example.com:8443/api/peers", false),
            ("https://desk.example.com", "https://desk.example.com.evil.example/api/peers", false),
            ("http://10.10.10.74:2112", "http://10.10.10.74:21121/api/peers", false),
            ("https://desk.example.com/client-api", "https://desk.example.com/client-apis/api/peers", false),
            ("", "https://desk.example.com/api/peers", false),
            // Calls that are never sealed, and none of the API
            ("https://Desk.example.com", "https://desk.example.com/api/login", false),
            ("https://desk.example.com", "https://desk.example.com/logo.png", false),
        ] {
            assert_eq!(is_sealed_api_url(url, api), sealed, "{api:?} {url}");
        }
    }

    /// An unsealed answer can hold a record up and can't refuse or store it.
    #[test]
    fn an_unsealed_answer_says_nothing_about_a_record() {
        for (status, answer, want) in [
            (401, json!({"error": "secure_envelope_rejected"}), Unsealed::NotOpened),
            (429, json!({"error": "Audit rate limit exceeded"}), Unsealed::Busy),
            (413, Value::Null, Unsealed::TooLarge),
            (200, json!({}), Unsealed::Other),
            (400, json!({"error": "Invalid conn_type"}), Unsealed::Other),
            (401, json!({"error": "unauthorized"}), Unsealed::Other),
            (404, Value::Null, Unsealed::Other),
            (502, Value::Null, Unsealed::Nobody),
        ] {
            assert_eq!(unsealed_verdict(status, &answer), want, "{status} {answer}");
        }
    }

    /// A sealed request is bound to this path, and the ID server takes no
    /// other one from the TCP proxy.
    #[test]
    #[cfg(not(target_os = "ios"))]
    fn a_tunnels_target_never_goes_out_unsealed() {
        let record = json!({"type": 2, "peer": ["1", "ana"], "target": "10.0.0.5:3389", "connections": 3});
        assert_eq!(super::in_the_clear(&record), json!({"type": 2, "peer": ["1", "ana"]}));
    }

    #[test]
    fn the_path_of_the_api_address_is_not_part_of_the_call() {
        for (api, url, want) in [
            ("https://a.example", "https://a.example/api/peers?current=1", "/api/peers?current=1"),
            ("https://a.example/client-api", "https://a.example/client-api/api/peers", "/api/peers"),
            ("https://a.example/desk/client-api/", "https://a.example/desk/client-api/api/ab?x=1", "/api/ab?x=1"),
            // Only whole segments, and nothing for another address
            ("https://a.example/api", "https://a.example/apis/api/x", "/apis/api/x"),
            ("", "https://a.example/api/peers", "/api/peers"),
            // As it goes over the wire
            ("https://a.example", "https://a.example/api/peers?name=M\u{fc}ller 100%", "/api/peers?name=M%C3%BCller%20100%"),
        ] {
            assert_eq!(path_on_api_server(&url::Url::parse(url).unwrap(), api), want, "{url}");
        }
    }
}
