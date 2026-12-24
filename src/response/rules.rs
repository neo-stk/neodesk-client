//! The isolation's firewall rules as text, per platform, for a resolved
//! allow list ([`Plan`]). Nothing here runs a program: firewall.rs hands
//! the text to the platform's tool. Every object the rules create carries
//! NeoDesk's own name, so the removal takes exactly those and nothing else:
//!
//! - Linux, nftables: the table `inet neodesk_isolation`. Its base chains
//!   come before other tables' at the same hooks and a drop there is final,
//!   so no rule another product adds lets traffic past it.
//! - macOS: the pf anchor `com.apple/000.neodesk.isolation`.
//! - Windows: Windows Firewall rules whose names start with
//!   `NeoDesk-isolation-`.
//!
//! What stays open while isolated (wire format 5.2): loopback; DHCP (UDP
//! 67 and 68, on IPv6 546 and 547) and the ICMPv6 messages of neighbour
//! discovery and router advertisements; DNS (UDP and TCP 53) to the
//! system's resolvers only; each allowed address on its allowed ports, with
//! the answers to the device's own connections there.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// One address the device may connect to, on one port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Target {
    pub addr: IpAddr,
    pub port: u16,
    pub tcp: bool,
}

/// What the firewall lets through, resolved: the allow list's and the
/// device's own servers' addresses with their ports, and the system's DNS
/// resolvers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub targets: BTreeSet<Target>,
    pub resolvers: BTreeSet<IpAddr>,
}

impl Plan {
    /// The targets with the resolvers' DNS ports, as the rules allow them.
    pub fn all_targets(&self) -> BTreeSet<Target> {
        let mut all = self.targets.clone();
        for addr in &self.resolvers {
            all.insert(Target { addr: *addr, port: 53, tcp: false });
            all.insert(Target { addr: *addr, port: 53, tcp: true });
        }
        all
    }
}

pub const NFT_TABLE: &str = "neodesk_isolation";
/// pf calls the anchors below `com.apple/` from its main rules in the order
/// of their names, so this one comes before macOS's own (`200.AirDrop`).
pub const PF_ANCHOR: &str = "com.apple/000.neodesk.isolation";
/// The line of pf's main rules that calls them.
pub const PF_PARENT: &str = "anchor \"com.apple/*\"";
pub const WIN_PREFIX: &str = "NeoDesk-isolation-";

const ICMPV6_ND: [&str; 5] = [
    "nd-router-solicit",
    "nd-router-advert",
    "nd-neighbor-solicit",
    "nd-neighbor-advert",
    "nd-redirect",
];

fn proto(tcp: bool) -> &'static str {
    if tcp {
        "tcp"
    } else {
        "udp"
    }
}

/// The nftables script: replaces NeoDesk's table in one transaction (the
/// table is created empty first so the delete never fails).
pub fn nftables(plan: &Plan) -> String {
    let mut out = String::new();
    out.push_str(&format!("table inet {NFT_TABLE}\n"));
    out.push_str(&format!("delete table inet {NFT_TABLE}\n"));
    out.push_str(&format!("table inet {NFT_TABLE} {{\n"));
    out.push_str("\tchain input {\n");
    out.push_str("\t\ttype filter hook input priority filter - 10; policy drop;\n");
    out.push_str("\t\tiif \"lo\" accept\n");
    out.push_str("\t\tct state established,related accept\n");
    out.push_str("\t\tudp sport 67 udp dport 68 accept\n");
    out.push_str("\t\tudp sport 547 udp dport 546 accept\n");
    out.push_str(&format!("\t\ticmpv6 type {{ {} }} accept\n", ICMPV6_ND.join(", ")));
    out.push_str("\t}\n");
    out.push_str("\tchain output {\n");
    out.push_str("\t\ttype filter hook output priority filter - 10; policy drop;\n");
    out.push_str("\t\toif \"lo\" accept\n");
    out.push_str("\t\tudp sport 68 udp dport 67 accept\n");
    out.push_str("\t\tudp sport 546 udp dport 547 accept\n");
    out.push_str(&format!("\t\ticmpv6 type {{ {} }} accept\n", ICMPV6_ND.join(", ")));
    for t in plan.all_targets() {
        let family = if t.addr.is_ipv4() { "ip" } else { "ip6" };
        out.push_str(&format!(
            "\t\t{family} daddr {} {} dport {} accept\n",
            t.addr,
            proto(t.tcp),
            t.port
        ));
    }
    out.push_str("\t}\n");
    out.push_str("\tchain forward {\n");
    out.push_str("\t\ttype filter hook forward priority filter - 10; policy drop;\n");
    out.push_str("\t}\n");
    out.push_str("}\n");
    out
}

/// The nftables script that removes NeoDesk's table, whether it is there
/// or not.
pub fn nftables_removal() -> String {
    format!("table inet {NFT_TABLE}\ndelete table inet {NFT_TABLE}\n")
}

/// The pf rules of NeoDesk's anchor. Every rule is `quick`, so nothing in
/// the main ruleset after the anchor lets traffic through again. `flags
/// any` takes in the connections to the allowed servers that were open
/// before pf saw them. DHCP is root's alone (configd): on a Mac every program
/// can use its ports.
pub fn pf(plan: &Plan) -> String {
    let mut out = String::new();
    out.push_str("pass quick on lo0 all\n");
    out.push_str("pass out quick inet proto udp from any port 68 to any port 67 user root\n");
    out.push_str("pass in quick inet proto udp from any port 67 to any port 68 user root\n");
    out.push_str("pass out quick inet6 proto udp from any port 546 to any port 547 user root\n");
    out.push_str("pass in quick inet6 proto udp from any port 547 to any port 546 user root\n");
    out.push_str(
        "pass quick inet6 proto icmp6 icmp6-type { routersol, routeradv, neighbrsol, neighbradv, redir }\n",
    );
    for t in plan.all_targets() {
        let family = if t.addr.is_ipv4() { "inet" } else { "inet6" };
        out.push_str(&format!(
            "pass out quick {family} proto {} to {} port {} {}keep state\n",
            proto(t.tcp),
            t.addr,
            t.port,
            if t.tcp { "flags any " } else { "" }
        ));
    }
    out.push_str("block drop quick all\n");
    out
}

