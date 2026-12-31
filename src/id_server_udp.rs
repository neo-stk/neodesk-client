//! The ID server's messages over UDP (NeoDesk).
//!
//! A server can answer from other addresses than the one the app sends to
//! (several addresses, NAT, a container), and they can change while it runs.
//! [`Replies`] finds them with health checks, which every NeoDesk server sends
//! back. With a server that doesn't, it is the one address that answers.

use hbb_common::{
    log,
    protobuf::Message as _,
    rendezvous_proto::{
        register_pk_response::Result as Answer, rendezvous_message::Union, HealthCheck,
        RendezvousMessage,
    },
    try_into_v4, TargetAddr,
};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

/// After how many registrations without a health check that comes back the
/// one address that answers is taken.
const QUESTIONS: u32 = 3;

/// How many further addresses of the server count at the same time.
const FURTHER: usize = 4;

/// After how long without a message a further address no longer counts: four
/// registrations. The next message from there asks for it again.
const FORGOTTEN: Duration = Duration::from_secs(60);

/// The time from one question to the next, less than a registration waits
/// for its answer.
const ASK_INTERVAL: Duration = Duration::from_secs(2);

/// How many health checks a question has. A server that answers from two
/// addresses in turn sends them back from both.
const CHECKS: usize = 2;

/// How long a health check may take to come back. Up to three questions are
/// open at the same time: a new one doesn't end those before it.
const WORD_TIME: Duration = Duration::from_secs(5);

/// How many messages from unknown addresses are kept until the health check
/// comes back, how many of them from one address, how large each may be, and
/// for how long.
const KEPT: usize = 4;
const KEPT_OF_ONE: usize = 2;
const KEPT_SIZE: u64 = 4096;
const KEPT_TIME: Duration = Duration::from_secs(3);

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

/// Whether it is a message the ID server sends a device on its own or in
/// answer to a registration.
fn is_for_a_device(msg: &RendezvousMessage) -> bool {
    matches!(
        msg.union,
        Some(
            Union::RegisterPeerResponse(_)
                | Union::RegisterPkResponse(_)
                | Union::PunchHole(_)
                | Union::RequestRelay(_)
                | Union::FetchLocalAddr(_)
                | Union::PeerDiscovery(_)
                | Union::NdHeartbeatNow(_)
        )
    )
}

/// What a message leads to.
#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    /// These are the ID server's: the message itself, or the ones kept from
    /// an address that has just sent a health check back. Often none.
    Handle(Vec<RendezvousMessage>),
    /// These health checks go to the server's address.
    Ask(Vec<RendezvousMessage>),
}

