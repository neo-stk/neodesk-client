use crate::ui_interface::get_option;
#[cfg(windows)]
use crate::{
    display_service,
    ipc::{connect, Data},
    platform::is_installed,
};
#[cfg(windows)]
use hbb_common::tokio;
use hbb_common::{anyhow::anyhow, bail, lazy_static, tokio::sync::oneshot, ResultType};
use serde_derive::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

// The hand-over of a prepared virtual display; plain tokio, so its tests run everywhere
#[cfg_attr(not(windows), allow(dead_code))]
pub mod preparation;
use preparation::{PendingReleases, PreparedMonitor};
#[cfg(windows)]
pub mod win_exclude_from_capture;
#[cfg(windows)]
mod win_input;
#[cfg(windows)]
pub mod win_mag;
#[cfg(windows)]
pub mod win_topmost_window;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(windows)]
mod win_virtual_display;
// The registry value privacy mode may restore; std only, its tests run on every system
#[cfg(any(windows, test))]
pub(crate) mod reg_recovery_target;
#[cfg(windows)]
pub use win_virtual_display::{check_privacy_mode, restore_reg_connectivity};

pub const INVALID_PRIVACY_MODE_CONN_ID: i32 = 0;
pub const OCCUPIED: &'static str = "Privacy occupied by another one.";
pub const TURN_OFF_OTHER_ID: &'static str =
    "Failed to turn off privacy mode that belongs to someone else.";
pub const NO_PHYSICAL_DISPLAYS: &'static str = "no_need_privacy_mode_no_physical_displays_tip";

pub const PRIVACY_MODE_IMPL_WIN_MAG: &str = "privacy_mode_impl_mag";
pub const PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE: &str =
    "privacy_mode_impl_exclude_from_capture";
pub const PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY: &str = "privacy_mode_impl_virtual_display";

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum PrivacyModeState {
    OffSucceeded,
    OffByPeer,
    OffUnknown,
}

pub trait PrivacyMode: Sync + Send {
    fn is_async_privacy_mode(&self) -> bool;

    fn init(&self) -> ResultType<()>;
    fn clear(&mut self);
    fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool>;
    fn turn_off_privacy(&mut self, conn_id: i32, state: Option<PrivacyModeState>)
        -> ResultType<()>;

    fn pre_conn_id(&self) -> i32;

    fn get_impl_key(&self) -> &str;

    #[cfg(windows)]
    fn add_prepared_virtual_display(&mut self, _display: PreparedMonitor) -> ResultType<()> {
        bail!(
            "Prepared virtual displays are unsupported for {}",
            self.get_impl_key()
        );
    }

    /// Takes a display prepared for another activation into the displays
    /// this privacy mode unplugs when it turns off, when it may be showing
    /// on that display already. False when it doesn't take it.
    fn adopt_virtual_display(&mut self, _display: &PreparedMonitor) -> bool {
        false
    }

    #[inline]
    fn check_on_conn_id(&self, conn_id: i32) -> ResultType<bool> {
        let pre_conn_id = self.pre_conn_id();
        if pre_conn_id == conn_id {
            return Ok(true);
        }
        if pre_conn_id != INVALID_PRIVACY_MODE_CONN_ID {
            bail!(OCCUPIED);
        }
        Ok(false)
    }

    #[inline]
    fn check_off_conn_id(&self, conn_id: i32) -> ResultType<()> {
        let pre_conn_id = self.pre_conn_id();
        if pre_conn_id != INVALID_PRIVACY_MODE_CONN_ID
            && conn_id != INVALID_PRIVACY_MODE_CONN_ID
            && pre_conn_id != conn_id
        {
            bail!(TURN_OFF_OTHER_ID)
        }
        Ok(())
    }
}

