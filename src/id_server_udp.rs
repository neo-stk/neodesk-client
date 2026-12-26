//! The ID server's messages over UDP (NeoDesk).
//!
//! A server can answer from another address than the one the app sends to
//! (several addresses, NAT, a container). [`Replies`] finds that address with a
//! health check, which every NeoDesk server sends back. With a server that
//! doesn't, it is the one address that answers.

use hbb_common::{
    log,
    rendezvous_proto::{
        register_pk_response::Result as Answer, rendezvous_message::Union, HealthCheck,
        RendezvousMessage,
    },
    try_into_v4, TargetAddr,
};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// After how many health checks that don't come back the one address that
/// answers is taken.
const QUESTIONS: u32 = 3;

/// How many RegisterPks in a row a server that can't be asked over TCP turns
/// down before this device takes another ID.
const TURNED_DOWN: u32 = 3;

/// Whether two addresses are the same IP and port. The scope of an IPv6
/// address doesn't count, and an IPv4 address can be written as IPv6.
fn same(a: &TargetAddr, b: &TargetAddr) -> bool {
    match (a, b) {
        (TargetAddr::Ip(a), TargetAddr::Ip(b)) => {
            let (a, b) = (try_into_v4(*a), try_into_v4(*b));
            (a.ip(), a.port()) == (b.ip(), b.port())
        }
        _ => a == b,
    }
}

/// The addresses the ID server answers from, on one socket.
pub(crate) struct Replies {
    server: TargetAddr<'static>,
    /// Whether anything came from there on this socket.
    server_spoke: bool,
    /// Another address of the server, and whether the health check found it.
    also: Option<(TargetAddr<'static>, bool)>,
    /// Further addresses that answered registrations since the last question.
    others: Vec<TargetAddr<'static>>,
    /// The word of the last question; empty without one.
    word: String,
    questions: u32,
}

impl Replies {
    pub(crate) fn new(server: &TargetAddr) -> Self {
        Self {
            server: server.to_owned(),
            server_spoke: false,
            also: None,
            others: Vec::new(),
            word: String::new(),
            questions: 0,
        }
    }

    /// Whether `msg` from `from` is the ID server's.
    pub(crate) fn count(&mut self, from: &TargetAddr, msg: &RendezvousMessage) -> bool {
        if same(from, &self.server) {
            self.server_spoke = true;
            if matches!(self.also, Some((_, false))) {
                self.also = None;
            }
            self.answered();
            return true;
        }
        if self
            .also
            .as_ref()
            .map_or(false, |(also, _)| same(from, also))
        {
            self.answered();
            return true;
        }
        match &msg.union {
            Some(Union::Hc(hc)) if !self.word.is_empty() && hc.token == self.word => {
                log::info!("The ID server {:?} answers from {from:?}", self.server);
                self.also = Some((from.to_owned(), true));
                self.answered();
            }
            Some(Union::RegisterPeerResponse(_) | Union::RegisterPkResponse(_)) => {
                // Only a single one is taken, so two are enough
                if self.others.len() < 2 && !self.others.iter().any(|other| same(from, other)) {
                    self.others.push(from.to_owned());
                }
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    warn,
                    "An answer came from {:?}, another address than the ID server's",
                    from
                );
            }
            _ => log::debug!("A message came from {from:?}, another address than the ID server's"),
        }
        false
    }

    fn answered(&mut self) {
        self.others.clear();
        self.word.clear();
        self.questions = 0;
    }

    /// After a registration that the server's address didn't answer: the
    /// health check to send there, when another address did.
    pub(crate) fn question(&mut self) -> Option<RendezvousMessage> {
        let others = std::mem::take(&mut self.others);
        if others.is_empty() {
            return None;
        }
        if let (true, false, [one]) = (
            self.questions >= QUESTIONS,
            self.server_spoke,
            others.as_slice(),
        ) {
            log::warn!(
                "The ID server {:?} doesn't answer from its own address, {one:?} is used",
                self.server
            );
            self.also = Some((one.to_owned(), false));
            self.answered();
            return None;
        }
        self.questions += 1;
        self.word = Uuid::new_v4().to_string();
        let mut msg = RendezvousMessage::new();
        msg.set_hc(HealthCheck {
            token: self.word.clone(),
            ..Default::default()
        });
        Some(msg)
    }
}

