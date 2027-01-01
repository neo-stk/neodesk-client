//! The usage limits' **Bandwidth limit**: what each signed-in user may send
//! and receive, each direction on its own. Linux holds it with nftables:
//! traffic of the sockets in a user's slice (user.slice/user-1000.slice,
//! the same slices the CPU and memory limits use) goes through a rate
//! limiter per user, and packets over the rate are dropped, which slows TCP
//! down to it. Traffic to and from the NeoDesk server is never limited, so
//! the app's own connection stays up, and system services aren't either.
//!
//! macOS can't hold it per user ([`MACOS_UNSUPPORTED`]).
//!
//! Standard library only, so `rustc --test` runs this file on its own.

use std::net::IpAddr;

/// The nftables table NeoDesk owns; removing it lifts the limit.
pub const TABLE: &str = "neodesk_bandwidth";

/// Below this a remote session can't run, so such a limit is refused.
pub const MIN_BPS: u64 = 1_000_000;

/// The ruleset for a limit of `bps` bits per second per user and
/// direction, with `exempt` (the NeoDesk server's addresses) left out.
pub fn nft_ruleset(bps: u64, exempt: &[IpAddr]) -> String {
    let bytes = (bps / 8).max(1);
    // A fifth of a second of traffic as burst keeps TCP from stalling
    let burst = (bytes / 5).max(16_000);
    let list = |v4: bool| {
        let mut items: Vec<String> = exempt
            .iter()
            .filter(|ip| ip.is_ipv4() == v4)
            .map(IpAddr::to_string)
            .collect();
        items.sort();
        items.dedup();
        if items.is_empty() {
            String::new()
        } else {
            format!(" elements = {{ {} }};", items.join(", "))
        }
    };
    let limiter = |set: &str| {
        format!("update @{set} {{ socket cgroupv2 level 2 limit rate over {bytes} bytes/second burst {burst} bytes }} drop")
    };
    format!(
        "# NeoDesk resource control: each user's bandwidth, written by NeoDesk from\n\
# the server's usage limits, removed when they go.\n\
table inet {TABLE} {{\n\
\tset exempt4 {{ type ipv4_addr; flags interval;{} }}\n\
\tset exempt6 {{ type ipv6_addr; flags interval;{} }}\n\
\tset up {{ type cgroupsv2; size 65535; flags dynamic,timeout; timeout 1m; }}\n\
\tset down {{ type cgroupsv2; size 65535; flags dynamic,timeout; timeout 1m; }}\n\
\tchain output {{\n\
\t\ttype filter hook output priority filter; policy accept;\n\
\t\toif \"lo\" accept\n\
\t\tsocket cgroupv2 level 1 != \"user.slice\" accept\n\
\t\tip daddr @exempt4 accept\n\
\t\tip6 daddr @exempt6 accept\n\
\t\t{}\n\
\t}}\n\
\tchain input {{\n\
\t\ttype filter hook input priority filter; policy accept;\n\
\t\tiif \"lo\" accept\n\
\t\tsocket cgroupv2 level 1 != \"user.slice\" accept\n\
\t\tip saddr @exempt4 accept\n\
\t\tip6 saddr @exempt6 accept\n\
\t\t{}\n\
\t}}\n\
}}\n",
        list(true),
        list(false),
        limiter("up"),
        limiter("down"),
    )
}

/// The host of a server option (`host`, `host:port`, `[v6]:port`,
/// `https://host/path`), None for an empty one.
pub fn host(option: &str) -> Option<String> {
    let rest = option.trim();
    let rest = rest.split_once("://").map_or(rest, |(_, rest)| rest);
    let rest = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    let host = if let Some(v6) = rest.strip_prefix('[') {
        v6.split(']').next().unwrap_or(v6)
    } else if rest.matches(':').count() == 1 {
        rest.split(':').next().unwrap_or(rest)
    } else {
        rest
    };
    (!host.is_empty()).then(|| host.to_owned())
}

/// The report's reason for a limit that is followed.
pub fn detail(bps: u64) -> String {
    format!(
        "{} Mbit/s each way for each user (nftables), the NeoDesk server exempt",
        mbit(bps)
    )
}

pub fn mbit(bps: u64) -> String {
    if bps % 1_000_000 == 0 {
        (bps / 1_000_000).to_string()
    } else {
        format!("{:.1}", bps as f64 / 1_000_000.0)
    }
}

/// The pf anchor an earlier NeoDesk build loaded its rules into on macOS;
/// flushing it takes them away.
pub const PF_ANCHOR: &str = "com.apple/neodesk";

/// Why macOS doesn't follow the limit: pf matches a rule's user only in its
/// filter rules, and the dummynet rules that slow traffic down run before
/// them and ignore it (xnu bsd/net/pf.c, pf_test_dummynet), so a limit
/// can't be held per user (neodeskapp/neodesk#837).
pub const MACOS_UNSUPPORTED: &str =
    "macOS can't limit bandwidth per user: its packet filter doesn't tell users apart when it slows traffic down";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ruleset_limits_each_users_slice_and_leaves_the_server_out() {
        let exempt: Vec<IpAddr> = ["203.0.113.5", "2001:db8::1", "203.0.113.5", "198.51.100.7"]
            .iter()
            .map(|ip| ip.parse().unwrap())
            .collect();
        let text = nft_ruleset(10_000_000, &exempt);
        assert!(text.contains("set exempt4 { type ipv4_addr; flags interval; elements = { 198.51.100.7, 203.0.113.5 }; }"), "{text}");
        assert!(
            text.contains(
                "set exempt6 { type ipv6_addr; flags interval; elements = { 2001:db8::1 }; }"
            ),
            "{text}"
        );
        // 10 Mbit/s is 1.25 MB/s, per slice (level 2: user-1000.slice)
        assert!(text.contains("update @up { socket cgroupv2 level 2 limit rate over 1250000 bytes/second burst 250000 bytes } drop"), "{text}");
        assert!(
            text.contains("update @down { socket cgroupv2 level 2"),
            "{text}"
        );
        assert!(text.contains("socket cgroupv2 level 1 != \"user.slice\" accept"));
        // The exemptions come before the limiter in both chains
        for chain in ["chain output", "chain input"] {
            let body = &text[text.find(chain).unwrap()..];
            let body = &body[..body.find("\t}").unwrap()];
            let exempt_at = body.find("@exempt4").unwrap();
            let limit_at = body.find("update @").unwrap();
            assert!(exempt_at < limit_at, "{body}");
            assert!(body.find("\"lo\"").unwrap() < limit_at);
        }
        let none = nft_ruleset(1_000_000, &[]);
        assert!(
            none.contains("set exempt4 { type ipv4_addr; flags interval; }"),
            "{none}"
        );
        assert!(
            none.contains("limit rate over 125000 bytes/second burst 25000 bytes"),
            "{none}"
        );
    }

    #[test]
    fn server_hosts_are_read_from_the_options() {
        for (option, want) in [
            ("desk.example.com", Some("desk.example.com")),
            ("desk.example.com:21116", Some("desk.example.com")),
            (
                "https://desk.example.com:3375/api",
                Some("desk.example.com"),
            ),
            ("http://user@10.0.0.5", Some("10.0.0.5")),
            ("[2001:db8::1]:21116", Some("2001:db8::1")),
            ("2001:db8::1", Some("2001:db8::1")),
            ("  ", None),
        ] {
            assert_eq!(host(option).as_deref(), want, "{option}");
        }
    }
}