lazy_static::lazy_static! {
    pub static ref DEFAULT_PRIVACY_MODE_IMPL: String = {
        #[cfg(windows)]
        {
            if win_exclude_from_capture::is_supported() {
                PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE
            } else {
                if display_service::is_privacy_mode_mag_supported() {
                    PRIVACY_MODE_IMPL_WIN_MAG
                } else {
                    if is_installed() {
                        PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
                    } else {
                        ""
                    }
                }
            }.to_owned()
        }
        #[cfg(not(windows))]
        {
            #[cfg(target_os = "macos")]
            {
                macos::PRIVACY_MODE_IMPL.to_owned()
            }
            #[cfg(not(target_os = "macos"))]
            {
                "".to_owned()
            }
        }
    };

    static ref PRIVACY_MODE: Arc<Mutex<Option<Box<dyn PrivacyMode>>>> = {
        let mut cur_impl = get_option("privacy-mode-impl-key".to_owned());
        if !get_supported_privacy_mode_impl().iter().any(|(k, _)| k == &cur_impl) {
            cur_impl = DEFAULT_PRIVACY_MODE_IMPL.to_owned();
        }

        let privacy_mode = match PRIVACY_MODE_CREATOR.lock().unwrap().get(&(&cur_impl as &str)) {
            Some(creator) => Some(creator(&cur_impl)),
            None => None,
        };
        Arc::new(Mutex::new(privacy_mode))
    };
}

pub type PrivacyModeCreator = fn(impl_key: &str) -> Box<dyn PrivacyMode>;
lazy_static::lazy_static! {
    static ref PRIVACY_MODE_CREATOR: Arc<Mutex<HashMap<&'static str, PrivacyModeCreator>>> = {
        #[cfg(not(windows))]
        let mut map: HashMap<&'static str, PrivacyModeCreator> = HashMap::new();
        #[cfg(target_os = "macos")]
        {
            map.insert(macos::PRIVACY_MODE_IMPL, |impl_key: &str| {
                Box::new(macos::PrivacyModeImpl::new(impl_key))
            });
        }
        #[cfg(windows)]
        let mut map: HashMap<&'static str, PrivacyModeCreator> = HashMap::new();
        #[cfg(windows)]
        {
            if win_exclude_from_capture::is_supported() {
                map.insert(win_exclude_from_capture::PRIVACY_MODE_IMPL, |impl_key: &str| {
                    Box::new(win_exclude_from_capture::PrivacyModeImpl::new(impl_key))
                });
            } else {
                map.insert(win_mag::PRIVACY_MODE_IMPL, |impl_key: &str| {
                    Box::new(win_mag::PrivacyModeImpl::new(impl_key))
                });
            }

            map.insert(win_virtual_display::PRIVACY_MODE_IMPL, |impl_key: &str| {
                    Box::new(win_virtual_display::PrivacyModeImpl::new(impl_key))
                });
        }
        Arc::new(Mutex::new(map))
    };
}

#[inline]
pub fn init() -> Option<ResultType<()>> {
    Some(PRIVACY_MODE.lock().unwrap().as_ref()?.init())
}

#[inline]
pub fn clear() -> Option<()> {
    Some(PRIVACY_MODE.lock().unwrap().as_mut()?.clear())
}

#[inline]
pub fn switch(impl_key: &str) {
    let mut privacy_mode_lock = PRIVACY_MODE.lock().unwrap();
    if let Some(privacy_mode) = privacy_mode_lock.as_ref() {
        if privacy_mode.get_impl_key() == impl_key {
            return;
        }
    }

    if let Some(creator) = PRIVACY_MODE_CREATOR.lock().unwrap().get(impl_key) {
        *privacy_mode_lock = Some(creator(impl_key));
    }
}

fn get_supported_impl(impl_key: &str) -> String {
    let supported_impls = get_supported_privacy_mode_impl();
    if supported_impls.iter().any(|(k, _)| k == &impl_key) {
        return impl_key.to_owned();
    };
    // TODO: Is it a good idea to use fallback here? Because user do not know the fallback.
    // fallback
    let mut cur_impl = get_option("privacy-mode-impl-key".to_owned());
    if !get_supported_privacy_mode_impl()
        .iter()
        .any(|(k, _)| k == &cur_impl)
    {
        // fallback
        cur_impl = DEFAULT_PRIVACY_MODE_IMPL.to_owned();
    }
    cur_impl
}

