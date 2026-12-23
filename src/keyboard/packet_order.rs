//! The order of injected Unicode text and keys with Input Source 2.
//!
//! The keyboard hook sees both, but the keys go on to the window and come back
//! from Flutter a moment later. Text sent right away would overtake the Tab
//! before it. So the hook notes each key it lets through, and text waits until
//! the keys ahead of it have come back.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// How long text waits for a key. Flutter keeps some for itself (a shortcut,
/// the Windows key), and those never come back.
pub const KEY_WAIT: Duration = Duration::from_millis(500);

#[derive(Debug)]
enum Item {
    Key {
        scan_code: u32,
        down: bool,
        at: Instant,
    },
    Text(char),
}

#[derive(Debug, Default)]
pub struct PacketOrder {
    items: VecDeque<Item>,
}

impl PacketOrder {
    /// The hook let a key through to the window.
    pub fn key(&mut self, scan_code: u32, down: bool, now: Instant) {
        while matches!(self.items.front(), Some(Item::Key { at, .. }) if Self::late(*at, now)) {
            self.items.pop_front();
        }
        self.items.push_back(Item::Key {
            scan_code,
            down,
            at: now,
        });
    }

    /// The hook saw text. Send what [`Self::ready`] gives next.
    pub fn text(&mut self, text: char) {
        self.items.push_back(Item::Text(text));
    }

    /// Flutter hands on a key: the text that belongs before it. A key the hook
    /// did not see changes nothing.
    pub fn before_key(&mut self, scan_code: u32, down: bool) -> String {
        let found = self.items.iter().position(
            |item| matches!(item, Item::Key { scan_code: s, down: d, .. } if *s == scan_code && *d == down),
        );
        let Some(found) = found else {
            return String::new();
        };
        self.items
            .drain(..=found)
            .filter_map(|item| match item {
                Item::Text(text) => Some(text),
                Item::Key { .. } => None,
            })
            .collect()
    }

    /// The text no key is ahead of any more.
    pub fn ready(&mut self, now: Instant) -> String {
        let mut text = String::new();
        while let Some(item) = self.items.front() {
            match item {
                Item::Text(c) => text.push(*c),
                Item::Key { at, .. } if Self::late(*at, now) => {}
                Item::Key { .. } => break,
            }
            self.items.pop_front();
        }
        text
    }

    pub fn has_text(&self) -> bool {
        self.items.iter().any(|item| matches!(item, Item::Text(_)))
    }

    fn late(at: Instant, now: Instant) -> bool {
        now.saturating_duration_since(at) >= KEY_WAIT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAB: u32 = 0x0F;
    const ENTER: u32 = 0x1C;

    fn type_text(order: &mut PacketOrder, text: &str) {
        text.chars().for_each(|c| order.text(c));
    }

    #[test]
    fn text_keeps_its_place_between_the_keys_flutter_returns_later() {
        let now = Instant::now();
        let mut order = PacketOrder::default();
        type_text(&mut order, "user");
        assert_eq!(order.ready(now), "user", "nothing is ahead of it");
        for down in [true, false] {
            order.key(TAB, down, now);
        }
        type_text(&mut order, "päss😀");
        for down in [true, false] {
            order.key(ENTER, down, now);
        }
        assert_eq!(order.ready(now), "", "the Tab is still on its way");

        assert_eq!(order.before_key(TAB, true), "");
        assert_eq!(order.ready(now), "", "the Tab is still held");
        assert_eq!(order.before_key(TAB, false), "");
        assert_eq!(order.ready(now), "päss😀");
        assert_eq!(order.before_key(ENTER, true), "");
        assert_eq!(order.before_key(ENTER, false), "");
        assert!(!order.has_text());
    }

    #[test]
    fn a_key_flutter_keeps_does_not_hold_text_back() {
        let start = Instant::now();
        let mut order = PacketOrder::default();
        order.key(TAB, true, start);
        order.text('a');
        order.key(ENTER, true, start);
        order.text('b');
        // Enter came back, the Tab didn't: what was typed before Enter goes first
        assert_eq!(order.before_key(ENTER, true), "a");
        assert_eq!(order.ready(start), "b");

        order.key(TAB, true, start);
        order.text('c');
        assert_eq!(order.ready(start + KEY_WAIT / 2), "");
        assert_eq!(order.ready(start + KEY_WAIT), "c");
    }

    #[test]
    fn a_key_the_hook_did_not_see_leaves_the_order_alone() {
        let now = Instant::now();
        let mut order = PacketOrder::default();
        order.key(TAB, true, now);
        order.text('a');
        assert_eq!(order.before_key(ENTER, true), "");
        assert_eq!(order.ready(now), "");
        assert_eq!(order.before_key(TAB, true), "");
        assert_eq!(order.ready(now), "a");
    }
}