/// The RegisterPk this device sent last, as far as answers over UDP tell.
/// The number counts those right before it that were turned down as well.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LastKey {
    /// The server answered it, or there is none.
    #[default]
    Answered,
    Open(u32),
    /// The only answer was UUID_MISMATCH. Any other one still counts.
    TurnedDown(u32),
}

impl LastKey {
    /// Notes that another one was sent.
    pub(crate) fn sent(&mut self) {
        *self = match *self {
            Self::Answered => Self::Open(0),
            Self::Open(before) | Self::TurnedDown(before) => Self::Open(before),
        };
    }

    /// Whether an answer that comes now is one to it.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    pub(crate) fn waits(&self) -> bool {
        *self != Self::Answered
    }

    /// Notes an answer, and returns whether it turns the open one down.
    pub(crate) fn answer(&mut self, answer: Option<Answer>) -> bool {
        if answer != Some(Answer::UUID_MISMATCH) {
            *self = Self::Answered;
        } else if let Self::Open(before) = *self {
            *self = Self::TurnedDown(before);
            return true;
        }
        false
    }

    /// The time for another answer is over: whether enough in a row were
    /// turned down. None when another answer came, or this one is open.
    pub(crate) fn no_other_answer(&mut self) -> Option<bool> {
        let Self::TurnedDown(before) = self else {
            return None;
        };
        *before += 1;
        Some(*before >= TURNED_DOWN)
    }
}

/// The ID this device is to get.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NewId {
    /// Any other than `not`, which another device has. `confirmed` is false
    /// when the server can't be asked.
    Another { not: String, confirmed: bool },
    /// The one the console gave it.
    Given { old: String, new: String },
}

/// Whether the ID server may be asked about this device's ID now: at most once
/// in `interval`, the `last` time it was.
pub(crate) fn may_confirm(last: &mut Option<Instant>, now: Instant, interval: Duration) -> bool {
    if last.map_or(false, |at| now.duration_since(at) < interval) {
        return false;
    }
    *last = Some(now);
    true
}