/// Whether pf lists the rules of `plan` in NeoDesk's anchor. It writes them in
/// its own words and one of them as several, so the way to each server and the
/// end count.
pub fn pf_has(plan: &Plan, there: &[String]) -> Result<(), String> {
    if there.last().map_or(true, |rule| !rule.starts_with("block drop quick all")) {
        return Err("The rule that stops all other traffic isn't in the packet filter.".to_owned());
    }
    let ways = |tcp: bool, addr: IpAddr| {
        let (proto, to) = (format!(" proto {} ", proto(tcp)), format!(" to {addr} port "));
        there.iter().filter(|rule| rule.starts_with("pass out quick") && rule.contains(&proto) && rule.contains(&to)).count()
    };
    let targets = plan.all_targets();
    for target in &targets {
        let wanted = targets.iter().filter(|other| (other.addr, other.tcp) == (target.addr, target.tcp)).count();
        if ways(target.tcp, target.addr) < wanted {
            return Err(format!("The rule for {} isn't in the packet filter.", target.addr));
        }
    }
    Ok(())
}

/// Whether pf's main rules (`pfctl -s rules`) reach NeoDesk's anchor before
/// anything else decides: the call of `com.apple/*` is there, and no rule or
/// other anchor comes before it. Err says what is in the way.
pub fn pf_reaches_anchor(main: &str) -> Result<(), &'static str> {
    for line in main.lines().map(str::trim) {
        if line.starts_with(PF_PARENT) {
            return Ok(());
        }
        // Normalisation and other kinds of anchors decide nothing here
        let decides = ["pass", "block", "match", "anchor"]
            .iter()
            .any(|word| line.split_whitespace().next() == Some(word));
        if decides {
            return Err("Another product's packet filter rules come before NeoDesk's.");
        }
    }
    Err("The packet filter's rules don't call the system's anchors.")
}

/// One Windows Firewall rule NeoDesk adds; all of them block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinRule {
    pub name: String,
    pub dir: &'static str,
    /// "any", "tcp", "udp", "icmpv4", "icmpv6" or a protocol number
    pub protocol: String,
    /// ICMP message types the rule takes; empty for all.
    pub icmp_types: Vec<u8>,
    /// Remote addresses and ranges; empty for any.
    pub remote_ip: Vec<String>,
    /// Remote ports and ranges; empty for any.
    pub remote_port: Vec<String>,
    /// Local ports and ranges; empty for any.
    pub local_port: Vec<String>,
}

/// The rule group every rule of NeoDesk's carries in Windows Firewall.
pub const WIN_GROUP: &str = "NeoDesk isolation";

impl WinRule {
    /// The IP protocol number the firewall's COM interface takes (256 for
    /// any).
    fn protocol_number(&self) -> u16 {
        match self.protocol.as_str() {
            "any" => 256,
            "tcp" => 6,
            "udp" => 17,
            "icmpv4" => 1,
            "icmpv6" => 58,
            n => n.parse().unwrap_or(256),
        }
    }

    /// PowerShell that adds the rule through the firewall's COM interface
    /// (`$fw`, HNetCfg.FwPolicy2). Every value is NeoDesk's own name, a
    /// number or an address the device formatted.
    pub fn powershell(&self) -> String {
        let mut out = format!(
            "$r = New-Object -ComObject HNetCfg.FWRule; $r.Name = '{}'; $r.Grouping = '{WIN_GROUP}'; $r.Direction = {}; $r.Action = 0; $r.Protocol = {}; ",
            self.name,
            if self.dir == "in" { 1 } else { 2 },
            self.protocol_number()
        );
        if !self.icmp_types.is_empty() {
            let types: Vec<String> = self.icmp_types.iter().map(|t| format!("{t}:*")).collect();
            out.push_str(&format!("$r.IcmpTypesAndCodes = '{}'; ", types.join(",")));
        }
        if !self.remote_ip.is_empty() {
            out.push_str(&format!("$r.RemoteAddresses = '{}'; ", self.remote_ip.join(",")));
        }
        if !self.remote_port.is_empty() {
            out.push_str(&format!("$r.RemotePorts = '{}'; ", self.remote_port.join(",")));
        }
        if !self.local_port.is_empty() {
            out.push_str(&format!("$r.LocalPorts = '{}'; ", self.local_port.join(",")));
        }
        out.push_str("$r.Profiles = 2147483647; $r.Enabled = $true; $fw.Rules.Add($r)");
        out
    }

    /// The rule as one line of text, for the tests and the log.
    pub fn text(&self) -> String {
        let mut out = format!("name={} dir={} action=block protocol={}", self.name, self.dir, self.protocol);
        if !self.icmp_types.is_empty() {
            let types: Vec<String> = self.icmp_types.iter().map(|t| t.to_string()).collect();
            out.push_str(&format!(" icmptypes={}", types.join(",")));
        }
        for (key, list) in [("remoteip", &self.remote_ip), ("remoteport", &self.remote_port), ("localport", &self.local_port)] {
            if !list.is_empty() {
                out.push_str(&format!(" {key}={}", list.join(",")));
            }
        }
        out
    }
}

/// Addresses as numbers on one line: IPv4 and IPv6 apart.
fn ranges_text(ranges: &[(u128, u128)], v6: bool) -> Vec<String> {
    let addr = |n: u128| -> String {
        if v6 {
            Ipv6Addr::from(n).to_string()
        } else {
            Ipv4Addr::from(n as u32).to_string()
        }
    };
    ranges
        .iter()
        .map(|(a, b)| if a == b { addr(*a) } else { format!("{}-{}", addr(*a), addr(*b)) })
        .collect()
}

