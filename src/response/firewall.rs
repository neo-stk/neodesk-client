//! The isolation on the computer: resolves the allow list, reads the
//! system's DNS resolvers and hands the rules of rules.rs to the
//! platform's own tool. Every program runs with fixed arguments and the
//! rules on its standard input; host names and the server's text never
//! reach a command line, only addresses the device resolved and numbers.

use std::collections::BTreeSet;
use std::io::Write;
use std::net::{IpAddr, ToSocketAddrs};
use std::process::{Command, Stdio};

use hbb_common::log;

use super::rules::{self, Plan, Target};
use super::state::{Enforcer, FwError};
use super::wire::{code, AllowList, Port};

/// Runs `program` with `args`, `input` on its standard input. Ok is its
/// standard output; Err a short text with its exit and error output.
fn run(program: &str, args: &[&str], input: Option<&str>) -> Result<String, String> {
    run_with(program, args, input, false)
}

/// [`run`], with the error output after the standard one.
#[cfg(target_os = "macos")]
fn run_all(program: &str, args: &[&str], input: Option<&str>) -> Result<String, String> {
    run_with(program, args, input, true)
}

fn run_with(program: &str, args: &[&str], input: Option<&str>, both: bool) -> Result<String, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|err| format!("{program}: {err}"))?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin
            .write_all(text.as_bytes())
            .map_err(|err| format!("{program}: {err}"))?;
    }
    let out = child.wait_with_output().map_err(|err| format!("{program}: {err}"))?;
    if out.status.success() {
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        if both {
            text.push('\n');
            text.push_str(&String::from_utf8_lossy(&out.stderr));
        }
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!(
            "{program} exited with {}: {}",
            out.status.code().unwrap_or(-1),
            err.trim().chars().take(160).collect::<String>()
        ))
    }
}

#[cfg(target_os = "linux")]
fn find(names: &[&str]) -> Option<String> {
    for dir in ["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
        for name in names {
            let path = format!("{dir}/{name}");
            if std::path::Path::new(&path).exists() {
                return Some(path);
            }
        }
    }
    None
}

/// Whether nftables works on this computer: `nft` lists the tables. Asked
/// again at most every five minutes.
#[cfg(target_os = "linux")]
fn nftables_works() -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, works)) = *last {
        if at.elapsed() < Duration::from_secs(300) {
            return works;
        }
    }
    let works = find(&["nft"]).map_or(false, |nft| run(&nft, &["list", "tables"], None).is_ok());
    *last = Some((Instant::now(), works));
    works
}

/// Isolation on a Linux DESKTOP ships off until the isolation pull request
/// turns it on: the root channel and the lock land first (a), the firewall
/// rules, the package scripts that lift them and the restart behaviour come
/// with (b). NeoDesk Headless, which has isolated as root since 1.6, is not
/// touched. Until then an approved desktop neither lists nor takes isolation.
#[cfg(target_os = "linux")]
pub(crate) const LINUX_ISOLATION: bool = true;

/// Whether Linux isolation is allowed for a process: Headless keeps it, a
/// Desktop waits for [`LINUX_ISOLATION`]. Takes `headless` so a test covers
/// both sides in one build.
#[cfg(target_os = "linux")]
pub(crate) fn isolation_allowed_for(headless: bool) -> bool {
    headless || LINUX_ISOLATION
}

/// Whether this platform and these rights can isolate: the Windows
/// service, and root on Linux with working nftables. iptables isn't used:
/// a rule another product inserts above NeoDesk's jump would pass it.
pub fn available() -> bool {
    crate::fleet::host_is_elevated() && can_isolate_here()
}

/// This platform's isolation tool is present and allowed, without the rights
/// check, so a test can read it as any user. On Linux a Desktop waits for
/// [`LINUX_ISOLATION`]; Headless is unchanged.
pub(crate) fn can_isolate_here() -> bool {
    #[cfg(target_os = "linux")]
    let tool = isolation_allowed_for(crate::headless::ENABLED) && nftables_works();
    #[cfg(windows)]
    let tool = true;
    // Only the background service of a Mac isolates; it owns the state
    #[cfg(target_os = "macos")]
    let tool = super::in_service() && pfctl(&["-s", "info"], None).is_ok();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let tool = false;
    tool
}

/// pfctl's answer, with what it says on its error output: it prints its
/// notes and the token of `-E` there.
#[cfg(target_os = "macos")]
fn pfctl(args: &[&str], input: Option<&str>) -> Result<String, String> {
    run_all("/sbin/pfctl", args, input)
}

/// NeoDesk's reference on pf's enable, kept over a restart of the service:
/// `/var/run` is root's and a restart of the Mac empties it, as it does pf.
#[cfg(target_os = "macos")]
const PF_TOKEN: &str = "/var/run/neodesk-isolation.token";

/// The token `pfctl -E` prints ("Token : 1234567").
#[cfg(any(target_os = "macos", test))]
pub fn pf_token_in(out: &str) -> Option<String> {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("Token : "))
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_owned)
}