/// Whether the console gave this device another ID, by the server's answers
/// to a move from the old ID to itself and from the new ID to itself. Such a
/// move changes nothing: the ID exists when the device with this key has it,
/// and is refused when it has not.
pub(crate) fn has_new_id(old: Answer, new: Answer) -> bool {
    old == Answer::NOT_SUPPORT && new == Answer::ID_EXISTS
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::IntoTargetAddr;

    fn addr(s: &str) -> TargetAddr<'static> {
        let addr: std::net::SocketAddr = s.parse().unwrap();
        addr.into_target_addr().unwrap()
    }

    fn message(union: Union) -> RendezvousMessage {
        RendezvousMessage {
            union: Some(union),
            ..Default::default()
        }
    }

    fn answer() -> RendezvousMessage {
        message(Union::RegisterPeerResponse(Default::default()))
    }

    #[test]
    fn messages_count_by_their_address() {
        let server = addr("192.0.2.1:21116");
        let mut replies = Replies::new(&server);
        for union in [
            Union::RegisterPeerResponse(Default::default()),
            Union::RegisterPkResponse(Default::default()),
            Union::PunchHole(Default::default()),
            Union::RequestRelay(Default::default()),
            Union::FetchLocalAddr(Default::default()),
            Union::PeerDiscovery(Default::default()),
            Union::NdHeartbeatNow(Default::default()),
            Union::Hc(Default::default()),
        ] {
            let msg = message(union);
            assert!(replies.count(&server, &msg));
            for other in ["192.0.2.1:21117", "192.0.2.2:21116", "[2001:db8::1]:21116"] {
                assert!(!replies.count(&addr(other), &msg), "{other}: {msg:?}");
            }
        }
    }

    #[test]
    fn an_address_is_the_same_however_it_is_written() {
        assert!(same(
            &addr("[::ffff:192.0.2.1]:21116"),
            &addr("192.0.2.1:21116")
        ));
        let scoped = |scope| {
            let ip = "fe80::1".parse().unwrap();
            TargetAddr::Ip(std::net::SocketAddrV6::new(ip, 21116, 0, scope).into())
        };
        assert!(same(&scoped(0), &scoped(7)));
    }

    #[test]
    fn the_health_check_finds_the_servers_other_address() {
        let (server, second) = (addr("192.0.2.1:21116"), addr("198.51.100.1:21116"));
        let mut replies = Replies::new(&server);
        assert!(replies.question().is_none(), "no other address answered");
        assert!(!replies.count(&second, &answer()));
        let question = replies.question().expect("another address answered");
        // One without the word isn't the answer
        assert!(!replies.count(&second, &message(Union::Hc(Default::default()))));
        assert!(!replies.count(&second, &answer()));
        // The server sends the question back
        assert!(!replies.count(&second, &question));
        assert!(replies.count(&second, &answer()));
        assert!(replies.count(&server, &answer()));
        // The word counts once
        assert!(!replies.count(&addr("198.51.100.9:21116"), &question));
        assert!(!replies.count(&addr("198.51.100.9:21116"), &answer()));
    }

    /// A registration without the server's answer and with those of
    /// `others`: whether the server is asked something.
    fn round(replies: &mut Replies, others: &[&TargetAddr]) -> bool {
        for other in others {
            replies.count(other, &answer());
        }
        replies.question().is_some()
    }

    /// Whether a message from `from` counts.
    fn counts(replies: &mut Replies, from: &TargetAddr) -> bool {
        replies.count(from, &message(Union::RequestRelay(Default::default())))
    }

    #[test]
    fn without_a_health_check_the_one_address_that_answers_counts() {
        let server = addr("192.0.2.1:21116");
        let (one, two) = (addr("198.51.100.1:21116"), addr("198.51.100.2:21116"));
        let mut replies = Replies::new(&server);
        for _ in 0..QUESTIONS {
            assert!(!round(&mut replies, &[]), "nobody answers, nothing to ask");
            assert!(round(&mut replies, &[&one]));
            assert!(!counts(&mut replies, &one));
        }
        // Not while two answer
        assert!(round(&mut replies, &[&one, &two]));
        assert!(!counts(&mut replies, &one));
        assert!(!round(&mut replies, &[&one, &one]));
        assert!(counts(&mut replies, &one) && !counts(&mut replies, &two));
        // The server's own address goes first
        assert!(counts(&mut replies, &server));
        for _ in 0..QUESTIONS + 3 {
            assert!(round(&mut replies, &[&one]));
        }
        assert!(!counts(&mut replies, &one));
    }

    #[test]
    fn an_answer_belongs_to_the_open_registration() {
        let mismatch = Some(Answer::UUID_MISMATCH);
        let mut last = LastKey::default();
        assert!(!last.answer(mismatch), "none was open");
        last.sent();
        assert!(last.answer(mismatch));
        assert_eq!(last, LastKey::TurnedDown(0));
        assert!(!last.answer(mismatch), "it was answered");
        // Any other answer to the same one counts
        for other in [Some(Answer::OK), Some(Answer::NOT_DEPLOYED), None] {
            last = LastKey::TurnedDown(2);
            assert!(!last.answer(other));
            assert_eq!(last, LastKey::Answered);
        }
    }

    #[test]
    fn several_in_a_row_have_to_be_turned_down() {
        let mut last = LastKey::default();
        let mut turned_down = |other: bool| {
            last.sent();
            assert_eq!(last.no_other_answer(), None, "it is open");
            assert!(last.answer(Some(Answer::UUID_MISMATCH)));
            if other {
                last.answer(Some(Answer::OK));
            }
            last.no_other_answer()
        };
        assert_eq!(turned_down(false), Some(false));
        assert_eq!(turned_down(false), Some(false));
        // Another answer starts the count over
        assert_eq!(turned_down(true), None);
        assert_eq!(turned_down(false), Some(false));
        assert_eq!(turned_down(false), Some(false));
        assert_eq!(turned_down(false), Some(true));
    }

    #[test]
    fn the_new_id_counts_when_the_server_has_this_device_under_it() {
        assert!(has_new_id(Answer::NOT_SUPPORT, Answer::ID_EXISTS));
        // Still under the old one, not known under the new one, or no word
        assert!(!has_new_id(Answer::ID_EXISTS, Answer::ID_EXISTS));
        assert!(!has_new_id(Answer::NOT_SUPPORT, Answer::NOT_SUPPORT));
        assert!(!has_new_id(Answer::NOT_SUPPORT, Answer::OK));
        assert!(!has_new_id(Answer::SERVER_ERROR, Answer::ID_EXISTS));
    }

    #[test]
    fn the_server_is_asked_once_in_an_interval() {
        let (mut last, now, interval) = (None, Instant::now(), Duration::from_secs(30));
        assert!(may_confirm(&mut last, now, interval));
        assert!(!may_confirm(
            &mut last,
            now + Duration::from_secs(29),
            interval
        ));
        assert!(may_confirm(
            &mut last,
            now + Duration::from_secs(30),
            interval
        ));
    }
}
