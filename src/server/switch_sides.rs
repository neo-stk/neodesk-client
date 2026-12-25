//! Switching sides (NeoDesk): the caller asks this computer to connect back
//! to it, so that the person here controls the caller's computer.
//!
//! The person here is asked first, in the connection window. Out of the session
//! they agreed to the other side can switch back once, and what was off before
//! is off again.

use crate::ipc::{CmLogin, ConnectionTmpl, Data};
use hbb_common::{
    bail, get_time, log,
    message_proto::permission_info::Permission,
    timeout,
    tokio::io::{AsyncRead, AsyncWrite},
    ResultType,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

/// How long the question waits for the person. No answer means no.
const ANSWER_TIME: Duration = Duration::from_secs(30);

/// The same for a caller that takes the switch for 10 seconds only
/// ([`new_uuid`]): the connection needs the rest of them.
const SHORT_ANSWER_TIME: Duration = Duration::from_secs(8);

/// The version in the uuid of a caller that waits for the person's answer
/// (RFC 9562: a uuid of one's own kind). Older apps take any version.
const WAITING_VERSION: u8 = 8;

/// How long the person's yes to a switch allows the switch back.
const AGREED_TIME: Duration = Duration::from_secs(24 * 3600);

/// How long after the person asked for the switch themselves the other
/// computer's request counts as the one they asked for.
pub(crate) const ASKED_HERE_TIME: Duration = Duration::from_secs(10);

/// How long (ms) after a remote click or key an answer in the window doesn't
/// count.
const REMOTE_CLICK_MS: i64 = 500;

/// The uuid of a request to switch sides, which says that this app waits for
/// the answer of the person at the other computer.
pub(crate) fn new_uuid() -> Uuid {
    let mut bytes = *Uuid::new_v4().as_bytes();
    bytes[6] = (bytes[6] & 0x0f) | (WAITING_VERSION << 4);
    Uuid::from_bytes(bytes)
}

/// How long the question of the request `uuid` waits for the person.
pub(crate) fn answer_time(uuid: &Uuid) -> Duration {
    if uuid.get_version_num() == WAITING_VERSION as usize {
        ANSWER_TIME
    } else {
        SHORT_ANSWER_TIME
    }
}

/// What a caller's request to switch sides leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Refuse,
    AskPerson,
    Connect,
}

/// `asked_here`: the person here asked for the switch in the connection
/// window. `controls`: the caller may use mouse and keyboard.
pub(crate) fn step(asked_here: bool, controls: bool) -> Step {
    match (asked_here, controls) {
        (true, _) => Step::Connect,
        (false, true) => Step::AskPerson,
        (false, false) => Step::Refuse,
    }
}

/// Whether what was clicked in the connection window at `now` was clicked by
/// the person here, with the last remote click or key at `remote_click`.
pub(crate) fn clicked_here(now: i64, remote_click: i64) -> bool {
    now - remote_click > REMOTE_CLICK_MS
}

/// The question to the person, as the connection window gets it: the caller
/// as the window names it in the session, no permissions, and Allow whatever
/// the approve mode.
pub(crate) fn question(session: CmLogin, id: i32) -> CmLogin {
    CmLogin {
        id,
        authorized: false,
        keyboard: false,
        clipboard: false,
        audio: false,
        file: false,
        file_transfer_enabled: false,
        restart: false,
        recording: false,
        block_input: false,
        privacy_mode: false,
        from_switch: false,
        unattended: None,
        ask_always: true,
        scam_warning: false,
        switch_sides: true,
        ..session
    }
}

/// One question at a time: a second caller is refused while one is open.
pub(crate) struct Asking(());

static ASKING: AtomicBool = AtomicBool::new(false);

impl Asking {
    pub(crate) fn start() -> ResultType<Self> {
        if ASKING.swap(true, Ordering::SeqCst) {
            bail!("the person is being asked already");
        }
        Ok(Self(()))
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        ASKING.store(false, Ordering::SeqCst);
    }
}

/// Whether the person agrees within `wait`, over the connection to the
/// window that shows the question. `remote_click` tells when a remote
/// computer last clicked or typed here.
pub(crate) async fn person_agrees<T>(
    window: &mut ConnectionTmpl<T>,
    wait: Duration,
    remote_click: impl Fn() -> i64,
) -> bool
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let answer = async {
        loop {
            match window.next().await {
                Ok(Some(Data::Authorize)) => return clicked_here(get_time(), remote_click()),
                Ok(Some(Data::ClickTime(_))) => {
                    if window.send(&Data::ClickTime(remote_click())).await.is_err() {
                        return false;
                    }
                }
                Ok(Some(Data::Close)) | Err(_) => return false,
                Ok(_) => {}
            }
        }
    };
    let agreed = timeout(wait.as_millis() as u64, answer)
        .await
        .unwrap_or(false);
    // The question goes away, answered or not
    window.send(&Data::Close).await.ok();
    agreed
}

/// Turns off what is in `off`, and returns what that changed.
pub(crate) fn keep_off(
    switches: &mut [(Permission, &mut bool)],
    off: &[Permission],
) -> Vec<Permission> {
    switches
        .iter_mut()
        .filter(|(permission, on)| **on && off.contains(permission))
        .map(|(permission, on)| {
            **on = false;
            *permission
        })
        .collect()
}