/// The folder of the boot script, root's alone. Not `/var/lib/neodesk`: on
/// a host that also runs the NeoDesk server that is the home of the
/// server's account.
#[cfg(target_os = "linux")]
pub const BOOT_DIR: &str = "/var/lib/neodesk-isolation";
/// The rule script the oneshot unit `neodesk-isolation.service` loads at
/// boot, before any interface comes up (packaging/headless): the same text
/// the service applies, written on every apply and removed on every
/// release.
#[cfg(target_os = "linux")]
pub const BOOT_SCRIPT: &str = "/var/lib/neodesk-isolation/isolation.nft";

/// Err when `path` is a link, isn't this process's user's (root's) or can
/// be written by anyone else: what another account could have put there or
/// could change is never written into or loaded.
#[cfg(unix)]
pub fn owned_alone(path: &std::path::Path, dir: bool) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let kind = if dir { meta.file_type().is_dir() } else { meta.file_type().is_file() };
    if !kind {
        return Err(format!("{} is not a {}", path.display(), if dir { "folder" } else { "file" }));
    }
    let me = unsafe { hbb_common::libc::geteuid() };
    if meta.uid() != me {
        return Err(format!("{} belongs to user {}", path.display(), meta.uid()));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(format!("others can write {}", path.display()));
    }
    Ok(())
}

/// Writes the boot script into `dir`, made root-only first; refused when
/// the folder or a script already there isn't root's alone.
#[cfg(unix)]
pub fn write_boot_script(dir: &std::path::Path, script: &str) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(format!("{}: {err}", dir.display())),
    }
    owned_alone(dir, true)?;
    let path = dir.join("isolation.nft");
    if std::fs::symlink_metadata(&path).is_ok() {
        owned_alone(&path, false)?;
    }
    super::write_private(&path, script.as_bytes()).map_err(|err| format!("{}: {err}", path.display()))
}

/// Turns the boot unit `neodesk-isolation.service` on the first time the
/// computer isolates, so a reboot reapplies the rules. It never turns it off:
/// without the boot script the unit does nothing, so leaving it on does no
/// harm, and the packages remove the unit and its link when the product goes.
/// Enables only when it isn't on already, since each enable reloads systemd.
#[cfg(target_os = "linux")]
fn enable_boot_unit() {
    let Some(systemctl) = find(&["systemctl"]) else { return };
    if run(&systemctl, &["is-enabled", "neodesk-isolation"], None).map_or(false, |s| s.trim() == "enabled") {
        return;
    }
    if let Err(err) = run(&systemctl, &["enable", "neodesk-isolation"], None) {
        log::warn!("response: systemctl enable neodesk-isolation: {err}");
    }
}

/// The ports of a role in the server's list; what the device's own
/// configuration of that role gets.
fn role_ports(allow: &AllowList, role: &str, default: &[Port]) -> Vec<Port> {
    let mut ports: BTreeSet<Port> = allow
        .entries
        .iter()
        .filter(|e| e.role == role)
        .flat_map(|e| e.ports.iter().copied())
        .collect();
    if ports.is_empty() {
        ports.extend(default.iter().copied());
    }
    ports.into_iter().collect()
}

/// The host and port of a server address as the settings hold it
/// ("host", "host:port", "[v6]:port", "https://host:port/path").
pub fn host_port(address: &str) -> Option<(String, Option<u16>)> {
    let mut rest = address.trim();
    let mut scheme_port = None;
    for (scheme, port) in [("https://", 443u16), ("http://", 80), ("wss://", 443), ("ws://", 80)] {
        if let Some(r) = rest.strip_prefix(scheme) {
            rest = r;
            scheme_port = Some(port);
        }
    }
    let rest = rest.split('/').next().unwrap_or("");
    if rest.is_empty() {
        return None;
    }
    let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        (host.to_owned(), after.strip_prefix(':').and_then(|p| p.parse().ok()))
    } else if rest.matches(':').count() == 1 {
        let (h, p) = rest.split_once(':')?;
        (h.to_owned(), p.parse().ok())
    } else {
        (rest.to_owned(), None)
    };
    if !super::wire::host_ok(&host) {
        return None;
    }
    Some((host.to_lowercase(), port.or(scheme_port)))
}

/// The device's own servers by role, with the ports to allow (wire format
/// 5.3: "the device adds its own configuration on top").
fn own_entries(allow: &AllowList) -> Vec<(String, Vec<Port>)> {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let wazuh = crate::fleet::wazuh::managed_servers();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let wazuh: Vec<crate::fleet::wazuh::text::Server> = Vec::new();
    own_entries_with(allow, &wazuh)
}