/// The ranges of `0..=max` that `taken` (sorted, inclusive ranges) leaves.
fn complement(taken: &[(u128, u128)], max: u128) -> Vec<(u128, u128)> {
    let mut sorted = taken.to_vec();
    sorted.sort();
    let mut out = Vec::new();
    let mut next: u128 = 0;
    let mut done = false;
    for (a, b) in sorted {
        if done {
            break;
        }
        if a > next {
            out.push((next, a - 1));
        }
        if b >= next {
            if b == max {
                done = true;
            } else {
                next = b + 1;
            }
        }
    }
    if !done {
        out.push((next, max));
    }
    out
}

fn ports_complement(ports: &BTreeSet<u16>) -> Vec<String> {
    let taken: Vec<(u128, u128)> = ports.iter().map(|p| (*p as u128, *p as u128)).collect();
    complement(&taken, 65535)
        .into_iter()
        .filter_map(|(a, b)| {
            // Port 0 isn't a port Windows Firewall takes
            let a = a.max(1);
            (a <= b).then(|| if a == b { a.to_string() } else { format!("{a}-{b}") })
        })
        .collect()
}

fn v4(n: [u8; 4]) -> u128 {
    u32::from_be_bytes(n) as u128
}

fn prefix6(addr: Ipv6Addr, bits: u32) -> (u128, u128) {
    let n = u128::from(addr);
    let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
    (n & mask, (n & mask) | !mask)
}

/// Rules per family split so no rule carries more than this many address
/// entries.
const WIN_CHUNK: usize = 200;

/// ICMPv4 message types that pass inbound: the errors (3 destination
/// unreachable with "fragmentation needed", 11 time exceeded, 12 parameter
/// problem). Every other type is blocked both ways.
const WIN_ICMPV4_PASSING_IN: [u8; 3] = [3, 11, 12];
/// ICMPv6 errors that pass inbound (1 to 4, "packet too big" among them).
const WIN_ICMPV6_ERRORS: [u8; 4] = [1, 2, 3, 4];
/// ICMPv6 neighbour discovery and router messages: to and from the local
/// link only.
const WIN_ICMPV6_LOCAL_ONLY: [u8; 5] = [133, 134, 135, 136, 137];
/// ICMP types per rule.
const WIN_ICMP_CHUNK: usize = 64;
/// DHCPv6's servers and relays, where a client sends (port 547).
const DHCPV6_SERVERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);

/// Every ICMP type but `passing`.
fn icmp_types_but(passing: &[u8]) -> Vec<u8> {
    (0..=255u8).filter(|t| !passing.contains(t)).collect()
}

/// The ranges `from` without the single addresses in `points`.
fn subtract(from: &[(u128, u128)], points: &[(u128, u128)]) -> Vec<(u128, u128)> {
    let mut out = Vec::new();
    for &(a, b) in from {
        let mut inside: Vec<u128> = points.iter().map(|p| p.0).filter(|p| *p >= a && *p <= b).collect();
        inside.sort();
        inside.dedup();
        let mut start = Some(a);
        for p in inside {
            if let Some(s) = start {
                if p > s {
                    out.push((s, p - 1));
                }
            }
            start = p.checked_add(1).filter(|s| *s <= b);
        }
        if let Some(s) = start {
            out.push((s, b));
        }
    }
    out
}