#[cfg(windows)]
pub fn prepare_virtual_display(
    impl_key: &str,
    conn_id: i32,
) -> ResultType<Option<preparation::Preparation>> {
    const LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
    if get_supported_impl(impl_key) != PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
        || !crate::virtual_display_manager::is_amyuni_idd()
        || !crate::virtual_display_manager::is_virtual_display_supported()
        || get_privacy_mode_conn_id()
            .is_some_and(|owner| owner != INVALID_PRIVACY_MODE_CONN_ID && owner != conn_id)
    {
        return Ok(None);
    }
    let (worker, connection) = preparation::channel(give_back_display);
    std::thread::Builder::new()
        .name("privacy-prepare".to_owned())
        .spawn(move || {
            let result = crate::virtual_display_manager::amyuni_idd::prepare_privacy_monitor(
                || worker.is_cancelled(),
                &PENDING_DISPLAYS,
            );
            // Nobody takes a prepared display any more: deliver gave it back
            if let Some(result) = worker.deliver(result) {
                drain_pending_displays();
                hbb_common::throttled_log!(
                    LOG_INTERVAL,
                    debug,
                    "Privacy mode preparation ended after cancellation: {:?}",
                    result.map_err(|error| error.to_string())
                );
            }
        })?;
    Ok(Some(connection))
}

/// Displays privacy mode prepared and nobody took. They wait here until a
/// drain unplugs them: after a turn-on attempt, at turn-off, when a
/// connection closes, before the next preparation plugs one in, and at an
/// orderly exit. Never under [`PRIVACY_MODE`].
static PENDING_DISPLAYS: PendingReleases = PendingReleases::new();

/// Gives a prepared display back for the next drain. It never unplugs
/// anything itself, so it is safe under [`PRIVACY_MODE`].
fn give_back_display(display: PreparedMonitor) {
    PENDING_DISPLAYS.give(display);
}

/// Unplugs the given-back displays that can go now. Must not run under
/// [`PRIVACY_MODE`]: an unplug waits for the driver.
pub fn drain_pending_displays() {
    #[cfg(windows)]
    if !PENDING_DISPLAYS.is_empty() && crate::virtual_display_manager::is_amyuni_idd() {
        crate::virtual_display_manager::amyuni_idd::drain_prepared_monitors(&PENDING_DISPLAYS);
    }
}

pub async fn turn_on_privacy(
    impl_key: &str,
    conn_id: i32,
    #[cfg(windows)] prepared_display: Option<PreparedMonitor>,
) -> Option<ResultType<bool>> {
    #[cfg(windows)]
    if get_supported_impl(impl_key) == PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
        && crate::virtual_display_manager::is_amyuni_idd()
    {
        return turn_on_privacy_async(impl_key.to_string(), conn_id, prepared_display).await;
    }
    if is_async_privacy_mode() {
        turn_on_privacy_async(
            impl_key.to_string(),
            conn_id,
            #[cfg(windows)]
            prepared_display,
        )
        .await
    } else {
        turn_on_privacy_sync(
            impl_key,
            conn_id,
            #[cfg(windows)]
            prepared_display,
        )
    }
}

#[inline]
fn is_async_privacy_mode() -> bool {
    PRIVACY_MODE
        .lock()
        .unwrap()
        .as_ref()
        .map_or(false, |m| m.is_async_privacy_mode())
}

#[inline]
async fn turn_on_privacy_async(
    impl_key: String,
    conn_id: i32,
    #[cfg(windows)] prepared_display: Option<PreparedMonitor>,
) -> Option<ResultType<bool>> {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let res = turn_on_privacy_now(
            &impl_key,
            conn_id,
            #[cfg(windows)]
            prepared_display,
        );
        let _ = tx.send(res);
        drain_pending_displays();
    });
    // Wait at most 7.5 seconds for the result.
    // Because it may take a long time to turn on the privacy mode with amyuni idd.
    // Some laptops may take time to plug in a virtual display.
    match hbb_common::timeout(7500, rx).await {
        Ok(res) => match res {
            Ok(res) => res,
            Err(e) => Some(Err(anyhow!(e.to_string()))),
        },
        Err(e) => Some(Err(anyhow!(e.to_string()))),
    }
}