/// own_entries with the managers of the Wazuh agent NeoDesk manages
/// (NeoDesk's record) given.
fn own_entries_with(
    allow: &AllowList,
    wazuh: &[crate::fleet::wazuh::text::Server],
) -> Vec<(String, Vec<Port>)> {
    use hbb_common::config::Config;
    let tcp = |port| Port { port, tcp: true };
    let udp = |port| Port { port, tcp: false };
    let mut out = Vec::new();
    let api = crate::common::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    );
    if let Some((host, port)) = host_port(&api) {
        let mut ports = role_ports(allow, "api", &[]);
        if let Some(port) = port {
            ports.push(tcp(port));
        }
        if ports.is_empty() {
            ports.push(tcp(443));
        }
        out.push((host, ports));
    }
    let id_server = Config::get_option("custom-rendezvous-server");
    if let Some((host, port)) = host_port(&id_server) {
        let p = port.unwrap_or(hbb_common::config::RENDEZVOUS_PORT as u16);
        let mut ports = role_ports(allow, "signal", &[]);
        ports.extend([tcp(p), udp(p), tcp(p.wrapping_sub(1))]);
        out.push((host, ports));
    }
    let relay = Config::get_option("relay-server");
    if let Some((host, port)) = host_port(&relay) {
        let mut ports = role_ports(allow, "relay", &[]);
        ports.push(tcp(port.unwrap_or(hbb_common::config::RELAY_PORT as u16)));
        out.push((host, ports));
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    out.extend(manager_entries(wazuh, &role_ports(allow, "wazuh_manager", &[])));
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let _ = wazuh;
    out
}

/// The managers the Wazuh agent NeoDesk manages connects to, each with the
/// allow list's ports for the role and its own port and protocol (UDP where
/// the agent uses it). The record's addresses passed the job's address
/// check, and host_ok again here.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn manager_entries(
    servers: &[crate::fleet::wazuh::text::Server],
    role: &[Port],
) -> Vec<(String, Vec<Port>)> {
    servers
        .iter()
        .filter(|s| super::wire::host_ok(&s.address))
        .map(|s| {
            let mut ports = role.to_vec();
            ports.push(Port { port: s.port, tcp: !s.udp });
            (s.address.to_lowercase(), ports)
        })
        .collect()
}

fn resolve(host: &str) -> Vec<IpAddr> {
    if let Ok(addr) = host.parse::<IpAddr>() {
        return vec![addr];
    }
    match (host, 0u16).to_socket_addrs() {
        Ok(addrs) => {
            let mut out: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
            out.sort();
            out.dedup();
            out
        }
        Err(_) => Vec::new(),
    }
}

/// The `nameserver` lines of a resolv.conf.
pub fn resolv_conf_servers(text: &str) -> Vec<IpAddr> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("nameserver"))
                .then(|| words.next())
                .flatten()
                .and_then(|addr| addr.split('%').next())
                .and_then(|addr| addr.parse().ok())
        })
        .collect()
}

/// The addresses in a Windows registry value of name servers ("a b" or
/// "a,b").
pub fn registry_servers(text: &str) -> Vec<IpAddr> {
    text.split(|c: char| c == ',' || c == ' ' || c == '\0')
        .filter_map(|addr| addr.trim().parse().ok())
        .collect()
}

