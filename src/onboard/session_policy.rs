//! The organization policy's session rules: the switches of its features
//! group and its allowed and blocked IP ranges (`GET /api/nd/device-policy`,
//! `policies.features`, `policies.network.ip_allowlist` and
//! `policies.network.ip_blocklist`).
//!
//! - A feature switched off is off in every session of this computer,
//!   whatever its own setting, the operator's account or the person's
//!   switch in the connection manager say ([`SessionPolicy::allows`],
//!   [`SessionPolicy::allows_switch`]). On and not set leave the feature to
//!   the computer's own setting, as the server's account features do: a
//!   policy never turns on what the person at the computer turned off.
//! - With allowed IP ranges, a connection from any other address is
//!   refused before it signs in, and one from a blocked range always
//!   ([`SessionPolicy::blocks_ip`], [`SessionPolicy::allows_ip`]): the
//!   address of a direct connection, or the one the server names for a
//!   connection through it.
//!
//! The rules apply to sessions that start after the policy arrived; a
//! switch turned off also can't be turned back on in a running session.
//!
//! This file uses nothing but std, so its tests also run on their own:
//! `rustc --edition 2021 --test src/onboard/session_policy.rs`.

use std::net::IpAddr;

/// The client options of the features a policy can switch off, by their
/// name in the policy's features group.
pub const FEATURE_OPTIONS: [(&str, &str); 5] = [
    ("allow_file_transfer", "enable-file-transfer"),
    ("allow_clipboard", "enable-clipboard"),
    ("allow_audio", "enable-audio"),
    ("allow_recording", "enable-record-session"),
    ("allow_printing", "enable-remote-printer"),
];

/// The connection manager's switches, by the client option of their
/// feature (printing has no switch there).
const SWITCH_OPTIONS: [(&str, &str); 4] = [
    ("file", "enable-file-transfer"),
    ("clipboard", "enable-clipboard"),
    ("audio", "enable-audio"),
    ("recording", "enable-record-session"),
];

/// A setting of the features group as the policy gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    /// Missing or null: no rule.
    NotSet,
    On,
    Off,
    /// Of another kind than true or false.
    Malformed,
}

/// The session rules of an organization's policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPolicy {
    /// The client options (`enable-…`) the policy switched off.
    pub off: Vec<&'static str>,
    /// The allowed IP ranges; None for no rule. Some of an empty list lets
    /// nobody in: a list of the wrong kind.
    pub ranges: Option<Vec<String>>,
    /// The blocked IP ranges; None for a list of the wrong kind, which
    /// blocks everybody.
    pub blocked: Option<Vec<String>>,
}

impl Default for SessionPolicy {
    fn default() -> Self {
        SessionPolicy { off: Vec::new(), ranges: None, blocked: Some(Vec::new()) }
    }
}

impl SessionPolicy {
    /// The rules of `features`, the switch of each name of
    /// [`FEATURE_OPTIONS`] (a group of the wrong kind gives Malformed for
    /// each), and of `ranges`, the IP ranges ([`Ranges`]). A switch of the
    /// wrong kind counts as off, so a policy nobody can read leaves nothing
    /// on that it might have turned off.
    pub fn of(features: impl Fn(&str) -> Switch, ranges: Ranges) -> Self {
        let off = FEATURE_OPTIONS
            .iter()
            .filter(|(name, _)| matches!(features(name), Switch::Off | Switch::Malformed))
            .map(|(_, option)| *option)
            .collect();
        let ranges = match ranges {
            Ranges::NotSet => None,
            Ranges::Malformed => Some(Vec::new()),
            Ranges::List(list) => {
                let list: Vec<String> = list.into_iter().map(|r| r.trim().to_owned()).collect();
                // An emptied list is no rule, as the console saves it
                (!list.is_empty()).then_some(list)
            }
        };
        SessionPolicy { off, ranges, ..Default::default() }
    }

    /// The same rules with the blocked IP ranges `blocked`.
    pub fn blocking(mut self, blocked: Ranges) -> Self {
        self.blocked = match blocked {
            Ranges::NotSet => Some(Vec::new()),
            Ranges::Malformed => None,
            Ranges::List(list) => Some(list),
        };
        self
    }

    /// Whether a session may use the feature of the client option
    /// `option` (`enable-file-transfer` and the rest); options the policy
    /// has no switch for are allowed.
    pub fn allows(&self, option: &str) -> bool {
        !self.off.iter().any(|off| *off == option)
    }