fn turn_on_privacy_sync(
    impl_key: &str,
    conn_id: i32,
    #[cfg(windows)] prepared_display: Option<PreparedMonitor>,
) -> Option<ResultType<bool>> {
    let res = turn_on_privacy_now(
        impl_key,
        conn_id,
        #[cfg(windows)]
        prepared_display,
    );
    drain_pending_displays();
    res
}

/// One turn-on attempt under [`PRIVACY_MODE`]; the caller drains the
/// displays it gave back once the lock is released.
fn turn_on_privacy_now(
    impl_key: &str,
    conn_id: i32,
    #[cfg(windows)] prepared_display: Option<PreparedMonitor>,
) -> Option<ResultType<bool>> {
    #[cfg(not(windows))]
    let prepared_display = None;
    // Check if privacy mode is already on or occupied by another one
    let mut privacy_mode_lock = PRIVACY_MODE.lock().unwrap();
    // Check or switch privacy mode implementation
    let impl_key = get_supported_impl(impl_key);
    let creator = PRIVACY_MODE_CREATOR
        .lock()
        .unwrap()
        .get(&(&impl_key as &str))
        .copied();
    turn_on_locked(
        &mut privacy_mode_lock,
        &impl_key,
        creator,
        conn_id,
        prepared_display,
        give_back_display,
    )
}

/// A prepared display that an activation doesn't hand to the
/// implementation it turns on: the privacy mode that is on takes it when
/// it may already show on it, else it is given back (`give_back`).
fn give_back_prepared(
    privacy_mode: &mut Option<Box<dyn PrivacyMode>>,
    prepared_display: Option<PreparedMonitor>,
    give_back: fn(PreparedMonitor),
) {
    if let Some(display) = prepared_display {
        if !privacy_mode
            .as_mut()
            .map_or(false, |m| m.adopt_virtual_display(&display))
        {
            give_back(display);
        }
    }
}

/// A display prepared for an activation the connection then doesn't ask
/// for (privacy mode unsupported here).
#[cfg(windows)]
pub fn give_back_prepared_display(display: PreparedMonitor) {
    give_back_prepared(
        &mut PRIVACY_MODE.lock().unwrap(),
        Some(display),
        give_back_display,
    );
    drain_pending_displays();
}

/// [`turn_on_privacy_now`] with the lock taken. A prepared display goes
/// to the implementation it turns on (which gives it back when it doesn't
/// turn on), or through [`give_back_prepared`] on every return before.
fn turn_on_locked(
    privacy_mode_lock: &mut Option<Box<dyn PrivacyMode>>,
    impl_key: &str,
    creator: Option<PrivacyModeCreator>,
    conn_id: i32,
    prepared_display: Option<PreparedMonitor>,
    give_back: fn(PreparedMonitor),
) -> Option<ResultType<bool>> {
    let mut cur_impl_key = "".to_string();
    if let Some(privacy_mode) = privacy_mode_lock.as_ref() {
        cur_impl_key = privacy_mode.get_impl_key().to_string();
        let done = match privacy_mode.check_on_conn_id(conn_id) {
            // Same peer, same implementation.
            Ok(true) if cur_impl_key == impl_key => Some(Ok(true)),
            // Same peer, switch to new implementation, or not on.
            Ok(_) => None,
            // Occupied by another peer.
            Err(error) => Some(Err(error)),
        };
        if let Some(done) = done {
            give_back_prepared(privacy_mode_lock, prepared_display, give_back);
            return Some(done);
        }
    }

    if cur_impl_key != impl_key {
        if let Some(creator) = creator {
            if let Some(privacy_mode) = privacy_mode_lock.as_mut() {
                privacy_mode.clear();
            }

            *privacy_mode_lock = Some(creator(impl_key));
        } else {
            give_back_prepared(privacy_mode_lock, prepared_display, give_back);
            return Some(Err(anyhow!("Unsupported privacy mode: {}", impl_key)));
        }
    }

    if privacy_mode_lock.is_none() {
        give_back_prepared(privacy_mode_lock, prepared_display, give_back);
        return None;
    }
    let privacy_mode = privacy_mode_lock.as_mut()?;
    // The implementation owns a prepared display from here: it gives it
    // back when it doesn't turn privacy mode on
    #[cfg(windows)]
    if let Some(display) = prepared_display {
        if let Err(error) = privacy_mode.add_prepared_virtual_display(display.clone()) {
            give_back(display);
            return Some(Err(error));
        }
    }

    // turn on privacy mode
    Some(privacy_mode.turn_on_privacy(conn_id))
}