/// The DNS resolvers the system is configured with now.
pub fn system_resolvers() -> BTreeSet<IpAddr> {
    let mut out = BTreeSet::new();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // systemd-resolved's own file names the upstream servers behind
        // its stub on 127.0.0.53
        for path in ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf", "/run/NetworkManager/resolv.conf"] {
            if let Ok(text) = std::fs::read_to_string(path) {
                out.extend(resolv_conf_servers(&text));
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(text) = run("/usr/sbin/scutil", &["--dns"], None) {
        for line in text.lines() {
            if let Some((key, value)) = line.split_once(':') {
                if key.trim().starts_with("nameserver[") {
                    if let Ok(addr) = value.trim().parse() {
                        out.insert(addr);
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        for base in [
            r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces",
            r"SYSTEM\CurrentControlSet\Services\Tcpip6\Parameters\Interfaces",
        ] {
            let Ok(interfaces) = hklm.open_subkey(base) else { continue };
            for name in interfaces.enum_keys().flatten() {
                let Ok(key) = interfaces.open_subkey(&name) else { continue };
                for value in ["NameServer", "DhcpNameServer"] {
                    if let Ok(text) = key.get_value::<String, _>(value) {
                        out.extend(registry_servers(&text));
                    }
                }
            }
        }
    }
    out.retain(|addr| !addr.is_unspecified());
    out
}

/// The firewall of this computer.
#[derive(Default)]
pub struct System {
    /// The boot script that couldn't be written; tried again at every
    /// check while the rules are in force.
    #[cfg(target_os = "linux")]
    boot_pending: Option<String>,
    /// When the rules enforced in the active policy were last counted.
    #[cfg(windows)]
    counted: Option<std::time::Instant>,
}

/// How often Windows' active policy is counted again (one PowerShell
/// process); the profiles and the service are read at every check.
#[cfg(windows)]
const WIN_RECOUNT: std::time::Duration = std::time::Duration::from_secs(120);

impl Enforcer for System {
    fn plan(&mut self, allow: &AllowList, keep: &BTreeSet<Target>, resolve_names: bool) -> Result<Plan, FwError> {
        if !available() {
            return Err((
                if crate::fleet::host_is_elevated() { code::FIREWALL_UNAVAILABLE } else { code::NOT_ELEVATED },
                "This device can't isolate itself.".to_owned(),
            ));
        }
        let mut targets = keep.clone();
        let mut entries: Vec<(String, Vec<Port>, bool)> = allow
            .entries
            .iter()
            .map(|e| (e.host.clone(), e.ports.clone(), matches!(e.role.as_str(), "api" | "signal")))
            .collect();
        for (host, ports) in own_entries(allow) {
            entries.push((host, ports, false));
        }
        for (host, ports, required) in entries {
            let is_literal = host.parse::<IpAddr>().is_ok();
            if !resolve_names && !is_literal {
                continue;
            }
            let addrs = resolve(&host);
            if addrs.is_empty() && required {
                return Err((code::SERVER_UNRESOLVED, "The NeoDesk server's name did not resolve.".to_owned()));
            }
            for addr in addrs {
                for p in &ports {
                    targets.insert(Target { addr, port: p.port, tcp: p.tcp });
                }
            }
        }
        // Unicast DHCP renewal goes to the DHCP server's address
        #[cfg(windows)]
        for addr in windows_dhcp_servers() {
            targets.insert(Target { addr, port: 67, tcp: false });
        }
        Ok(Plan { targets, resolvers: system_resolvers() })
    }

    fn isolate(&mut self, plan: &Plan) -> Result<(), FwError> {
        // On Err the platform code left the rules in force before as they
        // were (nftables' one transaction; on Windows the new set is
        // removed alone)
        let result = self.isolate_platform(plan);
        if let Err((c, message)) = &result {
            log::error!("response: isolation not applied ({c}): {message}");
        }
        result
    }

    fn check(&mut self, plan: &Plan) -> Result<(), FwError> {
        self.check_platform(plan)
    }

    fn release(&mut self) -> Result<(), String> {
        self.release_platform()
    }

    fn rules_present(&mut self) -> Option<bool> {
        // None when the firewall can't be listed at all: that must not be
        // taken for "no rules", or a start that can't list yet would drop an
        // isolation it should keep.
        #[cfg(target_os = "linux")]
        {
            // `list tables` tells a working firewall with no NeoDesk table
            // (Some(false)) from one that can't be listed (None); `nft` not
            // installed means no rules can be there.
            let Some(nft) = find(&["nft"]) else {
                return Some(false);
            };
            match run(&nft, &["list", "tables"], None) {
                Ok(out) => Some(out.lines().any(|line| {
                    line.split_whitespace().collect::<Vec<_>>()
                        == ["table", "inet", rules::NFT_TABLE]
                })),
                Err(_) => None,
            }
        }
        #[cfg(windows)]
        {
            windows_rule_names().ok().map(|names| !names.is_empty())
        }
        #[cfg(target_os = "macos")]
        {
            pf_rules().ok().map(|rules| !rules.is_empty())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            Some(false)
        }
    }
}

impl System {
    #[cfg(target_os = "linux")]
    fn isolate_platform(&mut self, plan: &Plan) -> Result<(), FwError> {
        let failed = |err: String| (code::FAILED, err);
        let Some(nft) = find(&["nft"]) else {
            return Err((code::FIREWALL_UNAVAILABLE, "nftables is not installed.".to_owned()));
        };
        let script = rules::nftables(plan);
        // One transaction: the new table replaces the old one, or nothing
        // changes
        run(&nft, &["-f", "-"], Some(&script)).map_err(failed)?;
        // The same rules at the next boot, before the network. A failed
        // write leaves the live table in force and is tried again at the
        // next check; only a failed load is a failed apply
        self.boot_pending = Some(script);
        self.write_pending_boot_script();
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn write_pending_boot_script(&mut self) {
        let Some(script) = self.boot_pending.as_deref() else { return };
        match write_boot_script(std::path::Path::new(BOOT_DIR), script) {
            Ok(()) => {
                self.boot_pending = None;
                // The root process that owns the isolation turns the boot unit
                // on, so a reboot reapplies it. This covers the AUR build,
                // which enables no services, and a managed desktop updated from
                // a version without the unit; the packages turn it off again.
                enable_boot_unit();
            }
            Err(err) => log::error!("response: the isolation for the next boot was not saved: {err}"),
        }
    }

    #[cfg(target_os = "linux")]
    fn check_platform(&mut self, _plan: &Plan) -> Result<(), FwError> {
        let nft = find(&["nft"]).ok_or_else(|| (code::FIREWALL_UNAVAILABLE, "nftables is not installed.".to_owned()))?;
        let listing = run(&nft, &["list", "table", "inet", rules::NFT_TABLE], None)
            .map_err(|err| (code::FAILED, format!("NeoDesk's table is gone: {err}")))?;
        if listing.matches("policy drop").count() < 3 {
            return Err((code::FAILED, "NeoDesk's table lost its chains.".to_owned()));
        }
        self.write_pending_boot_script();
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn release_platform(&mut self) -> Result<(), String> {
        self.boot_pending = None;
        // The boot script goes first: a reboot must not isolate again
        match std::fs::remove_file(BOOT_SCRIPT) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("{BOOT_SCRIPT}: {err}")),
        }
        if let Some(nft) = find(&["nft"]) {
            run(&nft, &["-f", "-"], Some(&rules::nftables_removal()))?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn isolate_platform(&mut self, plan: &Plan) -> Result<(), FwError> {
        let failed = |err: String| (code::FAILED, err);
        pf_main_rules()?;
        let first = !pf_rules().map_or(false, |rules| !rules.is_empty());
        // One transaction: the new rules replace the old ones, or nothing
        // changes
        pfctl(&["-a", rules::PF_ANCHOR, "-f", "-"], Some(&rules::pf(plan))).map_err(failed)?;
        if std::fs::symlink_metadata(PF_TOKEN).is_err() {
            // pf with a reference of NeoDesk's own: the rules of the
            // system and of other programs stay as they are
            let out = pfctl(&["-E"], None).map_err(|err| self.pf_undo(first, err))?;
            let token = pf_token_in(&out)
                .ok_or_else(|| self.pf_undo(first, "pfctl named no token for its enable.".to_owned()))?;
            super::write_private(std::path::Path::new(PF_TOKEN), token.as_bytes())
                .map_err(|err| self.pf_undo(first, format!("{PF_TOKEN}: {err}")))?;
        }
        // A connection pf followed before goes on past the rules, also after a
        // time in which other rules came first. The allowed ones come back
        pfctl(&["-F", "states"], None).map_err(|err| self.pf_undo(first, err))?;
        self.check_platform(plan).map_err(|(c, err)| (c, self.pf_undo(first, err).1))
    }

    /// A first isolation that failed goes again whole.
    #[cfg(target_os = "macos")]
    fn pf_undo(&mut self, first: bool, err: String) -> FwError {
        if first {
            if let Err(left) = self.release_platform() {
                log::error!("response: the failed isolation was not removed: {left}");
            }
        }
        (code::FAILED, err)
    }

    #[cfg(target_os = "macos")]
    fn check_platform(&mut self, plan: &Plan) -> Result<(), FwError> {
        let failed = |err: String| (code::FAILED, err);
        let info = pfctl(&["-s", "info"], None).map_err(failed)?;
        if !info.lines().any(|l| l.trim_start().starts_with("Status: Enabled")) {
            // Another program switched pf off for all: a new reference
            let _ = std::fs::remove_file(PF_TOKEN);
            return Err((code::FAILED, "The packet filter is switched off.".to_owned()));
        }
        pf_main_rules()?;
        let there = pf_rules().map_err(failed)?;
        rules::pf_has(plan, &there).map_err(|why| (code::FAILED, why))?;
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn check_platform(&mut self, _plan: &Plan) -> Result<(), FwError> {
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn release_platform(&mut self) -> Result<(), String> {
        pfctl(&["-a", rules::PF_ANCHOR, "-F", "rules"], None)?;
        if let Ok(token) = std::fs::read_to_string(PF_TOKEN) {
            // pf goes off again when nobody else holds a reference. One that
            // is gone already (pf switched off by hand) holds nothing up
            if let Err(err) = pfctl(&["-X", token.trim()], None) {
                log::warn!("response: pf's enable reference stays: {err}");
            }
            std::fs::remove_file(PF_TOKEN).map_err(|err| format!("{PF_TOKEN}: {err}"))?;
        }
        match pf_rules() {
            Ok(left) if left.is_empty() => Ok(()),
            Ok(left) => Err(format!("{} rules are still in the packet filter.", left.len())),
            Err(err) => Err(err),
        }
    }

    #[cfg(windows)]
    fn isolate_platform(&mut self, plan: &Plan) -> Result<(), FwError> {
        windows_firewall_on()?;
        let generation = chrono::Utc::now().timestamp_millis() as u64;
        let set = rules::windows(plan, generation);
        let prefix = format!("{}{generation}-", rules::WIN_PREFIX);
        // One PowerShell process reads the active policy's profiles (Group
        // Policy and MDM alike), adds the set through the firewall's COM
        // interface unless a profile is off or keeps local rules out, and
        // counts how many of the set are enabled in the active policy
        // store, the rules Windows enforces. Each line runs alone, so the
        // adds wait on $ok
        let mut script = String::from(WIN_PROFILES_CHECK);
        script.push_str("$fw = New-Object -ComObject HNetCfg.FwPolicy2\n");
        for rule in &set {
            script.push_str("if ($ok) { ");
            script.push_str(&rule.powershell());
            script.push_str(" }\n");
        }
        script.push_str(&format!("if ($ok) {{ {} }}\n", win_count(&prefix)));
        let started = std::time::Instant::now();
        let out = windows_powershell(&script);
        let out = match out {
            Ok(out) => out,
            Err(err) => return Err(self.windows_undo(&prefix, code::FAILED, err)),
        };
        if let Some(profiles) = profiles_off(&out) {
            return Err((code::FIREWALL_UNAVAILABLE, profiles));
        }
        log::info!("response: {} isolation rules added in {} ms", set.len(), started.elapsed().as_millis());
        let active = match out.lines().last().and_then(|l| l.trim().parse::<usize>().ok()) {
            Some(active) => active,
            None => return Err(self.windows_undo(&prefix, code::FAILED, format!("unexpected count: {}", out.trim()))),
        };
        if active < set.len() {
            let message = format!("Only {active} of {} rules are in force in the active firewall policy.", set.len());
            return Err(self.windows_undo(&prefix, code::FIREWALL_UNAVAILABLE, message));
        }
        // The new set is in force: the older sets go. Until then both are,
        // and two sets of block rules let through only what both allow
        windows_remove(Some(&prefix), None).map_err(|err| (code::FAILED, err))?;
        self.counted = Some(std::time::Instant::now());
        Ok(())
    }

    /// A new set that failed goes alone; the set in force before stays.
    #[cfg(windows)]
    fn windows_undo(&mut self, prefix: &str, c: &'static str, message: String) -> FwError {
        if let Err(err) = windows_remove(None, Some(prefix)) {
            log::error!("response: the failed rule set was not removed: {err}");
        }
        (c, message)
    }

    #[cfg(windows)]
    fn check_platform(&mut self, plan: &Plan) -> Result<(), FwError> {
        windows_firewall_on()?;
        if self.counted.map_or(false, |at| at.elapsed() < WIN_RECOUNT) {
            return Ok(());
        }
        let expected = rules::windows(plan, 0).len();
        let script = format!("{WIN_PROFILES_CHECK}if ($ok) {{ {} }}\n", win_count(rules::WIN_PREFIX));
        let out = windows_powershell(&script).map_err(|err| (code::FAILED, err))?;
        if let Some(profiles) = profiles_off(&out) {
            return Err((code::FIREWALL_UNAVAILABLE, profiles));
        }
        let active: usize = out
            .lines()
            .last()
            .and_then(|l| l.trim().parse().ok())
            .ok_or_else(|| (code::FAILED, format!("unexpected count: {}", out.trim())))?;
        if active < expected {
            return Err((
                code::FIREWALL_UNAVAILABLE,
                format!("Only {active} of {expected} rules are in force in the active firewall policy."),
            ));
        }
        self.counted = Some(std::time::Instant::now());
        Ok(())
    }

    #[cfg(windows)]
    fn release_platform(&mut self) -> Result<(), String> {
        self.counted = None;
        windows_remove(None, None)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn isolate_platform(&mut self, _plan: &Plan) -> Result<(), FwError> {
        Err((code::UNSUPPORTED_OS, "This platform can't isolate.".to_owned()))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn release_platform(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// The rules in NeoDesk's anchor, as pf lists them.
#[cfg(target_os = "macos")]
fn pf_rules() -> Result<Vec<String>, String> {
    let out = run("/sbin/pfctl", &["-a", rules::PF_ANCHOR, "-s", "rules"], None)?;
    Ok(out.lines().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()).collect())
}

/// Err when pf's main rules don't bring traffic to NeoDesk's anchor first.
/// Empty main rules (nothing loaded them since the start) are loaded from
/// the system's own file.
#[cfg(target_os = "macos")]
fn pf_main_rules() -> Result<(), FwError> {
    let main = || run("/sbin/pfctl", &["-s", "rules"], None).map_err(|err| (code::FAILED, err));
    let mut text = main()?;
    if text.trim().is_empty() {
        pfctl(&["-f", "/etc/pf.conf"], None).map_err(|err| (code::FAILED, err))?;
        text = main()?;
    }
    rules::pf_reaches_anchor(&text).map_err(|why| (code::FIREWALL_UNAVAILABLE, why.to_owned()))
}

/// The names of NeoDesk's isolation rules in a listing of rule names.
pub fn rule_names_in(listing: &str) -> BTreeSet<String> {
    listing
        .split_whitespace()
        .filter(|word| word.starts_with(rules::WIN_PREFIX))
        .map(str::to_owned)
        .collect()
}

/// Runs a PowerShell script given on standard input.
#[cfg(windows)]
fn windows_powershell(script: &str) -> Result<String, String> {
    run("powershell", &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", "-"], Some(script))
}

/// The names of NeoDesk's rules; Err when the listing fails, which is
/// never taken for "none".
#[cfg(windows)]
fn windows_rule_names() -> Result<BTreeSet<String>, String> {
    let script = format!(
        "$ErrorActionPreference = 'Stop'\n$fw = New-Object -ComObject HNetCfg.FwPolicy2\n$fw.Rules | Where-Object {{ $_.Name -like '{}*' }} | ForEach-Object {{ $_.Name }}\n",
        rules::WIN_PREFIX
    );
    windows_powershell(&script).map(|listing| rule_names_in(&listing))
}

/// Removes NeoDesk's rules and checks they are gone: all of them, all but
/// those whose names start with `keep`, or only those that start with
/// `only`. Only names of NeoDesk's own are touched.
#[cfg(windows)]
fn windows_remove(keep: Option<&str>, only: Option<&str>) -> Result<(), String> {
    let keep = keep.unwrap_or("-");
    let only = only.unwrap_or(rules::WIN_PREFIX);
    // All are NeoDesk's name and a number
    debug_assert!(keep.bytes().chain(only.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let script = format!(
        "$ErrorActionPreference = 'Stop'\n$fw = New-Object -ComObject HNetCfg.FwPolicy2\n\
         $ours = {{ @($fw.Rules | Where-Object {{ $_.Name -like '{p}*' -and $_.Name -like '{only}*' -and $_.Name -notlike '{keep}*' }} | ForEach-Object {{ $_.Name }}) }}\n\
         foreach ($n in (& $ours)) {{ $fw.Rules.Remove($n) }}\n\
         (& $ours).Count\n",
        p = rules::WIN_PREFIX
    );
    let out = windows_powershell(&script)?;
    match out.lines().last().map(str::trim) {
        Some("0") => Ok(()),
        other => Err(format!("rules of NeoDesk's are still there: {}", other.unwrap_or(""))),
    }
}

/// The head of a PowerShell script that reads every profile of the active
/// policy store, where Group Policy, MDM (the Firewall CSP) and the local
/// settings meet: a profile that is off or keeps local rules out of force
/// prints `PROFILES-OFF <names>` and leaves `$ok` false. `$ok` is set on
/// the line that reads the profiles: when the read fails it stays false
/// and nothing is added.
#[cfg(windows)]
const WIN_PROFILES_CHECK: &str = "$ErrorActionPreference = 'Stop'\n\
$ok = $false\n\
$off = @(Get-NetFirewallProfile -PolicyStore ActiveStore | Where-Object { \"$($_.Enabled)\" -eq 'False' -or \"$($_.AllowLocalFirewallRules)\" -eq 'False' } | ForEach-Object { $_.Name }); $ok = ($off.Count -eq 0); if (-not $ok) { 'PROFILES-OFF ' + ($off -join ',') }\n";

/// PowerShell that prints how many enabled block rules of NeoDesk's whose
/// names start with `prefix` the active policy store holds. A rule added
/// through COM carries its name as the DisplayName there; its Name is an
/// ID of the store's.
#[cfg(windows)]
fn win_count(prefix: &str) -> String {
    format!(
        "@(Get-NetFirewallRule -PolicyStore ActiveStore | Where-Object {{ $_.DisplayName -like '{prefix}*' -and \"$($_.Enabled)\" -eq 'True' -and \"$($_.Action)\" -eq 'Block' }}).Count"
    )
}

/// The reason in a script's output when a profile of the active policy is
/// off or keeps local rules out of force.
#[cfg(any(windows, test))]
pub fn profiles_off(out: &str) -> Option<String> {
    out.lines().find_map(|l| l.trim().strip_prefix("PROFILES-OFF ")).map(|names| {
        format!("Windows Firewall is off or keeps local rules out of force for the profiles {names} (policy or MDM).")
    })
}

/// The DHCP servers the interfaces got their leases from, for the unicast
/// renewal.
#[cfg(windows)]
fn windows_dhcp_servers() -> Vec<IpAddr> {
    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let mut out = Vec::new();
    if let Ok(interfaces) = hklm.open_subkey(r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces") {
        for name in interfaces.enum_keys().flatten() {
            let Ok(key) = interfaces.open_subkey(&name) else { continue };
            if key.get_value::<u32, _>("EnableDHCP").ok() != Some(1) {
                continue;
            }
            if let Ok(text) = key.get_value::<String, _>("DhcpServer") {
                out.extend(dhcp_server_in(&text));
            }
        }
    }
    out
}

/// The DHCP server's address as the registry holds it; none for the
/// broadcast address Windows writes before a lease.
#[cfg(any(windows, test))]
pub fn dhcp_server_in(text: &str) -> Option<IpAddr> {
    let addr: std::net::Ipv4Addr = text.trim().trim_end_matches('\0').parse().ok()?;
    (!addr.is_broadcast() && !addr.is_unspecified() && !addr.is_loopback()).then_some(IpAddr::V4(addr))
}

/// Whether Windows Firewall filters on every network profile: its service
/// runs and no profile is switched off, by the policy or locally. When
/// another product took over the firewall, Windows turns the profiles off
/// and the device refuses to isolate (`firewall_unavailable`).
#[cfg(windows)]
fn windows_firewall_on() -> Result<(), FwError> {
    use windows_service::{
        service::{ServiceAccess, ServiceState},
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    let running = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service("MpsSvc", ServiceAccess::QUERY_STATUS))
        .and_then(|service| service.query_status())
        .map_or(false, |status| status.current_state == ServiceState::Running);
    if !running {
        return Err((code::FIREWALL_UNAVAILABLE, "The Windows Firewall service doesn't run.".to_owned()));
    }
    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let read = |path: &str| -> Option<u32> { hklm.open_subkey(path).ok()?.get_value("EnableFirewall").ok() };
    [
        ("DomainProfile", "DomainProfile"),
        ("StandardProfile", "PrivateProfile"),
        ("PublicProfile", "PublicProfile"),
    ]
    .iter()
    .all(|(local, policy)| {
        let policy = read(&format!(r"SOFTWARE\Policies\Microsoft\WindowsFirewall\{policy}"));
        let local = read(&format!(
            r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy\{local}"
        ));
        policy.or(local).unwrap_or(1) == 1
    })
    .then_some(())
    .ok_or_else(|| (code::FIREWALL_UNAVAILABLE, "Windows Firewall is off for a network profile.".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The isolation plan's own entries carry the managers NeoDesk's record
    /// names for the Wazuh agent: an adopted agent's UDP manager, and both
    /// of two.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_plan_keeps_the_recorded_wazuh_managers() {
        use crate::fleet::wazuh::text::Server;
        let allow = AllowList { version: "1".to_owned(), entries: Vec::new() };
        let find = |entries: &[(String, Vec<Port>)], host: &str| {
            entries.iter().find(|(h, _)| h == host).map(|(_, p)| p.clone())
        };
        let udp = [Server { address: "192.0.2.30".to_owned(), port: 1514, udp: true }];
        let entries = own_entries_with(&allow, &udp);
        assert_eq!(find(&entries, "192.0.2.30"), Some(vec![Port { port: 1514, tcp: false }]), "{entries:?}");
        let two = [
            Server { address: "192.0.2.31".to_owned(), port: 1514, udp: false },
            Server { address: "wazuh-2.example.com".to_owned(), port: 1515, udp: true },
        ];
        let entries = own_entries_with(&allow, &two);
        assert_eq!(find(&entries, "192.0.2.31"), Some(vec![Port { port: 1514, tcp: true }]));
        assert_eq!(find(&entries, "wazuh-2.example.com"), Some(vec![Port { port: 1515, tcp: false }]));
        assert_eq!(find(&own_entries_with(&allow, &[]), "192.0.2.31"), None);
    }

    /// With part (b)'s switch on, a Linux Desktop isolates like NeoDesk
    /// Headless, which has isolated since 1.6.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_desktop_isolates_with_the_switch_on() {
        assert!(LINUX_ISOLATION, "a Desktop isolates from part (b) on");
        assert!(isolation_allowed_for(true), "Headless isolation is unchanged");
        assert!(isolation_allowed_for(false), "a Desktop isolates too now");
    }

    #[cfg(unix)]
    #[test]
    fn the_boot_script_goes_only_into_a_folder_of_roots_alone() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("nd-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // Made new: the folder is this user's alone, the script 0600
        let dir = base.join("isolation");
        write_boot_script(&dir, "table inet x {}\n").unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let script = dir.join("isolation.nft");
        assert_eq!(std::fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(owned_alone(&script, false).is_ok());
        // A folder others can write: refused, the script there untouched
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(write_boot_script(&dir, "table inet y {}\n").unwrap_err().contains("others can write"));
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "table inet x {}\n");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // A script others can write
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(write_boot_script(&dir, "table inet y {}\n").is_err());
        std::fs::remove_file(&script).unwrap();
        // The folder is a link to another folder
        let real = base.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = base.join("linked");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(write_boot_script(&link, "table inet y {}\n").unwrap_err().contains("not a folder"));
        assert!(std::fs::read_dir(&real).unwrap().next().is_none());
        // The script is a link to a file of someone else's
        let victim = base.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &script).unwrap();
        assert!(write_boot_script(&dir, "table inet y {}\n").unwrap_err().contains("not a file"));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_profile_off_in_the_active_policy_is_named() {
        assert_eq!(profiles_off("12\r\n"), None);
        let reason = profiles_off("PROFILES-OFF Domain,Public\r\n").unwrap();
        assert!(reason.contains("Domain,Public"), "{reason}");
    }

    #[test]
    fn the_dhcp_server_comes_from_the_registry_text() {
        assert_eq!(dhcp_server_in("192.0.2.67"), Some("192.0.2.67".parse().unwrap()));
        // Windows writes the broadcast address before a lease
        assert_eq!(dhcp_server_in("255.255.255.255"), None);
        assert_eq!(dhcp_server_in(""), None);
        assert_eq!(dhcp_server_in("0.0.0.0"), None);
    }

    #[test]
    fn server_addresses_give_host_and_port() {
        assert_eq!(host_port("desk.example.com"), Some(("desk.example.com".into(), None)));
        assert_eq!(host_port("Desk.Example.com:21116"), Some(("desk.example.com".into(), Some(21116))));
        assert_eq!(host_port("https://desk.example.com/api"), Some(("desk.example.com".into(), Some(443))));
        assert_eq!(host_port("http://192.0.2.1:21114"), Some(("192.0.2.1".into(), Some(21114))));
        assert_eq!(host_port("[2001:db8::1]:21116"), Some(("2001:db8::1".into(), Some(21116))));
        assert_eq!(host_port(""), None);
        assert_eq!(host_port("bad host;rm"), None);
    }

    #[test]
    fn resolvers_come_from_resolv_conf_and_the_registry() {
        let text = "# comment\nnameserver 127.0.0.53\nnameserver fe80::1%eth0\nsearch example.com\nnameserver bogus\n";
        assert_eq!(
            resolv_conf_servers(text),
            vec!["127.0.0.53".parse::<IpAddr>().unwrap(), "fe80::1".parse().unwrap()]
        );
        assert_eq!(
            registry_servers("192.0.2.53 192.0.2.54,2001:db8::53"),
            vec![
                "192.0.2.53".parse::<IpAddr>().unwrap(),
                "192.0.2.54".parse().unwrap(),
                "2001:db8::53".parse().unwrap()
            ]
        );
    }

    #[test]
    fn the_removal_finds_only_neodesks_rules_in_a_listing() {
        let listing = "\
Regelname:                            NeoDesk-isolation-17-1
Richtung:                             Out
Rule Name:                            NeoDesk-isolation-17-12
Rule Name:                            Remote Desktop - User Mode (TCP-In)
Rule Name:                            NeoDesk-isolationist
Rule Name:                            NeoDesk
";
        let names: Vec<String> = rule_names_in(listing).into_iter().collect();
        assert_eq!(names, vec!["NeoDesk-isolation-17-1", "NeoDesk-isolation-17-12"]);
    }
}