/// The addresses the ID server answers from, on one socket.
pub(crate) struct Replies {
    server: TargetAddr<'static>,
    /// Whether anything came from there on this socket.
    server_spoke: bool,
    /// Its further addresses, found by a health check, and when each was
    /// heard last.
    further: Vec<(TargetAddr<'static>, Instant)>,
    /// The one address that answers when no health check comes back.
    only: Option<TargetAddr<'static>>,
    /// Unknown addresses that answered registrations since the last one that
    /// no known address answered.
    others: Vec<TargetAddr<'static>>,
    // Checks from other addresses can settle the question of support for
    // health checks without settling who sent a registration reply.
    pending: Vec<TargetAddr<'static>>,
    short_retry: bool,
    /// How many registrations in a row only unknown addresses answered.
    questions: u32,
    /// The words of the last questions that haven't come back, and when each
    /// was sent.
    words: Vec<(String, Instant)>,
    asked: Option<Instant>,
    /// Messages from unknown addresses. Nothing is done with them unless
    /// their address turns out to be the server's.
    kept: Vec<(TargetAddr<'static>, RendezvousMessage, Instant)>,
}

impl Replies {
    pub(crate) fn new(server: &TargetAddr) -> Self {
        Self {
            server: server.to_owned(),
            server_spoke: false,
            further: Vec::new(),
            only: None,
            others: Vec::new(),
            pending: Vec::new(),
            short_retry: false,
            questions: 0,
            words: Vec::new(),
            asked: None,
            kept: Vec::new(),
        }
    }

    /// Takes `msg`, which came from `from`.
    pub(crate) fn take(&mut self, from: &TargetAddr, msg: RendezvousMessage, now: Instant) -> Next {
        self.further
            .retain(|(_, heard)| now.duration_since(*heard) < FORGOTTEN);
        self.kept
            .retain(|(_, _, came)| now.duration_since(*came) < KEPT_TIME);
        self.words
            .retain(|(_, sent)| now.duration_since(*sent) < WORD_TIME);
        let word = match &msg.union {
            Some(Union::Hc(hc)) => self.words.iter().position(|(word, _)| *word == hc.token),
            _ => None,
        };
        // Each word counts once
        let came_back = word.map(|i| self.words.remove(i)).is_some();
        // A message from the server's own address ends the questions, but not
        // a health check that comes back: the second one can still come from
        // another address
        if !came_back && same(from, &self.server) {
            self.words.clear();
        }
        if self.is_known(from, now) {
            if came_back {
                self.checked(from);
            } else {
                self.answered();
            }
            return Next::Handle(vec![msg]);
        }
        if came_back {
            return Next::Handle(self.found(from, now));
        }
        if !is_for_a_device(&msg) {
            log::debug!("A message came from {from:?}, another address than the ID server's");
            return Next::Handle(Vec::new());
        }
        if let Some(Union::RegisterPeerResponse(_) | Union::RegisterPkResponse(_)) = &msg.union {
            // Only a single one is taken, so two are enough
            if self.others.len() < 2 && !self.others.iter().any(|other| same(from, other)) {
                self.others.push(from.to_owned());
            }
        }
        hbb_common::throttled_log!(
            Duration::from_secs(60),
            warn,
            "A message came from {:?}, another address than the ID server's",
            from
        );
        let theirs = self.kept.iter().filter(|(sender, _, _)| same(from, sender));
        if theirs.count() < KEPT_OF_ONE && self.kept.len() < KEPT && msg.compute_size() <= KEPT_SIZE
        {
            self.kept.push((from.to_owned(), msg, now));
        }
        Next::Ask(self.ask(now, CHECKS))
    }

    /// Whether `from` is known as the server's. Notes that it was heard.
    fn is_known(&mut self, from: &TargetAddr, now: Instant) -> bool {
        if same(from, &self.server) {
            self.server_spoke = true;
        } else if let Some((_, heard)) = self.further.iter_mut().find(|(f, _)| same(from, f)) {
            *heard = now;
        } else {
            return self.only.as_ref().map_or(false, |only| same(from, only));
        }
        // An address the server is known to have goes first
        self.only = None;
        true
    }

    fn answered(&mut self) {
        self.others.clear();
        self.pending.clear();
        self.questions = 0;
    }

    fn checked(&mut self, from: &TargetAddr) {
        self.questions = 0;
        self.pending.retain(|other| !same(other, from));
        for other in self.others.drain(..) {
            if self.pending.len() < 2
                && !same(&other, from)
                && !self.pending.iter().any(|addr| same(addr, &other))
            {
                self.pending.push(other);
            }
        }
    }

    /// A health check came back from `from`, which wasn't known: the messages
    /// kept from there. One that was heard lately never makes room for it.
    fn found(&mut self, from: &TargetAddr, now: Instant) -> Vec<RendezvousMessage> {
        if self.further.len() >= FURTHER {
            return Vec::new();
        }
        log::info!("The ID server {:?} answers from {from:?}", self.server);
        self.further.push((from.to_owned(), now));
        self.only = None;
        self.checked(from);
        let (theirs, kept) = std::mem::take(&mut self.kept)
            .into_iter()
            .partition(|(sender, _, _)| same(from, sender));
        self.kept = kept;
        Vec::from_iter(theirs.into_iter().map(|(_, msg, _)| msg))
    }

    /// The health checks for the server's address, each with a word of its
    /// own. None when some went there just before.
    fn ask(&mut self, now: Instant, count: usize) -> Vec<RendezvousMessage> {
        if self
            .asked
            .map_or(false, |asked| now.duration_since(asked) < ASK_INTERVAL)
        {
            return Vec::new();
        }
        self.asked = Some(now);
        let check = |_| {
            let token = Uuid::new_v4().to_string();
            self.words.push((token.clone(), now));
            let mut msg = RendezvousMessage::new();
            msg.set_hc(HealthCheck {
                token,
                ..Default::default()
            });
            msg
        };
        (0..count).map(check).collect()
    }

    /// After a registration that no known address answered: the health
    /// checks to send to the server's address, when another one did.
    pub(crate) fn unanswered(&mut self, now: Instant) -> Vec<RendezvousMessage> {
        let others = std::mem::take(&mut self.others);
        let pending = std::mem::take(&mut self.pending);
        if others.is_empty() && pending.is_empty() {
            return Vec::new();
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
            self.only = Some(one.to_owned());
            self.answered();
            return Vec::new();
        }
        if !others.is_empty() {
            self.questions += 1;
        }
        // A fixed number of datagrams can keep every registration on the
        // same unverified address. Alternate one and two checks on retries.
        self.short_retry = !self.short_retry;
        self.ask(now, if self.short_retry { 1 } else { CHECKS })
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

/// After how long without an answer to its registrations the server may take
/// the next one for a new one. NeoDesk's does after 30 seconds of silence, and
/// a device registers every 15.
const SILENCE: Duration = Duration::from_secs(25);

/// When the ID server last answered a registration of this device.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LastAnswer(Option<(Instant, SystemTime)>);

impl LastAnswer {
    /// Whether `msg`, which came at `now`, says that this device registered
    /// anew, and not that it is still there: the server took its key, which it
    /// asks for after a restart of its own, from another address and for
    /// another key, or it answers for the first time or after a silence.
    ///
    /// It asks for the key for another port of the same address as well, which
    /// a NAT may give with every heartbeat. That looks the same from here: no
    /// message says why, or what address the server sees. So the caller only
    /// asks the server whether it wants a proof, and for a new port alone the
    /// server says no.
    pub(crate) fn registers_anew(
        &mut self,
        msg: Option<&Union>,
        now: (Instant, SystemTime),
    ) -> bool {
        match msg {
            Some(Union::RegisterPeerResponse(answer)) => {
                let last = self.0.replace(now);
                // A server that asks for the key registers it with that
                !answer.request_pk
                    && last.map_or(true, |(at, clock)| {
                        // The first stands still on some systems while the
                        // computer sleeps
                        now.0.saturating_duration_since(at) >= SILENCE
                            || now.1.duration_since(clock).unwrap_or_default() >= SILENCE
                    })
            }
            Some(Union::RegisterPkResponse(answer)) => {
                self.0 = Some(now);
                answer.result.enum_value() == Ok(Answer::OK)
            }
            _ => false,
        }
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
    use hbb_common::{rendezvous_proto::RequestRelay, IntoTargetAddr};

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

    /// Whether `msg` from `from` counts at `now`.
    fn handled(
        replies: &mut Replies,
        from: &TargetAddr,
        msg: &RendezvousMessage,
        now: Instant,
    ) -> bool {
        replies.take(from, msg.clone(), now) == Next::Handle(vec![msg.clone()])
    }

    /// The health checks a message from an unknown address leads to.
    fn asked(replies: &mut Replies, from: &TargetAddr, now: Instant) -> Vec<RendezvousMessage> {
        match replies.take(from, call(0), now) {
            Next::Ask(checks) => checks,
            next => panic!("{from:?} is known: {next:?}"),
        }
    }

    /// A caller's request, told apart by `n`.
    fn call(n: usize) -> RendezvousMessage {
        message(Union::RequestRelay(RequestRelay {
            uuid: n.to_string(),
            ..Default::default()
        }))
    }

    #[test]
    fn messages_count_by_their_address() {
        let (server, now) = (addr("192.0.2.1:21116"), Instant::now());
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
            assert!(handled(&mut replies, &server, &msg, now));
            for other in ["192.0.2.1:21117", "192.0.2.2:21116", "[2001:db8::1]:21116"] {
                assert!(
                    !handled(&mut replies, &addr(other), &msg, now),
                    "{other}: {msg:?}"
                );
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
    fn a_health_check_finds_the_servers_new_address() {
        let (server, new) = (addr("192.0.2.1:21116"), addr("198.51.100.1:21116"));
        let (mut replies, now) = (Replies::new(&server), Instant::now());
        assert!(handled(&mut replies, &server, &answer(), now));
        // The server's answers change to another address: it is asked at once
        let Next::Ask(checks) = replies.take(&new, call(1), now) else {
            panic!("the address isn't known")
        };
        assert_eq!(checks.len(), CHECKS);
        assert_eq!(replies.take(&new, call(2), now), Next::Ask(Vec::new()));
        // One without the word isn't the answer
        let without = message(Union::Hc(Default::default()));
        assert_eq!(replies.take(&new, without, now), Next::Handle(Vec::new()));
        // The server sends the question back: nothing got lost
        assert_eq!(
            replies.take(&new, checks[0].clone(), now),
            Next::Handle(vec![call(1), call(2)])
        );
        assert!(handled(&mut replies, &new, &answer(), now));
        // Each word counts once
        let nobody = addr("198.51.100.9:21116");
        assert_eq!(
            replies.take(&nobody, checks[0].clone(), now),
            Next::Handle(Vec::new())
        );
        assert!(!handled(&mut replies, &nobody, &answer(), now));
        assert!(handled(&mut replies, &server, &answer(), now));
    }

    #[test]
    fn a_health_check_has_a_few_seconds_to_come_back() {
        let (server, one) = (addr("192.0.2.1:21116"), addr("198.51.100.1:21116"));
        let (other, start) = (addr("198.51.100.2:21116"), Instant::now());
        // Whether the address counts when the health check comes back after
        // `time`, with `between` in between
        let found_after = |time: Duration, between: &dyn Fn(&mut Replies)| {
            let mut replies = Replies::new(&server);
            let checks = asked(&mut replies, &one, start);
            between(&mut replies);
            replies.take(&one, checks[0].clone(), start + time);
            handled(&mut replies, &one, &answer(), start + time)
        };
        let (soon, second) = (WORD_TIME - Duration::from_millis(1), Duration::from_secs(1));
        assert!(found_after(soon, &|_| ()));
        assert!(!found_after(WORD_TIME, &|_| ()));
        // Questions about another address don't end it
        assert!(found_after(soon, &|replies| {
            for n in 1..=2 {
                let checks = asked(replies, &other, start + ASK_INTERVAL * n);
                assert_eq!(checks.len(), CHECKS);
            }
        }));
        // The server's own address does
        assert!(!found_after(second, &|replies| {
            assert!(handled(replies, &server, &answer(), start));
        }));
    }

    #[test]
    fn three_rotating_addresses_cannot_keep_every_registration_on_the_first() {
        let server = addr("192.0.2.1:21116");
        let first = addr("198.51.100.1:21116");
        let second = addr("198.51.100.2:21116");
        let mut replies = Replies::new(&server);
        let now = Instant::now();
        let Next::Ask(checks) = replies.take(&first, answer(), now) else {
            panic!("the first address is not known");
        };
        assert_eq!(checks.len(), 2);
        for (from, check) in [&second, &server].into_iter().zip(checks) {
            replies.take(from, check, now);
        }
        assert!(!counts(&mut replies, now, &first));
        let later = now + Duration::from_secs(3);
        let retry = replies.unanswered(later);
        assert_eq!(retry.len(), 1);
        replies.take(&first, retry[0].clone(), later);
        assert!(handled(&mut replies, &second, &answer(), later));
        assert!(replies.unanswered(later + ASK_INTERVAL).is_empty());
    }

    #[test]
    fn answers_from_two_addresses_in_turn_all_count() {
        let (server, now) = (addr("192.0.2.1:21116"), Instant::now());
        let (one, two) = (addr("198.51.100.1:21116"), addr("198.51.100.2:21116"));
        for (one, two) in [(&one, &two), (&one, &server)] {
            let mut replies = Replies::new(&server);
            let checks = asked(&mut replies, one, now);
            // The health checks come back in turn as well
            for (from, check) in [two, one].into_iter().zip(checks) {
                replies.take(from, check, now);
            }
            for n in 0..10 {
                let from = [one, two][n % 2];
                let now = now + Duration::from_secs(15) * n as u32;
                assert!(handled(&mut replies, from, &call(n), now), "{from:?} {n}");
            }
        }
    }

    /// Makes `from` one of the server's addresses.
    fn find(replies: &mut Replies, from: &TargetAddr, now: Instant) {
        let checks = asked(replies, from, now);
        assert_eq!(
            replies.take(from, checks[0].clone(), now),
            Next::Handle(vec![call(0)])
        );
    }

    #[test]
    fn an_unknown_address_gets_nothing_through() {
        let start = Instant::now();
        let (known, stranger) = (addr("198.51.100.1:21116"), addr("203.0.113.9:21116"));
        let mut replies = Replies::new(&addr("192.0.2.1:21116"));
        find(&mut replies, &known, start);
        let mut questions = 0;
        for i in 1..=1200 {
            let now = start + Duration::from_millis(100) * i;
            let check = message(Union::Hc(HealthCheck {
                token: Uuid::new_v4().to_string(),
                ..Default::default()
            }));
            // From one address, and from another one each time
            let changing = addr(&format!("203.0.113.10:{}", 1024 + i));
            for from in [&stranger, &changing] {
                for msg in [call(1), answer(), check.clone()] {
                    match replies.take(from, msg, now) {
                        Next::Handle(msgs) => assert_eq!(msgs, Vec::new()),
                        Next::Ask(checks) => questions += checks.len() / CHECKS,
                    }
                }
            }
            assert!(replies.kept.len() <= KEPT && replies.words.len() <= 3 * CHECKS);
            if i % 150 == 0 {
                assert!(handled(&mut replies, &known, &answer(), now), "{i}");
            }
        }
        assert!(questions <= 60, "{questions} questions in two minutes");
    }

    #[test]
    fn a_new_address_pushes_none_out_that_still_answers() {
        let start = Instant::now();
        let mut replies = Replies::new(&addr("192.0.2.1:21116"));
        let known: Vec<_> = (1..=FURTHER)
            .map(|i| addr(&format!("198.51.100.{i}:21116")))
            .collect();
        for (i, from) in known.iter().enumerate() {
            find(&mut replies, from, start + ASK_INTERVAL * i as u32);
        }
        let new = addr("198.51.100.9:21116");
        let now = start + Duration::from_secs(30);
        let checks = asked(&mut replies, &new, now);
        assert_eq!(
            replies.take(&new, checks[0].clone(), now),
            Next::Handle(Vec::new())
        );
        assert!(!handled(&mut replies, &new, &answer(), now));
        for from in &known {
            assert!(handled(&mut replies, from, &answer(), now), "{from:?}");
        }
        // All but the first are heard again, then there is room
        for from in &known[1..] {
            assert!(handled(&mut replies, from, &answer(), now + FORGOTTEN / 2));
        }
        find(&mut replies, &new, now + FORGOTTEN);
    }

    #[test]
    fn what_is_kept_is_small_and_forgotten_soon() {
        let (mut replies, now) = (Replies::new(&addr("192.0.2.1:21116")), Instant::now());
        let from = addr("198.51.100.1:21116");
        let large = message(Union::RequestRelay(RequestRelay {
            uuid: "x".repeat(KEPT_SIZE as usize),
            ..Default::default()
        }));
        let checks = asked(&mut replies, &from, now);
        replies.take(&from, large, now);
        // Those of one address leave room for another's
        let (other, later) = (addr("203.0.113.9:21116"), now + Duration::from_secs(1));
        for n in 0..10 {
            replies.take(&other, call(n), later);
        }
        for n in 1..10 {
            replies.take(&from, call(n), later);
        }
        // The first one is too old by then
        assert_eq!(
            replies.take(&from, checks[0].clone(), now + KEPT_TIME),
            Next::Handle(vec![call(1)])
        );
        // An address the server gave up doesn't stay
        assert!(handled(&mut replies, &from, &answer(), now + FORGOTTEN));
        assert!(!handled(
            &mut replies,
            &from,
            &answer(),
            now + FORGOTTEN * 2
        ));
    }

    /// A registration without the server's answer and with those of
    /// `others`: whether the server is asked something.
    fn round(replies: &mut Replies, now: &mut Instant, others: &[&TargetAddr]) -> bool {
        for other in others {
            replies.take(other, answer(), *now);
        }
        *now += Duration::from_secs(3);
        !replies.unanswered(*now).is_empty()
    }

    /// Whether a message from `from` counts.
    fn counts(replies: &mut Replies, now: Instant, from: &TargetAddr) -> bool {
        handled(replies, from, &call(0), now)
    }

    #[test]
    fn without_a_health_check_the_one_address_that_answers_counts() {
        let server = addr("192.0.2.1:21116");
        let (one, two) = (addr("198.51.100.1:21116"), addr("198.51.100.2:21116"));
        let (mut replies, now) = (Replies::new(&server), &mut Instant::now());
        for _ in 0..QUESTIONS {
            assert!(
                !round(&mut replies, now, &[]),
                "nobody answers, nothing to ask"
            );
            assert!(round(&mut replies, now, &[&one]));
            assert!(!counts(&mut replies, *now, &one));
        }
        // Not while two answer
        assert!(round(&mut replies, now, &[&one, &two]));
        assert!(!counts(&mut replies, *now, &one));
        assert!(!round(&mut replies, now, &[&one, &one]));
        assert!(counts(&mut replies, *now, &one) && !counts(&mut replies, *now, &two));
        // The server's own address goes first
        assert!(counts(&mut replies, *now, &server));
        for _ in 0..QUESTIONS + 3 {
            assert!(round(&mut replies, now, &[&one]));
        }
        assert!(!counts(&mut replies, *now, &one));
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

    #[test]
    fn only_a_real_registration_counts_as_one() {
        use hbb_common::rendezvous_proto::{RegisterPeerResponse, RegisterPkResponse};
        let start = (Instant::now(), SystemTime::now());
        let at = |awake: u64, clock: u64| {
            (
                start.0 + Duration::from_secs(awake),
                start.1 + Duration::from_secs(clock),
            )
        };
        let peer = |request_pk| {
            Union::RegisterPeerResponse(RegisterPeerResponse {
                request_pk,
                ..Default::default()
            })
        };
        let key = |result: Answer| {
            Union::RegisterPkResponse(RegisterPkResponse {
                result: result.into(),
                ..Default::default()
            })
        };
        let mut last = LastAnswer::default();
        let mut anew = |msg: Union, now| last.registers_anew(Some(&msg), now);

        assert!(anew(peer(false), at(0, 0)), "the first answer");
        assert!(!anew(peer(false), at(15, 15)), "a heartbeat");
        assert!(!anew(peer(false), at(33, 33)), "one with a lost packet");
        assert!(anew(peer(false), at(70, 70)), "after a silence");
        // A sleeping computer, whose clock for spans stands still
        assert!(anew(peer(false), at(80, 4000)));
        assert!(!anew(peer(false), at(95, 4015)));
        // A restarted server asks for the key: once, when it took it
        assert!(!anew(peer(true), at(110, 4030)));
        assert!(!anew(key(Answer::NOT_SUPPORT), at(111, 4031)));
        assert!(anew(key(Answer::OK), at(112, 4032)));
        assert!(!anew(peer(false), at(125, 4045)));
        // Nothing else says anything, and a clock set back is no silence
        assert!(!LastAnswer::default().registers_anew(None, start));
        assert!(!anew(peer(false), at(140, 0)));
    }
}