/// After a failed turn-on: turns privacy mode off only for the session
/// that asked, so a request that found it occupied leaves the session
/// that holds it alone (the implementations refuse another session's
/// turn-off).
pub fn turn_off_after_failed_turn_on(requester: i32) -> Option<ResultType<()>> {
    let res = turn_off_after_failed_turn_on_locked(&mut PRIVACY_MODE.lock().unwrap(), requester);
    drain_pending_displays();
    res
}

fn turn_off_after_failed_turn_on_locked(
    privacy_mode_lock: &mut Option<Box<dyn PrivacyMode>>,
    requester: i32,
) -> Option<ResultType<()>> {
    let privacy_mode = privacy_mode_lock.as_mut()?;
    if privacy_mode.pre_conn_id() == INVALID_PRIVACY_MODE_CONN_ID {
        return None;
    }
    Some(privacy_mode.turn_off_privacy(requester, None))
}

pub fn turn_off_privacy(conn_id: i32, state: Option<PrivacyModeState>) -> Option<ResultType<()>> {
    let res = turn_off_privacy_locked(conn_id, state);
    drain_pending_displays();
    res
}

fn turn_off_privacy_locked(conn_id: i32, state: Option<PrivacyModeState>) -> Option<ResultType<()>> {
    Some(
        PRIVACY_MODE
            .lock()
            .unwrap()
            .as_mut()?
            .turn_off_privacy(conn_id, state),
    )
}

#[inline]
pub fn check_on_conn_id(conn_id: i32) -> Option<ResultType<bool>> {
    Some(
        PRIVACY_MODE
            .lock()
            .unwrap()
            .as_ref()?
            .check_on_conn_id(conn_id),
    )
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn set_privacy_mode_state(
    conn_id: i32,
    state: PrivacyModeState,
    impl_key: String,
    ms_timeout: u64,
) -> ResultType<()> {
    let mut c = connect(ms_timeout, "_cm").await?;
    c.send(&Data::PrivacyModeState((conn_id, state, impl_key)))
        .await
}

pub fn get_supported_privacy_mode_impl() -> Vec<(&'static str, &'static str)> {
    #[cfg(target_os = "windows")]
    {
        let mut vec_impls = Vec::new();

        if win_exclude_from_capture::is_supported() {
            vec_impls.push((
                PRIVACY_MODE_IMPL_WIN_EXCLUDE_FROM_CAPTURE,
                "privacy_mode_impl_mag_tip",
            ));
        } else {
            if display_service::is_privacy_mode_mag_supported() {
                vec_impls.push((PRIVACY_MODE_IMPL_WIN_MAG, "privacy_mode_impl_mag_tip"));
            }
        }

        if is_installed() && crate::platform::windows::is_self_service_running() {
            vec_impls.push((
                PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY,
                "privacy_mode_impl_virtual_display_tip",
            ));
        }

        vec_impls
    }
    #[cfg(target_os = "macos")]
    {
        // No translation is intended for privacy_mode_impl_macos_tip as it is a 
        // placeholder for macOS specific privacy mode implementation which currently
        // doesn't provide multiple modes like Windows does.
        vec![(macos::PRIVACY_MODE_IMPL, "privacy_mode_impl_macos_tip")]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Vec::new()
    }
}

#[inline]
pub fn get_cur_impl_key() -> Option<String> {
    PRIVACY_MODE
        .lock()
        .unwrap()
        .as_ref()
        .map(|pm| pm.get_impl_key().to_owned())
}

#[inline]
pub fn is_current_privacy_mode_impl(impl_key: &str) -> bool {
    PRIVACY_MODE
        .lock()
        .unwrap()
        .as_ref()
        .map(|pm| pm.get_impl_key() == impl_key)
        .unwrap_or(false)
}

#[inline]
#[cfg(not(windows))]
pub fn check_privacy_mode_err(
    _privacy_mode_id: i32,
    _display_idx: usize,
    _timeout_millis: u64,
) -> String {
    "".to_owned()
}

#[inline]
#[cfg(windows)]
pub fn check_privacy_mode_err(
    privacy_mode_id: i32,
    display_idx: usize,
    timeout_millis: u64,
) -> String {
    // win magnifier implementation requires a test of creating a capturer.
    if is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG) {
        crate::video_service::test_create_capturer(privacy_mode_id, display_idx, timeout_millis)
    } else {
        "".to_owned()
    }
}