    /// Whether the connection manager's switch `name` ("file",
    /// "clipboard", "audio", "recording") may turn its feature on.
    pub fn allows_switch(&self, name: &str) -> bool {
        SWITCH_OPTIONS
            .iter()
            .find(|(switch, _)| *switch == name)
            .map_or(true, |(_, option)| self.allows(option))
    }

    /// Whether `ip` is in a blocked range, which counts before
    /// [`Self::allows_ip`].
    pub fn blocks_ip(&self, ip: IpAddr) -> bool {
        self.blocked
            .as_ref()
            .map_or(true, |blocked| blocked.iter().any(|range| range_contains(range, ip)))
    }

    /// Whether the allowed IP ranges let a connection from `ip` sign in.
    pub fn allows_ip(&self, ip: IpAddr) -> bool {
        self.ranges
            .as_ref()
            .map_or(true, |ranges| ranges.iter().any(|range| range_contains(range, ip)))
    }

    /// Whether the policy has any session rule.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// The allowed IP ranges as the policy gave them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ranges {
    /// Missing or null: no rule.
    NotSet,
    /// Not a list: nobody may connect.
    Malformed,
    /// The entries of the list; an entry that was no text is "", which
    /// matches no address.
    List(Vec<String>),
}

/// Whether the range `range`, an IP address or a range in CIDR notation
/// ("192.168.1.0/24", "2001:db8::/32"), holds `ip`. An IPv4 address in an
/// IPv6 socket ("::ffff:192.0.2.7") is the IPv4 address. A range that is
/// neither holds nothing; host bits in a range are ignored, as the
/// server's check takes "10.0.0.5/8".
pub fn range_contains(range: &str, ip: IpAddr) -> bool {
    let ip = canonical(ip);
    let range = range.trim();
    let (address, bits) = match range.split_once('/') {
        Some((address, bits)) => match prefix_length(bits) {
            Some(bits) => (address, Some(bits)),
            None => return false,
        },
        None => (range, None),
    };
    let Ok(address) = address.parse::<IpAddr>() else {
        return false;
    };
    let address = if bits.is_none() { canonical(address) } else { address };
    match (address, ip) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            prefix_equal(&a.octets(), &b.octets(), bits.unwrap_or(32), 32)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            prefix_equal(&a.octets(), &b.octets(), bits.unwrap_or(128), 128)
        }
        _ => false,
    }
}

/// The prefix length after the slash of a range: decimal digits without a
/// leading zero, as the server's check takes them ("/024" and "/+8" are
/// none).
fn prefix_length(text: &str) -> Option<u8> {
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if !digits || (text.len() > 1 && text.starts_with('0')) {
        return None;
    }
    text.parse().ok()
}

/// An IPv4-mapped IPv6 address as the IPv4 address.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