/// The Windows Firewall rules. Windows Firewall lets traffic through
/// unless a block rule matches, and a block rule wins over every allow
/// rule, so NeoDesk adds only block rules, and what no rule names passes:
///
/// - every protocol to every address that isn't allowed; IPv4's link-local
///   and multicast ranges among them, whole;
/// - to the allowed addresses, TCP and UDP on every other port, and ICMP;
/// - to IPv6 link-local and multicast addresses, TCP, UDP but DHCPv6 to its
///   servers' group and DNS to a link-local resolver, and ICMPv6 but
///   neighbour discovery and router messages;
/// - inbound, every new TCP connection, UDP but DHCP's answers to the
///   client ports (from the servers' ports), and ICMP but errors and, from
///   the local link, neighbour discovery;
/// - every IP protocol but TCP, UDP and ICMP, both ways, to and from every
///   address but loopback: a rule takes one protocol number, so this is a
///   rule per number and direction.
///
/// Loopback stays open whole. Answers to the device's own connections
/// pass, as Windows Firewall keeps the state of a connection it let out.
/// `generation` makes the names of one set unique, so a new set goes in
/// before the old one goes out.
pub fn windows(plan: &Plan, generation: u64) -> Vec<WinRule> {
    let all = plan.all_targets();
    // Per address: its TCP and UDP ports
    let mut ports: BTreeMap<IpAddr, (BTreeSet<u16>, BTreeSet<u16>)> = BTreeMap::new();
    for t in &all {
        // Loopback stays open whole: no rule names it
        if t.addr.is_loopback() {
            continue;
        }
        let entry = ports.entry(t.addr).or_default();
        if t.tcp {
            entry.0.insert(t.port);
        } else {
            entry.1.insert(t.port);
        }
    }
    let loopback4 = (v4([127, 0, 0, 0]), v4([127, 255, 255, 255]));
    let broadcast = (v4([255, 255, 255, 255]), v4([255, 255, 255, 255]));
    let link_local = prefix6("fe80::".parse().unwrap(), 10);
    let multicast6 = prefix6("ff00::".parse().unwrap(), 8);
    let loopback6 = prefix6(Ipv6Addr::LOCALHOST, 128);
    let in_local6 = |a: u128| (a >= link_local.0 && a <= link_local.1) || (a >= multicast6.0 && a <= multicast6.1);
    let mut taken4 = vec![loopback4, broadcast];
    let mut taken6 = vec![loopback6, link_local, multicast6];
    for addr in ports.keys() {
        match addr {
            IpAddr::V4(a) => taken4.push((u32::from(*a) as u128, u32::from(*a) as u128)),
            IpAddr::V6(a) => taken6.push((u128::from(*a), u128::from(*a))),
        }
    }
    let mut rules = Vec::new();
    let mut n = 0;
    let mut push_icmp = |dir: &'static str,
                         protocol: &str,
                         icmp_types: &[u8],
                         remote_ip: Vec<String>,
                         remote_port: Vec<String>,
                         local_port: Vec<String>| {
        n += 1;
        rules.push(WinRule {
            name: format!("{WIN_PREFIX}{generation}-{n}"),
            dir,
            protocol: protocol.to_owned(),
            icmp_types: icmp_types.to_vec(),
            remote_ip,
            remote_port,
            local_port,
        });
    };
    macro_rules! push {
        ($dir:expr, $protocol:expr, $ip:expr, $rport:expr, $lport:expr $(,)?) => {
            push_icmp($dir, $protocol, &[], $ip, $rport, $lport)
        };
    }
    let one = |port: u16| -> BTreeSet<u16> { [port].into_iter().collect() };
    // Out: everything to every address that is not allowed
    let mut others = ranges_text(&complement(&taken4, u32::MAX as u128), false);
    others.extend(ranges_text(&complement(&taken6, u128::MAX), true));
    for chunk in others.chunks(WIN_CHUNK) {
        push!("out", "any", chunk.to_vec(), vec![], vec![]);
    }
    // Out: the allowed addresses on their other ports, grouped by the
    // ports they keep
    let mut by_ports: BTreeMap<(bool, Vec<String>), Vec<String>> = BTreeMap::new();
    for (addr, (tcp, udp)) in &ports {
        by_ports
            .entry((true, ports_complement(tcp)))
            .or_default()
            .push(addr.to_string());
        by_ports
            .entry((false, ports_complement(udp)))
            .or_default()
            .push(addr.to_string());
    }
    for ((tcp, blocked), addrs) in by_ports {
        if blocked.is_empty() {
            continue;
        }
        for chunk in addrs.chunks(WIN_CHUNK) {
            push!("out", proto(tcp), chunk.to_vec(), blocked.clone(), vec![]);
        }
    }
    // Out: no ICMP to the allowed addresses and the broadcast address; on
    // the local link see below
    let mut icmp4: Vec<String> = ports.keys().filter(|a| a.is_ipv4()).map(|a| a.to_string()).collect();
    icmp4.push("255.255.255.255".to_owned());
    let icmp6: Vec<String> = ports
        .keys()
        .filter_map(|a| match a {
            IpAddr::V6(v6) if !in_local6(u128::from(*v6)) => Some(a.to_string()),
            _ => None,
        })
        .collect();
    for chunk in icmp4.chunks(WIN_CHUNK) {
        push!("out", "icmpv4", chunk.to_vec(), vec![], vec![]);
    }
    for chunk in icmp6.chunks(WIN_CHUNK) {
        push!("out", "icmpv6", chunk.to_vec(), vec![], vec![]);
    }
    // Out: DHCP's broadcast only to its port
    push!("out", "udp", vec!["255.255.255.255".to_owned()], ports_complement(&one(67)), vec![]);
    // Out: to link-local and multicast addresses as strictly as IPv4's:
    // no TCP; UDP only to DHCPv6's servers on 547 (and to a link-local
    // resolver the system is configured with, whose own rules keep 53);
    // ICMPv6 only neighbour discovery and router messages
    let local_resolvers: Vec<(u128, u128)> = ports
        .keys()
        .filter_map(|a| match a {
            IpAddr::V6(a) if in_local6(u128::from(*a)) => Some((u128::from(*a), u128::from(*a))),
            _ => None,
        })
        .collect();
    let dhcp6 = u128::from(DHCPV6_SERVERS);
    let local6 = ranges_text(&subtract(&[link_local, multicast6], &local_resolvers), true);
    let mut udp_points = local_resolvers.clone();
    udp_points.push((dhcp6, dhcp6));
    let local6_udp = ranges_text(&subtract(&[link_local, multicast6], &udp_points), true);
    push!("out", "tcp", local6.clone(), vec![], vec![]);
    push!("out", "udp", local6_udp, vec![], vec![]);
    push!("out", "udp", vec![DHCPV6_SERVERS.to_string()], ports_complement(&one(547)), vec![]);
    let whole_local6 = ranges_text(&[link_local, multicast6], true);
    for types in icmp_types_but(&WIN_ICMPV6_LOCAL_ONLY).chunks(WIN_ICMP_CHUNK) {
        push_icmp("out", "icmpv6", types, whole_local6.clone(), vec![], vec![]);
    }
    // In: no new connections, except DHCP's answers from the servers'
    // ports; of ICMP only errors and, from the local link, neighbour
    // discovery
    push!("in", "tcp", vec![], vec![], vec![]);
    let client_ports: BTreeSet<u16> = [68, 546].into_iter().collect();
    push!("in", "udp", vec![], vec![], ports_complement(&client_ports));
    push!("in", "udp", vec![], ports_complement(&one(67)), vec!["68".to_owned()]);
    push!("in", "udp", vec![], ports_complement(&one(547)), vec!["546".to_owned()]);
    for types in icmp_types_but(&WIN_ICMPV4_PASSING_IN).chunks(WIN_ICMP_CHUNK) {
        push_icmp("in", "icmpv4", types, vec![], vec![], vec![]);
    }
    let mut passing6 = WIN_ICMPV6_ERRORS.to_vec();
    passing6.extend(WIN_ICMPV6_LOCAL_ONLY);
    for types in icmp_types_but(&passing6).chunks(WIN_ICMP_CHUNK) {
        push_icmp("in", "icmpv6", types, vec![], vec![], vec![]);
    }
    let not_local6 = ranges_text(&complement(&[link_local, multicast6], u128::MAX), true);
    push_icmp("in", "icmpv6", &WIN_ICMPV6_LOCAL_ONLY, not_local6, vec![], vec![]);
    // Both ways: every other IP protocol, to and from every address but
    // loopback
    let mut not_loopback = ranges_text(&complement(&[loopback4], u32::MAX as u128), false);
    not_loopback.extend(ranges_text(&complement(&[loopback6], u128::MAX), true));
    for p in (0..=255u8).filter(|p| !matches!(p, 1 | 6 | 17 | 58)) {
        for dir in ["out", "in"] {
            push!(dir, &p.to_string(), not_loopback.clone(), vec![], vec![]);
        }
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        let t = |addr: &str, port, tcp| Target { addr: addr.parse().unwrap(), port, tcp };
        Plan {
            targets: [
                t("192.0.2.10", 443, true),
                t("192.0.2.10", 21116, true),
                t("192.0.2.10", 21116, false),
                t("198.51.100.20", 21117, true),
                t("2001:db8::10", 443, true),
            ]
            .into_iter()
            .collect(),
            resolvers: ["192.0.2.53".parse().unwrap()].into_iter().collect(),
        }
    }

    #[test]
    fn the_nftables_table_for_an_allow_list() {
        let expected = "\
table inet neodesk_isolation
delete table inet neodesk_isolation
table inet neodesk_isolation {
\tchain input {
\t\ttype filter hook input priority filter - 10; policy drop;
\t\tiif \"lo\" accept
\t\tct state established,related accept
\t\tudp sport 67 udp dport 68 accept
\t\tudp sport 547 udp dport 546 accept
\t\ticmpv6 type { nd-router-solicit, nd-router-advert, nd-neighbor-solicit, nd-neighbor-advert, nd-redirect } accept
\t}
\tchain output {
\t\ttype filter hook output priority filter - 10; policy drop;
\t\toif \"lo\" accept
\t\tudp sport 68 udp dport 67 accept
\t\tudp sport 546 udp dport 547 accept
\t\ticmpv6 type { nd-router-solicit, nd-router-advert, nd-neighbor-solicit, nd-neighbor-advert, nd-redirect } accept
\t\tip daddr 192.0.2.10 tcp dport 443 accept
\t\tip daddr 192.0.2.10 udp dport 21116 accept
\t\tip daddr 192.0.2.10 tcp dport 21116 accept
\t\tip daddr 192.0.2.53 udp dport 53 accept
\t\tip daddr 192.0.2.53 tcp dport 53 accept
\t\tip daddr 198.51.100.20 tcp dport 21117 accept
\t\tip6 daddr 2001:db8::10 tcp dport 443 accept
\t}
\tchain forward {
\t\ttype filter hook forward priority filter - 10; policy drop;
\t}
}
";
        assert_eq!(nftables(&plan()), expected);
    }

    #[test]
    fn the_pf_anchor_for_an_allow_list() {
        let expected = "\
pass quick on lo0 all
pass out quick inet proto udp from any port 68 to any port 67 user root
pass in quick inet proto udp from any port 67 to any port 68 user root
pass out quick inet6 proto udp from any port 546 to any port 547 user root
pass in quick inet6 proto udp from any port 547 to any port 546 user root
pass quick inet6 proto icmp6 icmp6-type { routersol, routeradv, neighbrsol, neighbradv, redir }
pass out quick inet proto tcp to 192.0.2.10 port 443 flags any keep state
pass out quick inet proto udp to 192.0.2.10 port 21116 keep state
pass out quick inet proto tcp to 192.0.2.10 port 21116 flags any keep state
pass out quick inet proto udp to 192.0.2.53 port 53 keep state
pass out quick inet proto tcp to 192.0.2.53 port 53 flags any keep state
pass out quick inet proto tcp to 198.51.100.20 port 21117 flags any keep state
pass out quick inet6 proto tcp to 2001:db8::10 port 443 flags any keep state
block drop quick all
";
        assert_eq!(pf(&plan()), expected);
    }

    #[test]
    fn pf_has_every_way_out_and_the_end() {
        let target = |addr: &str, port, tcp| Target { addr: addr.parse().unwrap(), port, tcp };
        let plan = Plan {
            targets: [target("192.0.2.10", 443, true), target("192.0.2.10", 21116, true), target("2001:db8::10", 443, true)].into(),
            ..Default::default()
        };
        // As pfctl prints them
        let whole = [
            "pass quick on lo0 all flags S/SA keep state",
            "pass out quick inet proto tcp from any to 192.0.2.10 port = 443 flags any keep state",
            "pass out quick inet proto tcp from any to 192.0.2.10 port = 21116 flags any keep state",
            "pass out quick inet6 proto tcp from any to 2001:db8::10 port = 443 flags any keep state",
            "block drop quick all",
        ]
        .map(str::to_owned);
        assert_eq!(pf_has(&plan, &whole), Ok(()));
        for gone in 1..whole.len() {
            let mut less = whole.to_vec();
            less.remove(gone);
            assert!(pf_has(&plan, &less).is_err(), "{}", whole[gone]);
        }
        assert!(pf_has(&plan, &[]).is_err());
    }

    #[test]
    fn pf_counts_only_when_nothing_comes_before_the_anchor() {
        // macOS 15 as shipped
        let system = "scrub-anchor \"com.apple/*\" all fragment reassemble\nanchor \"com.apple/*\" all\n";
        assert_eq!(pf_reaches_anchor(system), Ok(()));
        let after = format!("{system}pass quick all flags S/SA keep state\n");
        assert_eq!(pf_reaches_anchor(&after), Ok(()));
        for before in ["pass quick proto tcp all\n", "anchor \"vpn\" all\n", "block drop all\n"] {
            assert!(pf_reaches_anchor(&format!("{before}{system}")).is_err(), "{before}");
        }
        assert!(pf_reaches_anchor("").is_err());
        assert!(pf_reaches_anchor("anchor \"other/*\" all\n").is_err());
    }

    /// The Windows rules for the sample list, one per line, as
    /// `testdata/windows-rules.txt` has them for review. Written again with
    /// ND_WRITE_RULES=1.
    #[test]
    fn the_windows_rules_for_an_allow_list() {
        let text: String = windows(&plan(), 3).iter().map(|r| r.text() + "\n").collect();
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/response/testdata/windows-rules.txt");
        if std::env::var("ND_WRITE_RULES").is_ok() {
            std::fs::write(&file, &text).unwrap();
        }
        assert_eq!(text, std::fs::read_to_string(&file).unwrap());
        // A loopback address of the device's own configuration gets no
        // rule: loopback stays open
        let mut with_loopback = plan();
        with_loopback.targets.insert(Target { addr: "127.0.0.1".parse().unwrap(), port: 21116, tcp: true });
        assert_eq!(windows(&with_loopback, 3), windows(&plan(), 3));
        // Every rule NeoDesk adds carries its prefix and blocks
        for rule in windows(&plan(), 3) {
            assert!(rule.name.starts_with(WIN_PREFIX));
            assert!(rule.powershell().contains("$r.Action = 0;"));
            assert!(rule.powershell().contains("$r.Grouping = 'NeoDesk isolation';"));
        }
    }

    /// Runs `script` as root of a new user and network namespace: the
    /// rules load into the real tools without touching this computer's
    /// firewall. None where the system allows no such namespace.
    #[cfg(target_os = "linux")]
    fn in_namespace(script: &str, files: &[(&str, String)]) -> Option<(bool, String)> {
        let works = |cmd: &[&str]| {
            matches!(std::process::Command::new(cmd[0]).args(&cmd[1..]).status(), Ok(s) if s.success())
        };
        // A user namespace where the system allows one, else root (CI's
        // passwordless sudo) in a new network namespace only
        let prefix: Vec<&str> = if works(&["unshare", "-rn", "true"]) {
            vec!["unshare", "-rn"]
        } else if works(&["sudo", "-n", "unshare", "-n", "true"]) {
            vec!["sudo", "-n", "unshare", "-n"]
        } else {
            // CI (GitHub sets CI) must run them: a skip there would hide them
            assert!(std::env::var_os("CI").is_none(), "CI can't make a network namespace for the rule tests");
            eprintln!("skipped: no network namespace here");
            return None;
        };
        let dir = std::env::temp_dir().join(format!("nd-rules-{}-{}", std::process::id(), files.len()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let out = std::process::Command::new(prefix[0])
            .args(&prefix[1..])
            .args(["sh", "-eu", "-c", script])
            .current_dir(&dir)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        Some((out.status.success(), text))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nftables_loads_the_table_and_the_removal_takes_only_it() {
        if !std::path::Path::new("/usr/sbin/nft").exists() {
            assert!(std::env::var_os("CI").is_none(), "nft must be installed in CI for the rule tests");
            eprintln!("skipped: nft is not installed");
            return;
        }
        let script = "\
nft -f other.nft
nft -f rules.nft
nft -f rules.nft
nft list table inet neodesk_isolation > listed
grep -q 'policy drop' listed
grep -q 'ip daddr 192.0.2.10 tcp dport 443 accept' listed
nft -f removal.nft
nft -f removal.nft
nft list tables
";
        let files = [
            ("other.nft", "table inet other_product {\n\tchain out {\n\t\ttype filter hook output priority 0; policy accept;\n\t}\n}\n".to_owned()),
            ("rules.nft", nftables(&plan())),
            ("removal.nft", nftables_removal()),
        ];
        let Some((ok, out)) = in_namespace(script, &files) else { return };
        assert!(ok, "{out}");
        // Only the other product's table is left
        assert_eq!(out.trim(), "table inet other_product");
    }

    /// Whether Windows Firewall blocks a packet under `rules`: a block
    /// rule that matches it wins, and nothing else blocks. `icmp` is the
    /// ICMP type for the ICMP protocols.
    fn win_blocks(rules: &[WinRule], dir: &str, protocol: u8, remote: &str, rport: u16, lport: u16, icmp: u8) -> bool {
        let addr: IpAddr = remote.parse().unwrap();
        let num = |a: &str| -> u128 {
            match a.parse::<IpAddr>().unwrap() {
                IpAddr::V4(v) => u32::from(v) as u128,
                IpAddr::V6(v) => u128::from(v),
            }
        };
        let in_list = |list: &[String], hit: &dyn Fn(&str) -> bool| list.is_empty() || list.iter().any(|e| hit(e));
        let addr_hit = |e: &str| {
            let (a, b) = e.split_once('-').unwrap_or((e, e));
            let pa: IpAddr = a.parse().unwrap();
            pa.is_ipv4() == addr.is_ipv4() && num(a) <= num(remote) && num(remote) <= num(b)
        };
        let port_hit = |port: u16| {
            move |e: &str| {
                let (a, b) = e.split_once('-').unwrap_or((e, e));
                a.parse::<u16>().unwrap() <= port && port <= b.parse::<u16>().unwrap()
            }
        };
        rules.iter().any(|r| {
            let proto_hit = match r.protocol.as_str() {
                "any" => true,
                "tcp" => protocol == 6,
                "udp" => protocol == 17,
                "icmpv4" => protocol == 1 && addr.is_ipv4(),
                "icmpv6" => protocol == 58 && addr.is_ipv6(),
                n => n.parse::<u8>().unwrap() == protocol,
            };
            r.dir == dir
                && proto_hit
                && (r.icmp_types.is_empty() || r.icmp_types.contains(&icmp))
                && in_list(&r.remote_ip, &addr_hit)
                && in_list(&r.remote_port, &port_hit(rport))
                && in_list(&r.local_port, &port_hit(lport))
        })
    }

    #[test]
    fn windows_blocks_everything_it_doesnt_name() {
        let mut p = plan();
        // A DHCP server for the unicast renewal and a link-local resolver
        p.targets.insert(Target { addr: "192.0.2.67".parse().unwrap(), port: 67, tcp: false });
        p.resolvers.insert("fe80::53".parse().unwrap());
        let rules = windows(&p, 1);
        let blocked = |dir, protocol, remote, rport, lport, icmp| win_blocks(&rules, dir, protocol, remote, rport, lport, icmp);
        // What passes
        for (dir, protocol, remote, rport, lport, icmp) in [
            ("out", 6, "192.0.2.10", 443, 50000, 0),
            ("out", 17, "192.0.2.10", 21116, 50000, 0),
            ("out", 6, "2001:db8::10", 443, 50000, 0),
            ("out", 17, "192.0.2.53", 53, 50000, 0),
            ("out", 17, "fe80::53", 53, 50000, 0),
            ("out", 17, "192.0.2.67", 67, 68, 0),
            ("out", 17, "255.255.255.255", 67, 68, 0),
            ("out", 17, "ff02::1:2", 547, 546, 0),
            ("out", 58, "ff02::1:ff00:1", 0, 0, 135),
            ("out", 58, "fe80::1", 0, 0, 136),
            ("out", 58, "ff02::2", 0, 0, 133),
            ("in", 17, "192.0.2.67", 67, 68, 0),
            ("in", 17, "fe80::1", 547, 546, 0),
            ("in", 58, "fe80::1", 0, 0, 134),
            ("in", 58, "fe80::1", 0, 0, 135),
            ("in", 1, "192.0.2.10", 0, 0, 3),
            ("in", 1, "192.0.2.10", 0, 0, 11),
            ("in", 58, "2001:db8::10", 0, 0, 2),
            ("out", 47, "127.0.0.1", 0, 0, 0),
            ("out", 6, "127.0.0.1", 9, 50000, 0),
            ("in", 132, "::1", 0, 0, 0),
        ] {
            assert!(!blocked(dir, protocol, remote, rport, lport, icmp), "{dir} {protocol} {remote}:{rport} -> {lport} type {icmp} must pass");
        }
        // What doesn't
        for (dir, protocol, remote, rport, lport, icmp) in [
            ("out", 6, "203.0.113.5", 443, 50000, 0),
            ("out", 6, "192.0.2.10", 22, 50000, 0),
            ("out", 17, "192.0.2.10", 53, 50000, 0),
            ("out", 6, "192.0.2.67", 80, 50000, 0),
            ("out", 17, "192.0.2.67", 53, 50000, 0),
            ("out", 6, "fe80::53", 22, 50000, 0),
            // Every other protocol, also to and from the allowed addresses
            ("out", 2, "192.0.2.10", 0, 0, 0),
            ("out", 33, "192.0.2.10", 0, 0, 0),
            ("out", 47, "192.0.2.53", 0, 0, 0),
            ("out", 253, "2001:db8::10", 0, 0, 0),
            ("in", 89, "192.0.2.10", 0, 0, 0),
            ("in", 254, "203.0.113.5", 0, 0, 0),
            ("out", 0, "192.0.2.10", 0, 0, 0),
            // ICMP to the allowed addresses, and types not named inbound
            ("out", 1, "192.0.2.10", 0, 0, 8),
            ("out", 1, "192.0.2.10", 0, 0, 42),
            ("out", 58, "2001:db8::10", 0, 0, 128),
            ("out", 58, "2001:db8::10", 0, 0, 160),
            ("in", 1, "192.0.2.10", 0, 0, 0),
            ("in", 1, "203.0.113.5", 0, 0, 42),
            ("in", 58, "2001:db8::10", 0, 0, 161),
            ("in", 58, "2001:db8::10", 0, 0, 135),
            // IPv6 link-local and multicast as strictly as IPv4's
            ("out", 6, "fe80::1", 80, 50000, 0),
            ("out", 6, "ff02::1", 80, 50000, 0),
            ("out", 17, "fe80::9", 547, 546, 0),
            ("out", 17, "ff02::fb", 5353, 5353, 0),
            ("out", 17, "ff02::1:2", 53, 546, 0),
            ("out", 58, "ff02::1", 0, 0, 128),
            ("out", 58, "fe80::1", 0, 0, 143),
            ("out", 47, "fe80::1", 0, 0, 0),
            ("out", 6, "169.254.1.1", 80, 50000, 0),
            ("out", 17, "224.0.0.251", 5353, 5353, 0),
            // Inbound: new connections, UDP but DHCP's answers
            ("in", 6, "192.0.2.10", 50000, 22, 0),
            ("in", 17, "192.0.2.10", 21116, 50000, 0),
            ("in", 17, "203.0.113.5", 5353, 68, 0),
            ("in", 17, "fe80::1", 53, 546, 0),
        ] {
            assert!(blocked(dir, protocol, remote, rport, lport, icmp), "{dir} {protocol} {remote}:{rport} -> {lport} type {icmp} must be blocked");
        }
    }

    /// An isolation keeps the managers the Wazuh agent really uses, with
    /// their protocol: UDP stays UDP on every platform.
    #[test]
    fn the_wazuh_managers_stay_reachable_with_their_protocol() {
        use crate::fleet::wazuh::text::Server;
        let servers = [
            Server { address: "192.0.2.30".to_owned(), port: 1515, udp: true },
            Server { address: "2001:DB8::30".to_owned(), port: 1514, udp: false },
            // Never a rule for an address the job's check wouldn't take
            Server { address: "bad host".to_owned(), port: 1514, udp: false },
        ];
        let entries = super::super::firewall::manager_entries(&servers, &[]);
        assert_eq!(entries.len(), 2, "{entries:?}");
        let mut p = plan();
        for (host, ports) in &entries {
            for port in ports {
                p.targets.insert(Target { addr: host.parse().unwrap(), port: port.port, tcp: port.tcp });
            }
        }
        let nft = nftables(&p);
        assert!(nft.contains("ip daddr 192.0.2.30 udp dport 1515 accept"), "{nft}");
        assert!(!nft.contains("ip daddr 192.0.2.30 tcp dport 1515"), "{nft}");
        assert!(nft.contains("ip6 daddr 2001:db8::30 tcp dport 1514 accept"), "{nft}");
        let anchor = pf(&p);
        assert!(anchor.contains("pass out quick inet proto udp to 192.0.2.30 port 1515 keep state"), "{anchor}");
        assert!(!anchor.contains("proto tcp to 192.0.2.30 port 1515"), "{anchor}");
        let rules = windows(&p, 1);
        assert!(!win_blocks(&rules, "out", 17, "192.0.2.30", 1515, 50000, 0), "UDP to the manager is blocked on Windows");
        assert!(win_blocks(&rules, "out", 6, "192.0.2.30", 1515, 50000, 0), "TCP to it passes on Windows");
        assert!(!win_blocks(&rules, "out", 6, "2001:db8::30", 1514, 50000, 0));
        // The allow list's ports for the role come with each manager
        let role = [super::super::wire::Port { port: 55000, tcp: true }];
        let with_role = super::super::firewall::manager_entries(&servers[..1], &role);
        assert_eq!(with_role[0].1.len(), 2);
    }

    #[test]
    fn a_link_local_resolver_keeps_dns_on_windows() {
        let mut p = plan();
        p.resolvers.insert("fe80::53".parse().unwrap());
        let rules = windows(&p, 1);
        let local: Vec<&WinRule> = rules
            .iter()
            .filter(|r| r.dir == "out" && r.protocol == "tcp" && r.remote_ip.iter().any(|ip| ip.starts_with("fe80::-")))
            .collect();
        assert_eq!(local.len(), 1, "{local:?}");
        for r in local {
            // The resolver is out of the link-local block, the rest stays in
            assert_eq!(r.remote_ip[0], "fe80::-fe80::52", "{}", r.text());
            assert!(r.remote_ip[1].starts_with("fe80::54-febf:"), "{}", r.text());
        }
        // Its own rules keep port 53 open and block the others
        assert!(rules.iter().any(|r| r.protocol == "udp"
            && r.remote_ip.contains(&"fe80::53".to_owned())
            && r.remote_port == vec!["1-52".to_owned(), "54-65535".to_owned()]));
    }

    #[test]
    fn a_windows_rule_goes_in_through_com_as_written() {
        let rules = windows(&plan(), 3);
        let dhcp = rules.iter().find(|r| r.dir == "in" && r.local_port == vec!["68".to_owned()]).unwrap();
        assert_eq!(
            dhcp.powershell(),
            format!(
                "$r = New-Object -ComObject HNetCfg.FWRule; $r.Name = '{}'; $r.Grouping = 'NeoDesk isolation'; \
                 $r.Direction = 1; $r.Action = 0; $r.Protocol = 17; $r.RemotePorts = '1-66,68-65535'; $r.LocalPorts = '68'; \
                 $r.Profiles = 2147483647; $r.Enabled = $true; $fw.Rules.Add($r)",
                dhcp.name
            )
        );
        let icmp = rules.iter().find(|r| r.protocol == "icmpv4" && r.dir == "in").unwrap();
        assert!(icmp.powershell().contains("$r.Protocol = 1; $r.IcmpTypesAndCodes = '0:*,1:*,2:*,4:*,5:*,"), "{}", icmp.powershell());
        let gre = rules.iter().find(|r| r.protocol == "47" && r.dir == "out").unwrap();
        assert!(gre.powershell().contains("$r.Direction = 2; $r.Action = 0; $r.Protocol = 47; $r.RemoteAddresses = '0.0.0.0-126.255.255.255,128.0.0.0-255.255.255.255,::,::2-ffff:"), "{}", gre.powershell());
        let tcp = rules.iter().find(|r| r.protocol == "tcp" && r.remote_ip == vec!["192.0.2.10".to_owned()]).unwrap();
        assert!(tcp.powershell().contains("$r.Direction = 2; $r.Action = 0; $r.Protocol = 6; $r.RemoteAddresses = '192.0.2.10'; $r.RemotePorts = '1-442,444-21115,21117-65535';"));
    }

    #[test]
    fn subtract_takes_single_addresses_out_of_ranges() {
        assert_eq!(subtract(&[(0, 9)], &[(3, 3), (9, 9)]), vec![(0, 2), (4, 8)]);
        assert_eq!(subtract(&[(0, 9)], &[(0, 0)]), vec![(1, 9)]);
        assert_eq!(subtract(&[(0, 9)], &[(20, 20)]), vec![(0, 9)]);
        assert_eq!(subtract(&[(5, u128::MAX)], &[(u128::MAX, u128::MAX)]), vec![(5, u128::MAX - 1)]);
    }

    #[test]
    fn complement_covers_the_rest_and_nothing_taken() {
        assert_eq!(complement(&[(0, 9)], 9), vec![]);
        assert_eq!(complement(&[], 9), vec![(0, 9)]);
        assert_eq!(complement(&[(3, 4), (2, 3), (9, 9)], 9), vec![(0, 1), (5, 8)]);
        assert_eq!(complement(&[(0, 0)], u128::MAX), vec![(1, u128::MAX)]);
    }

    #[test]
    fn many_addresses_split_into_rules_the_firewall_takes() {
        let mut p = Plan::default();
        for i in 0..500u32 {
            p.targets.insert(Target {
                addr: IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i * 2)),
                port: 443,
                tcp: true,
            });
        }
        let rules = windows(&p, 1);
        assert!(rules.iter().all(|r| r.remote_ip.len() <= WIN_CHUNK));
        let out_any: usize = rules
            .iter()
            .filter(|r| r.protocol == "any")
            .map(|r| r.remote_ip.len())
            .sum();
        assert!(out_any > 500);
    }
}
