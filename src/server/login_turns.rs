//! Turns for login tries (NeoDesk), for callers that come through the relay.
//! Their wrong tries count together: after some in all, each of these callers
//! waits for its turn. The wait stays short, so the owner always gets in.

use hbb_common::tokio;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// How many wrong tries in all go without a wait.
const FREE_TRIES: u32 = 10;
/// The first wait; it doubles with each wrong try.
const FIRST_PAUSE: Duration = Duration::from_millis(250);
/// The longest between two tries: a password, a 2FA code, the caller's ID.
const LONGEST_PAUSE: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(3),
];
/// A caller waits at most this long; the other side gives up later.
const LONGEST_WAIT: Duration = Duration::from_secs(15);
/// Without a wrong try for so long, the count starts anew.
const FORGET: Duration = Duration::from_secs(600);

#[derive(Default)]
struct Turns {
    wrong: u32,
    last_wrong: Option<Instant>,
    next: Option<Instant>,
}

impl Turns {
    const NEW: Self = Self {
        wrong: 0,
        last_wrong: None,
        next: None,
    };

    /// How long the try at `now` waits; None when too many wait already.
    fn take(&mut self, now: Instant, longest: Duration) -> Option<Duration> {
        if self
            .last_wrong
            .map_or(false, |at| now.duration_since(at) >= FORGET)
        {
            *self = Self::default();
        }
        let Some(over) = self.wrong.checked_sub(FREE_TRIES) else {
            return Some(Duration::ZERO);
        };
        let turn = self.next.map_or(now, |next| next.max(now));
        let wait = turn.duration_since(now);
        if wait > LONGEST_WAIT {
            return None;
        }
        self.next = Some(turn + (FIRST_PAUSE * (1 << over.min(10))).min(longest));
        Some(wait)
    }

    fn note(&mut self, wrong: bool, now: Instant) {
        if wrong {
            self.wrong = self.wrong.saturating_add(1);
            self.last_wrong = Some(now);
        } else {
            *self = Self::default();
        }
    }
}

static TURNS: [Mutex<Turns>; 3] = [
    Mutex::new(Turns::NEW),
    Mutex::new(Turns::NEW),
    Mutex::new(Turns::NEW),
];

/// Waits for the turn of a try of kind `i` (the index of LOGIN_FAILURES).
/// False when it can't be made now.
pub(crate) async fn wait_for_turn(i: usize) -> bool {
    let wait = TURNS[i]
        .lock()
        .unwrap()
        .take(Instant::now(), LONGEST_PAUSE[i]);
    match wait {
        Some(wait) => {
            tokio::time::sleep(wait).await;
            true
        }
        None => false,
    }
}

pub(crate) fn note(i: usize, wrong: bool) {
    TURNS[i].lock().unwrap().note(wrong, Instant::now());
}

/// The key the wrong tries of `address` are counted under. Callers that take
/// turns have keys of their own.
pub(crate) fn key(address: &str, in_turn: bool) -> String {
    if in_turn {
        format!("turns {address}")
    } else {
        address.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_some_wrong_tries_each_caller_waits_a_little() {
        let (longest, now) = (LONGEST_PAUSE[0], Instant::now());
        let mut turns = Turns::default();
        for _ in 0..FREE_TRIES {
            assert_eq!(turns.take(now, longest), Some(Duration::ZERO));
            turns.note(true, now);
        }
        // From now on one after the other, further apart each time
        let mut waits = Vec::new();
        while let Some(wait) = turns.take(now, longest) {
            waits.push(wait.as_millis());
            turns.note(true, now);
        }
        assert_eq!(waits, [0, 250, 750, 1750, 3750, 6750, 9750, 12750]);
        // Later it is somebody's turn again, and never far away
        let later = now + Duration::from_secs(10);
        assert_eq!(
            turns.take(later, longest),
            Some(Duration::from_millis(5750))
        );
    }

    #[test]
    fn a_right_password_or_a_quiet_while_ends_the_wait() {
        let now = Instant::now();
        let busy = || {
            let mut turns = Turns::default();
            (0..50).for_each(|_| turns.note(true, now));
            turns.take(now, LONGEST_PAUSE[0]);
            assert_ne!(turns.take(now, LONGEST_PAUSE[0]), Some(Duration::ZERO));
            turns
        };
        let mut turns = busy();
        turns.note(false, now);
        assert_eq!(turns.take(now, LONGEST_PAUSE[0]), Some(Duration::ZERO));
        assert_eq!(
            busy().take(now + FORGET, LONGEST_PAUSE[0]),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn callers_that_take_turns_have_keys_of_their_own() {
        assert_eq!(key("192.0.2.7", false), "192.0.2.7");
        assert_ne!(key("192.0.2.7", true), key("192.0.2.7", false));
    }
}