/// Whether the first `bits` bits of `a` and `b` are equal; false for more
/// bits than `max`.
fn prefix_equal(a: &[u8], b: &[u8], bits: u8, max: u8) -> bool {
    if bits > max {
        return false;
    }
    let whole = (bits / 8) as usize;
    if a[..whole] != b[..whole] {
        return false;
    }
    let rest = bits % 8;
    if rest == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rest);
    a[whole] & mask == b[whole] & mask
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn switches<'a>(pairs: &'a [(&'a str, Switch)]) -> impl Fn(&str) -> Switch + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(n, _)| *n == name)
                .map_or(Switch::NotSet, |(_, s)| *s)
        }
    }

    #[test]
    fn off_turns_a_feature_off_on_and_not_set_leave_it_to_the_computer() {
        let p = SessionPolicy::of(
            switches(&[
                ("allow_file_transfer", Switch::Off),
                ("allow_clipboard", Switch::On),
                ("allow_printing", Switch::Off),
            ]),
            Ranges::NotSet,
        );
        assert!(!p.allows("enable-file-transfer"));
        assert!(!p.allows("enable-remote-printer"));
        assert!(p.allows("enable-clipboard"));
        assert!(p.allows("enable-audio"));
        assert!(p.allows("enable-record-session"));
        // Options the policy has no switch for
        assert!(p.allows("enable-keyboard"));
        assert!(p.allows("enable-terminal"));
    }

    #[test]
    fn printing_and_file_transfer_are_separate() {
        let printing_off = SessionPolicy::of(switches(&[("allow_printing", Switch::Off)]), Ranges::NotSet);
        assert!(printing_off.allows("enable-file-transfer"));
        assert!(!printing_off.allows("enable-remote-printer"));
        let files_off = SessionPolicy::of(switches(&[("allow_file_transfer", Switch::Off)]), Ranges::NotSet);
        assert!(!files_off.allows("enable-file-transfer"));
        assert!(files_off.allows("enable-remote-printer"));
    }

    #[test]
    fn a_switch_of_the_wrong_kind_counts_as_off() {
        let p = SessionPolicy::of(switches(&[("allow_audio", Switch::Malformed)]), Ranges::NotSet);
        assert!(!p.allows("enable-audio"));
        assert!(p.allows("enable-clipboard"));
    }

    #[test]
    fn the_connection_managers_switches_follow_their_feature() {
        let p = SessionPolicy::of(
            switches(&[
                ("allow_file_transfer", Switch::Off),
                ("allow_clipboard", Switch::Off),
                ("allow_audio", Switch::Off),
                ("allow_recording", Switch::Off),
            ]),
            Ranges::NotSet,
        );
        for name in ["file", "clipboard", "audio", "recording"] {
            assert!(!p.allows_switch(name), "{name}");
        }
        for name in ["keyboard", "restart", "block_input", "privacy_mode"] {
            assert!(p.allows_switch(name), "{name}");
        }
        assert!(SessionPolicy::default().allows_switch("file"));
    }

    #[test]
    fn no_ranges_let_every_address_in() {
        assert!(SessionPolicy::default().allows_ip(ip("203.0.113.9")));
        let emptied = SessionPolicy::of(|_| Switch::NotSet, Ranges::List(vec![]));
        assert_eq!(emptied.ranges, None);
        assert!(emptied.allows_ip(ip("203.0.113.9")));
        assert!(emptied.is_empty());
    }

    #[test]
    fn ranges_let_in_only_their_addresses() {
        let p = SessionPolicy::of(
            |_| Switch::NotSet,
            Ranges::List(vec![
                " 10.0.1.0/24".into(),
                "192.0.2.7".into(),
                "2001:db8::/32".into(),
            ]),
        );
        assert!(!p.is_empty());
        assert!(p.allows_ip(ip("10.0.1.200")));
        assert!(!p.allows_ip(ip("10.0.2.1")));
        assert!(p.allows_ip(ip("192.0.2.7")));
        assert!(!p.allows_ip(ip("192.0.2.8")));
        assert!(p.allows_ip(ip("2001:db8:1::5")));
        assert!(!p.allows_ip(ip("2001:db9::5")));
        // An IPv4 caller on a dual-stack socket
        assert!(p.allows_ip(ip("::ffff:10.0.1.3")));
        assert!(!p.allows_ip(ip("::ffff:10.0.3.3")));
    }

    #[test]
    fn ranges_of_the_wrong_kind_let_nobody_in() {
        let p = SessionPolicy::of(|_| Switch::NotSet, Ranges::Malformed);
        assert!(!p.allows_ip(ip("10.0.0.1")));
        let only_bad = SessionPolicy::of(|_| Switch::NotSet, Ranges::List(vec!["".into(), "not-a-range".into()]));
        assert!(!only_bad.allows_ip(ip("10.0.0.1")));
    }

    #[test]
    fn range_notation() {
        assert!(range_contains("0.0.0.0/0", ip("198.51.100.1")));
        assert!(!range_contains("0.0.0.0/0", ip("2001:db8::1")));
        assert!(range_contains("::/0", ip("2001:db8::1")));
        // Host bits are ignored, as the server's check allows them
        assert!(range_contains("10.0.0.5/8", ip("10.200.0.1")));
        assert!(range_contains("10.0.0.0/9", ip("10.127.255.255")));
        assert!(!range_contains("10.0.0.0/9", ip("10.128.0.0")));
        assert!(range_contains("192.0.2.7/32", ip("192.0.2.7")));
        assert!(!range_contains("192.0.2.7/33", ip("192.0.2.7")));
        assert!(!range_contains("192.0.2.0/", ip("192.0.2.7")));
        assert!(!range_contains("192.0.2.0/+8", ip("192.0.2.7")));
        assert!(!range_contains("192.0.2.0/024", ip("192.0.2.7")));
        assert!(!range_contains("192.0.2", ip("192.0.2.7")));
        assert!(range_contains("::ffff:192.0.2.7", ip("192.0.2.7")));
    }
}