#[inline]
pub fn is_privacy_mode_supported() -> bool {
    !DEFAULT_PRIVACY_MODE_IMPL.is_empty()
}

/// Ends the other remote desktop sessions once `owner_id` has privacy mode
/// on: the picture is only its own from then on. A new session is refused
/// for the same reason (`check_privacy_mode_on` in server/connection.rs).
#[cfg(not(target_os = "ios"))]
pub(crate) fn close_other_remote_sessions(owner_id: i32) {
    // Another session can have taken it over since
    if get_privacy_mode_conn_id() == Some(owner_id) {
        close_other_remote_sessions_of(&crate::server::AUTHED_CONNS.lock().unwrap(), owner_id);
    }
}

#[cfg(not(target_os = "ios"))]
pub(crate) fn close_other_remote_sessions_of(conns: &[crate::server::AuthedConn], owner_id: i32) {
    for conn in conns {
        if conn.conn_type == crate::server::AuthConnType::Remote && conn.conn_id != owner_id {
            conn.sender.send(crate::ipc::Data::Close).ok();
        }
    }
}

#[inline]
pub fn get_privacy_mode_conn_id() -> Option<i32> {
    PRIVACY_MODE
        .lock()
        .unwrap()
        .as_ref()
        .map(|pm| pm.pre_conn_id())
}

#[inline]
pub fn is_in_privacy_mode() -> bool {
    PRIVACY_MODE
        .lock()
        .unwrap()
        .as_ref()
        .map(|pm| pm.pre_conn_id() != INVALID_PRIVACY_MODE_CONN_ID)
        .unwrap_or(false)
}