lazy_static::lazy_static! {
    /// The switches the person agreed to: when, whose computer it was, and
    /// what was off in the session before.
    static ref AGREED: Mutex<HashMap<Uuid, (Instant, String, Vec<Permission>)>> = Default::default();
}

/// The ID without the server a caller named with it.
pub(crate) fn without_server(id: &str) -> &str {
    id.split('@').next().unwrap_or_default()
}

pub(crate) fn note_agreed(id: &str, uuid: Uuid, off: Vec<Permission>) {
    let (mut agreed, now) = (AGREED.lock().unwrap(), Instant::now());
    forget_old(&mut agreed, now);
    agreed.insert(uuid, (now, id.to_owned(), off));
}

/// What stays off when `id` gets the switch back out of the session it
/// switched to with `uuid`, once. None when the person didn't agree to that
/// session.
pub(crate) fn take_agreed(id: &str, uuid: &Uuid) -> Option<Vec<Permission>> {
    let mut agreed = AGREED.lock().unwrap();
    forget_old(&mut agreed, Instant::now());
    if without_server(&agreed.get(uuid)?.1) != without_server(id) {
        log::warn!("The switch back is for another computer");
        return None;
    }
    agreed.remove(uuid).map(|(_, _, off)| off)
}

fn forget_old<T>(agreed: &mut HashMap<Uuid, (Instant, String, T)>, now: Instant) {
    agreed.retain(|_, (at, ..)| now.saturating_duration_since(*at) < AGREED_TIME);
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio;

    #[test]
    fn the_person_is_asked_for_a_caller_who_may_control_the_computer() {
        assert_eq!(step(false, true), Step::AskPerson);
        assert_eq!(step(false, false), Step::Refuse);
        // The person asked for it themselves
        assert_eq!(step(true, true), Step::Connect);
        assert_eq!(step(true, false), Step::Connect);
    }

    /// The person's answer, with the last remote input `ago` ms ago.
    async fn answer(sent: Option<Data>, ago: i64) -> bool {
        let (service, window) = tokio::io::duplex(1024);
        let mut service = ConnectionTmpl::new(service);
        let mut window = ConnectionTmpl::new(window);
        window.send(&Data::ClickTime(0)).await.unwrap();
        if let Some(sent) = sent {
            window.send(&sent).await.unwrap();
        }
        let remote_click = get_time() - ago;
        let agreed = person_agrees(&mut service, Duration::from_millis(200), || remote_click).await;
        // The window can check its click, and takes the question away
        assert!(matches!(window.next().await, Ok(Some(Data::ClickTime(t))) if t == remote_click));
        assert!(matches!(window.next().await, Ok(Some(Data::Close))));
        agreed
    }

    #[tokio::test]
    async fn the_answer_of_the_person_counts() {
        assert!(answer(Some(Data::Authorize), 60_000).await);
        assert!(!answer(Some(Data::Close), 60_000).await);
        assert!(!answer(None, 60_000).await, "no answer is a no");
        assert!(
            !answer(Some(Data::Authorize), 50).await,
            "too soon after a remote click"
        );
    }

    #[tokio::test]
    async fn a_window_that_is_gone_is_a_no() {
        let (service, window) = tokio::io::duplex(1024);
        drop(window);
        let mut service = ConnectionTmpl::new(service);
        assert!(!person_agrees(&mut service, ANSWER_TIME, || 0).await);
    }

    #[test]
    fn a_switch_back_follows_a_switch_once() {
        let uuid = Uuid::new_v4();
        assert_eq!(take_agreed("switch-back-1", &uuid), None);
        note_agreed("switch-back-1@desk.example", uuid, vec![Permission::File]);
        assert_eq!(take_agreed("switch-back-1", &Uuid::new_v4()), None);
        assert_eq!(take_agreed("switch-back-2", &uuid), None);
        assert_eq!(
            take_agreed("switch-back-1", &uuid),
            Some(vec![Permission::File])
        );
        assert_eq!(take_agreed("switch-back-1", &uuid), None, "it counts once");
    }

    #[test]
    fn a_yes_allows_the_switch_back_for_a_day() {
        let (now, uuid) = (Instant::now(), Uuid::new_v4());
        let mut agreed = HashMap::from([(uuid, (now, String::new(), ()))]);
        forget_old(&mut agreed, now + AGREED_TIME - Duration::from_secs(1));
        assert!(agreed.contains_key(&uuid));
        forget_old(&mut agreed, now + AGREED_TIME);
        assert!(agreed.is_empty());
    }

    #[test]
    fn the_question_waits_as_long_as_the_caller_does() {
        assert_eq!(answer_time(&new_uuid()), ANSWER_TIME);
        assert_ne!(new_uuid(), new_uuid());
        // An older app's
        assert_eq!(answer_time(&Uuid::new_v4()), SHORT_ANSWER_TIME);
    }

    #[test]
    fn what_was_off_stays_off_after_the_switch_back() {
        // Sound is off by the organization's rule, the rest is on
        let (mut keyboard, mut clipboard, mut audio) = (true, true, false);
        let changed = keep_off(
            &mut [
                (Permission::Keyboard, &mut keyboard),
                (Permission::Clipboard, &mut clipboard),
                (Permission::Audio, &mut audio),
            ],
            &[Permission::Clipboard, Permission::Audio],
        );
        assert_eq!((keyboard, clipboard, audio), (true, false, false));
        assert_eq!(
            changed,
            [Permission::Clipboard],
            "the caller hears only what is new"
        );
    }
}
