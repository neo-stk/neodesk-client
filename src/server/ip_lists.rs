//! The addresses that may connect to this computer and those that may not
//! (Settings, Security). An address on both lists stays out.
//!
//! An entry is an address or a network in CIDR notation, IPv4 or IPv6. The
//! organization's ranges come on top (onboard/session_policy.rs).

use cidr_utils::cidr::IpCidr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The option with the addresses that may not connect, named as in RustDesk.
pub const OPTION_IP_BLOCKLIST: &str = "ip-blacklist";

/// The entry of the allowed addresses that lets every address in.
const EVERYBODY: &str = "0.0.0.0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// It is on the list of blocked addresses
    Blocked,
    /// There is a list of allowed addresses, and it isn't on it
    NotAllowed,
}

/// Why `ip` may not connect with these two lists, as the options hold them;
/// None when it may.
pub fn refusal(ip: IpAddr, blocked: &str, allowed: &str) -> Option<Refused> {
    if entries(blocked).iter().any(|entry| names(entry, ip)) {
        return Some(Refused::Blocked);
    }
    let allowed = entries(allowed);
    let may = allowed.is_empty() || allowed.iter().any(|entry| entry == EVERYBODY || names(entry, ip));
    (!may).then_some(Refused::NotAllowed)
}

/// The entries of a list, without the spaces around them. An entry of only
/// spaces stays as an empty one, which names no address: such a list of
/// allowed addresses lets nobody in.
fn entries(option: &str) -> Vec<String> {
    option
        .split(',')
        .filter(|entry| !entry.is_empty())
        .map(|entry| entry.trim().to_owned())
        .collect()
}

/// Whether the entry is an address or a network.
#[cfg_attr(not(any(windows, target_os = "linux", target_os = "macos")), allow(dead_code))]
pub fn is_rule(entry: &str) -> bool {
    IpCidr::from_str(entry).is_ok()
}

/// Whether the entry lets every IPv4 or every IPv6 address in: [`EVERYBODY`], or
/// a network with the first and the last one in it.
#[cfg_attr(not(any(windows, target_os = "linux", target_os = "macos")), allow(dead_code))]
pub fn is_for_everybody(entry: &str) -> bool {
    let holds = |first: IpAddr, last: IpAddr| names(entry, first) && names(entry, last);
    entry == EVERYBODY
        || holds(Ipv4Addr::UNSPECIFIED.into(), Ipv4Addr::BROADCAST.into())
        || holds(Ipv6Addr::UNSPECIFIED.into(), Ipv6Addr::from(u128::MAX).into())
}

/// Whether the entry is `ip` or a network it is in. A caller's
/// `::ffff:192.0.2.7` arrives as 192.0.2.7, so an entry written that way
/// means the IPv4 address too; other IPv6 networks hold no IPv4 address.
fn names(entry: &str, ip: IpAddr) -> bool {
    IpCidr::from_str(entry).map_or(false, |net| match (net, ip) {
        (IpCidr::V6(net), IpAddr::V4(ip)) => {
            net.first_as_ipv6_addr().to_ipv4_mapped().is_some() && net.contains(ip.to_ipv6_mapped())
        }
        _ => net.contains(ip),
    })
}

#[cfg(test)]
mod tests {
    use super::{Refused::*, *};

    #[test]
    fn a_blocked_address_stays_out_also_when_it_is_allowed() {
        for (ip, blocked, allowed, expected) in [
            // No list, or one that was emptied
            ("192.0.2.7", "", "", None),
            ("192.0.2.7", ",", ",", None),
            // Blocked: an address, a network, IPv6
            ("192.0.2.7", "192.0.2.7", "", Some(Blocked)),
            ("192.0.2.8", "192.0.2.7", "", None),
            ("198.51.100.255", "192.0.2.7, 198.51.100.0/24", "", Some(Blocked)),
            ("198.51.101.0", "192.0.2.7, 198.51.100.0/24", "", None),
            ("2001:db8:1::abcd", "2001:db8:1::/48", "", Some(Blocked)),
            ("2001:db8:2::1", "2001:db8:1::/48", "", None),
            // On both lists, whichever names it closer
            ("10.0.0.5", "10.0.0.5", "10.0.0.0/8", Some(Blocked)),
            ("10.0.0.5", "10.0.0.0/8", "10.0.0.5", Some(Blocked)),
            ("10.0.0.5", "10.0.0.5", "0.0.0.0", Some(Blocked)),
            ("10.0.0.6", "10.0.0.5", "10.0.0.0/8", None),
            ("192.0.2.7", "10.0.0.5", "10.0.0.0/8", Some(NotAllowed)),
            // Everything of one kind
            ("192.0.2.7", "0.0.0.0/0", "", Some(Blocked)),
            ("192.0.2.7", "::/0", "", None),
            ("2001:db8::1", "::/0", "", Some(Blocked)),
            // An IPv4 address written as IPv6
            ("192.0.2.7", "::ffff:192.0.2.7", "", Some(Blocked)),
            ("192.0.2.7", "::ffff:192.0.3.0/120", "", None),
            // Entries nobody can read name no address
            ("192.0.2.7", "192.0.2.7-9, , nonsense", "", None),
            ("192.0.2.7", "", " ", Some(NotAllowed)),
            ("10.0.0.1", "", "192.168.1.0/24, 10.0.0.1 ,,", None),
        ] {
            let result = refusal(ip.parse().unwrap(), blocked, allowed);
            assert_eq!(result, expected, "{ip}, blocked {blocked:?}, allowed {allowed:?}");
        }
    }
}