#[cfg(test)]
mod prepared_display_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    static GIVEN_BACK: Mutex<Vec<u64>> = Mutex::new(Vec::new());

    fn give_back(display: PreparedMonitor) {
        GIVEN_BACK.lock().unwrap().push(display.serial);
    }

    /// How often the display of `serial` was given back.
    fn given_back(serial: u64) -> usize {
        GIVEN_BACK.lock().unwrap().iter().filter(|s| **s == serial).count()
    }

    fn display(serial: u64) -> Option<PreparedMonitor> {
        Some(PreparedMonitor {
            index: 0,
            name: format!(r"\\.\DISPLAY{serial}"),
            serial,
        })
    }

    /// A privacy mode that is on for `conn`, takes prepared displays when
    /// `adopts` (as the virtual display mode does while on), and refuses
    /// another session's turn-off as the implementations do.
    struct Fake {
        key: &'static str,
        conn: i32,
        adopts: bool,
        adopted: Arc<Mutex<Vec<u64>>>,
    }

    impl PrivacyMode for Fake {
        fn is_async_privacy_mode(&self) -> bool {
            false
        }
        fn init(&self) -> ResultType<()> {
            Ok(())
        }
        fn clear(&mut self) {}
        fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool> {
            self.conn = conn_id;
            Ok(true)
        }
        fn turn_off_privacy(&mut self, conn_id: i32, _: Option<PrivacyModeState>) -> ResultType<()> {
            if self.conn != INVALID_PRIVACY_MODE_CONN_ID
                && conn_id != INVALID_PRIVACY_MODE_CONN_ID
                && self.conn != conn_id
            {
                bail!(TURN_OFF_OTHER_ID);
            }
            self.conn = INVALID_PRIVACY_MODE_CONN_ID;
            Ok(())
        }
        fn pre_conn_id(&self) -> i32 {
            self.conn
        }
        fn get_impl_key(&self) -> &str {
            self.key
        }
        fn adopt_virtual_display(&mut self, display: &PreparedMonitor) -> bool {
            if self.adopts {
                self.adopted.lock().unwrap().push(display.serial);
            }
            self.adopts
        }
    }

    fn on(key: &'static str, conn: i32, adopts: bool) -> (Option<Box<dyn PrivacyMode>>, Arc<Mutex<Vec<u64>>>) {
        let adopted = Arc::new(Mutex::new(Vec::new()));
        let mode = Fake { key, conn, adopts, adopted: adopted.clone() };
        (Some(Box::new(mode)), adopted)
    }

    /// No return before the implementation takes the prepared display
    /// leaves it plugged in: it is given back once, or the privacy mode
    /// that is on and may show on it takes it.
    #[test]
    fn every_early_return_gives_the_prepared_display_back() {
        // Occupied by another connection's privacy mode
        let (mut lock, _) = on("other", 5, false);
        let res = turn_on_locked(&mut lock, "a", None, 6, display(9_101), give_back);
        assert_eq!(res.unwrap().unwrap_err().to_string(), OCCUPIED);
        assert_eq!(given_back(9_101), 1, "occupied");

        // Occupied by the virtual display mode, which may show on it
        let (mut lock, adopted) = on("virtual", 5, true);
        let res = turn_on_locked(&mut lock, "a", None, 6, display(9_102), give_back);
        assert!(res.unwrap().is_err());
        assert_eq!(*adopted.lock().unwrap(), vec![9_102]);
        assert_eq!(given_back(9_102), 0, "given back a display privacy mode may show on");

        // Already on for this connection with this implementation
        let (mut lock, _) = on("a", 7, false);
        let res = turn_on_locked(&mut lock, "a", None, 7, display(9_103), give_back);
        assert!(res.unwrap().unwrap());
        assert_eq!(given_back(9_103), 1, "already on");

        // An implementation this build doesn't have
        let (mut lock, _) = on("a", INVALID_PRIVACY_MODE_CONN_ID, false);
        let res = turn_on_locked(&mut lock, "b", None, 7, display(9_104), give_back);
        assert!(res.unwrap().is_err());
        assert_eq!(given_back(9_104), 1, "unsupported");

        // No privacy mode at all
        let mut lock = None;
        assert!(turn_on_locked(&mut lock, "", None, 7, display(9_105), give_back).is_none());
        assert_eq!(given_back(9_105), 1, "no privacy mode");
    }

    /// A request that found privacy mode occupied leaves the session that
    /// holds it with privacy mode on, and the display it adopted with it.
    #[test]
    fn an_occupied_request_leaves_the_holders_privacy_mode_on() {
        let (mut lock, adopted) = on("virtual", 5, true);
        let res = turn_on_locked(&mut lock, "virtual", None, 6, display(9_201), give_back);
        assert_eq!(res.unwrap().unwrap_err().to_string(), OCCUPIED);
        let off = turn_off_after_failed_turn_on_locked(&mut lock, 6);
        assert!(off.unwrap().is_err(), "the requester turned the holder's privacy mode off");
        assert_eq!(lock.as_ref().unwrap().pre_conn_id(), 5);
        assert_eq!(*adopted.lock().unwrap(), vec![9_201]);
        assert_eq!(given_back(9_201), 0);

        // The requester's own failed activation is still turned off
        let (mut lock, _) = on("virtual", 6, false);
        assert!(turn_off_after_failed_turn_on_locked(&mut lock, 6).unwrap().is_ok());
        assert_eq!(lock.as_ref().unwrap().pre_conn_id(), INVALID_PRIVACY_MODE_CONN_ID);
        // Nothing to turn off when it isn't on
        assert!(turn_off_after_failed_turn_on_locked(&mut lock, 6).is_none());
    }
}
