//! The DNS servers this computer had before a dns resource, on Windows and
//! macOS. Those somebody fixed for an adapter are saved before the first
//! change and put back when the resource is gone. On Linux ours are in files
//! of their own (resources.rs).

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

/// One place that holds fixed DNS servers: an adapter's IPv4 or IPv6 part on
/// Windows, a network service on a Mac.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    /// Stays the same when the adapter or the service gets another name
    pub id: String,
    /// None where the servers come from DHCP
    pub servers: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Before {
    /// Legacy server pool from 1.8.0 and earlier, kept read-only for upgrades
    /// so adapters not rewritten yet can still be restored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ours: Vec<IpAddr>,
    /// The last complete list and a write that may have been interrupted,
    /// each keyed by adapter and address family.
    #[serde(default)]
    written: Vec<Slot>,
    #[serde(default)]
    pending: Vec<Slot>,
    slots: Vec<Slot>,
}

pub trait Adapters {
    /// What is fixed now, and whether the adapter is in use
    fn read(&mut self) -> Result<Vec<(Slot, bool)>, String>;
    /// Fixes these servers, or none. One that fails doesn't stop the others.
    /// Without any, what an earlier call left half done still takes effect.
    fn write(&mut self, slots: &[Slot]) -> Result<(), String>;
    /// Whether the adapter gets its address, and so its servers, from DHCP
    fn has_dhcp(&mut self, id: &str) -> bool;
    /// Whether the disk has it
    fn save(&mut self, before: &Before) -> bool;
}

/// An IPv6 address may name its link, as in "fe80::1%en0"
fn is_server(text: &str) -> bool {
    let (address, link) = text.split_once('%').unwrap_or((text, "0"));
    address.parse::<IpAddr>().is_ok()
        && !link.is_empty()
        && link.chars().all(|c| c.is_ascii_alphanumeric())
}

impl Before {
    fn slot(&self, id: &str) -> Option<Slot> {
        let mut slot = self.slots.iter().find(|slot| slot.id == id)?.clone();
        slot.servers.retain(|server| is_server(server));
        Some(slot)
    }

    fn has_record(&self, id: &str) -> bool {
        self.written
            .iter()
            .chain(&self.pending)
            .any(|saved| saved.id == id)
    }

    fn matches(&self, slot: &Slot, copied: bool) -> bool {
        if slot.servers.is_empty() {
            return false;
        }
        let exact = self.written.iter().chain(&self.pending).any(|saved| {
            (copied || saved.id == slot.id)
                && saved.servers.len() == slot.servers.len()
                && saved.servers.iter().zip(&slot.servers).all(|(a, b)| {
                    a.parse::<IpAddr>()
                        .is_ok_and(|ip| b.parse::<IpAddr>().ok() == Some(ip))
                })
        });
        if exact {
            return true;
        }
        // Snapshots saved by 1.8.0 and earlier only kept a flat server set.
        // Fall back to it only for adapters without a per-adapter record yet.
        !self.ours.is_empty()
            && (copied
                || (!self.has_record(&slot.id)
                    && self.slots.iter().any(|saved| saved.id == slot.id)))
            && slot
                .servers
                .iter()
                .all(|server| server.parse().map_or(false, |ip| self.ours.contains(&ip)))
    }

    fn is_ours(&self, slot: &Slot) -> bool {
        self.matches(slot, false)
    }
}

/// The part of `servers` that belongs into the slot
fn part(id: &str, servers: &[IpAddr]) -> Vec<String> {
    servers
        .iter()
        .filter(|server| {
            !(id.starts_with("Tcpip\\") && server.is_ipv6()
                || id.starts_with("Tcpip6\\") && server.is_ipv4())
        })
        .map(|server| server.to_string())
        .collect()
}

/// Sets `servers` on the adapters in use. What an adapter had goes into
/// `before` and to the disk first.
pub fn set(
    adapters: &mut dyn Adapters,
    before: &mut Option<Before>,
    servers: &[IpAddr],
) -> Result<(), String> {
    let mut used = adapters.read()?;
    used.retain(|(_, used)| *used);
    if used.is_empty() {
        return Err("No network adapter is up.".to_owned());
    }
    let mut next = before.clone().unwrap_or_default();
    for (slot, _) in &used {
        if next.slot(&slot.id).is_some() {
            continue;
        }
        if let Some(server) = slot.servers.iter().find(|server| !is_server(server)) {
            return Err(format!("\"{server}\" is set as a DNS server and can't be put back later."));
        }
        let mut slot = slot.clone();
        // New since, with ours: a copy of another adapter. Without DHCP it
        // would have no servers later, so there they stay.
        if next.matches(&slot, true) && adapters.has_dhcp(&slot.id) {
            slot.servers.clear();
        }
        next.slots.push(slot);
    }
    let mut slots = Vec::new();
    for (slot, _) in used {
        let ours = next.is_ours(&slot);
        // An earlier attempt may have changed only some adapters. Keep
        // the list we found here until this write succeeds.
        next.written.retain(|s| s.id != slot.id);
        next.pending.retain(|s| s.id != slot.id);
        if ours {
            next.written.push(slot.clone());
        }
        let servers = part(&slot.id, servers);
        if !servers.is_empty() {
            let want = Slot { id: slot.id, servers };
            if !next.is_ours(&want) {
                next.pending.push(want.clone());
            }
            slots.push(want);
        } else if ours {
            // The policy no longer has servers of this address family.
            if let Some(original) = next.slot(&slot.id) {
                slots.push(original);
            }
        } else if !next.ours.is_empty() {
            next.written.push(Slot {
                id: slot.id,
                servers: Vec::new(),
            });
        }
    }
    if before.as_ref() != Some(&next) {
        if !adapters.save(&next) {
            return Err("NeoDesk can't write to this computer's disk.".to_owned());
        }
        *before = Some(next.clone());
    }
    adapters.write(&slots)?;
    for slot in slots {
        next.written.retain(|s| s.id != slot.id);
        next.pending.retain(|s| s.id != slot.id);
        if !part(&slot.id, servers).is_empty() {
            next.written.push(slot);
        } else if !next.ours.is_empty() {
            next.written.push(Slot {
                id: slot.id,
                servers: Vec::new(),
            });
        }
    }
    // The caller stores the completed snapshot with the applied resources.
    *before = Some(next);
    Ok(())
}

/// Puts back what was there, wherever ours still are. An adapter that is gone
/// for good has nothing to put right.
pub fn put_back(adapters: &mut dyn Adapters, before: &Before) -> Result<(), String> {
    let slots: Vec<Slot> = adapters
        .read()?
        .iter()
        .filter(|(slot, _)| before.is_ours(slot))
        .filter_map(|(slot, _)| before.slot(&slot.id))
        .collect();
    adapters.write(&slots)
}

/// The adapters of this computer
#[cfg(any(windows, target_os = "macos"))]
#[derive(Default)]
pub struct System;

#[cfg(windows)]
mod windows_adapters {
    use super::*;
    use crate::fleet::{quote::ps_quote, win};
    use std::io::ErrorKind;
    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};

    impl Adapters for System {
        /// Get-DnsClientServerAddress doesn't tell fixed servers from those
        /// of DHCP, and leaves out disabled adapters. The registry has both.
        fn read(&mut self) -> Result<Vec<(Slot, bool)>, String> {
            let up = win::ps(
                "$ErrorActionPreference = 'Stop'\nGet-NetAdapter | Where-Object { $_.Status -eq 'Up' } | ForEach-Object { $_.InterfaceGuid }",
            )?
            .to_lowercase();
            let up: Vec<&str> = up.lines().map(str::trim).filter(|guid| !guid.is_empty()).collect();
            let mut slots = Vec::new();
            for version in ["Tcpip", "Tcpip6"] {
                let path = format!(r"SYSTEM\CurrentControlSet\Services\{version}\Parameters\Interfaces");
                let failed = |err: std::io::Error| format!("{path}: {err}");
                let interfaces = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(&path).map_err(failed)?;
                for guid in interfaces.enum_keys() {
                    let guid = guid.map_err(failed)?;
                    let text: String = match interfaces.open_subkey(&guid).and_then(|key| key.get_value("NameServer")) {
                        Ok(text) => text,
                        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
                        Err(err) => return Err(failed(err)),
                    };
                    let guid = guid.to_lowercase();
                    let servers = text
                        .split([',', ';', ' ', '\0'])
                        .filter(|server| !server.is_empty())
                        .map(str::to_owned)
                        .collect();
                    let used = up.contains(&guid.as_str());
                    slots.push((Slot { id: format!(r"{version}\{guid}"), servers }, used));
                }
            }
            Ok(slots)
        }

        /// A disabled or unplugged adapter takes the servers from the registry
        /// when it is back. Only netsh gives one IP version back to DHCP and
        /// leaves the other.
        fn write(&mut self, slots: &[Slot]) -> Result<(), String> {
            let calls: String = slots
                .iter()
                .map(|slot| {
                    let (version, guid) = slot.id.split_once('\\').unwrap_or_default();
                    let servers: Vec<String> = slot.servers.iter().map(|server| ps_quote(server)).collect();
                    format!("Put {} {} @({})\n", ps_quote(version), ps_quote(guid), servers.join(","))
                })
                .collect();
            win::ps(&format!(
                r#"$ErrorActionPreference = 'Stop'
$adapters = @(Get-NetAdapter -IncludeHidden)
$failed = @()
function Put($version, $guid, $servers) {{
    $name = $guid
    try {{
        $ip = if ($version -eq 'Tcpip6') {{ 'ipv6' }} else {{ 'ipv4' }}
        $adapter = $adapters | Where-Object {{ $_.InterfaceGuid -eq $guid }} | Select-Object -First 1
        if ($adapter) {{ $name = $adapter.Name }}
        $live = $adapter -and (Get-DnsClientServerAddress -AddressFamily $ip | Where-Object {{ $_.InterfaceIndex -eq $adapter.ifIndex }})
        if (-not $live) {{
            $key = "HKLM:\SYSTEM\CurrentControlSet\Services\$version\Parameters\Interfaces\$guid"
            if (Test-Path -LiteralPath $key) {{ Set-ItemProperty -LiteralPath $key -Name NameServer -Value ($servers -join ',') }}
        }} elseif ($servers.Count) {{
            Set-DnsClientServerAddress -InterfaceIndex $adapter.ifIndex -ServerAddresses $servers
        }} else {{
            $out = & netsh.exe interface $ip set dnsservers name=$($adapter.ifIndex) source=dhcp 2>&1
            if ($LASTEXITCODE -ne 0) {{ throw ($out | Out-String).Trim() }}
        }}
    }} catch {{ $script:failed += "${{name}}: $($_.Exception.Message)" }}
}}
{calls}Clear-DnsClientCache -ErrorAction SilentlyContinue
if ($failed) {{ $failed; exit 1 }}
"#
            ))
            .map(|_| ())
        }

        fn has_dhcp(&mut self, id: &str) -> bool {
            let (_, guid) = id.split_once('\\').unwrap_or_default();
            // The IPv4 part has it for both
            RegKey::predef(HKEY_LOCAL_MACHINE)
                .open_subkey(format!(r"SYSTEM\CurrentControlSet\Services\Tcpip\Parameters\Interfaces\{guid}"))
                .and_then(|key| key.get_value("EnableDHCP"))
                .map_or(false, |dhcp: u32| dhcp != 0)
        }

        fn save(&mut self, before: &Before) -> bool {
            super::super::resources::save_dns(before)
        }
    }
}

/// networksetup knows a service by its name only, and only those of the
/// location in use. The preferences behind it have an id and every location.
///
/// The app's C header leaves its functions out, it doesn't know their types.
/// cbindgen:ignore
#[cfg(target_os = "macos")]
mod mac_services {
    use super::*;
    use core_foundation::{
        array::CFArray,
        base::{CFType, CFTypeRef, TCFType},
        dictionary::{CFDictionary, CFDictionaryRef, CFMutableDictionary},
        string::{CFString, CFStringRef},
    };

    #[link(name = "SystemConfiguration", kind = "framework")]
    extern "C" {
        fn SCPreferencesCreate(allocator: CFTypeRef, name: CFStringRef, id: CFStringRef) -> CFTypeRef;
        fn SCPreferencesLock(prefs: CFTypeRef, wait: u8) -> u8;
        fn SCPreferencesGetValue(prefs: CFTypeRef, key: CFStringRef) -> CFTypeRef;
        fn SCPreferencesPathGetValue(prefs: CFTypeRef, path: CFStringRef) -> CFDictionaryRef;
        fn SCPreferencesPathSetValue(prefs: CFTypeRef, path: CFStringRef, value: CFDictionaryRef) -> u8;
        fn SCPreferencesCommitChanges(prefs: CFTypeRef) -> u8;
        fn SCPreferencesApplyChanges(prefs: CFTypeRef) -> u8;
        fn SCCopyLastError() -> CFTypeRef;
    }

    type Dictionary = CFDictionary<CFString, CFType>;

    /// The error of the last call as macOS words it
    fn check(ok: bool) -> Result<(), String> {
        if ok {
            return Ok(());
        }
        // SAFETY: a Copy function returns a +1 reference or null.
        let err = unsafe { SCCopyLastError() };
        if err.is_null() {
            return Err("The network settings can't be changed.".to_owned());
        }
        let err = unsafe { core_foundation::error::CFError::wrap_under_create_rule(err as _) };
        Err(format!("Network settings: {}", err.description()))
    }

    // SAFETY, all calls below: the preferences live as long as Prefs, what a
    // Get function returns is retained at once, and the preferences are a
    // property list, so their dictionaries have strings as keys.
    struct Prefs(CFType);

    impl Prefs {
        fn open() -> Result<Self, String> {
            let name = CFString::from_static_string("NeoDesk");
            let prefs = unsafe {
                SCPreferencesCreate(std::ptr::null(), name.as_concrete_TypeRef(), std::ptr::null())
            };
            check(!prefs.is_null())?;
            Ok(Self(unsafe { CFType::wrap_under_create_rule(prefs) }))
        }

        fn at(&self, path: &str) -> Option<Dictionary> {
            let path = CFString::new(path);
            let value = unsafe {
                SCPreferencesPathGetValue(self.0.as_CFTypeRef(), path.as_concrete_TypeRef())
            };
            (!value.is_null()).then(|| unsafe { CFDictionary::wrap_under_get_rule(value) })
        }

        /// The path of the location in use
        fn location(&self) -> Option<String> {
            let key = CFString::from_static_string("CurrentSet");
            let value =
                unsafe { SCPreferencesGetValue(self.0.as_CFTypeRef(), key.as_concrete_TypeRef()) };
            if value.is_null() {
                return None;
            }
            let value = unsafe { CFType::wrap_under_get_rule(value) };
            value.downcast::<CFString>().map(|path| path.to_string())
        }
    }

    fn keys(dictionary: &Dictionary) -> Vec<String> {
        let (keys, _) = dictionary.get_keys_and_values();
        keys.into_iter()
            .map(|key| unsafe { CFString::wrap_under_get_rule(key as CFStringRef) }.to_string())
            .collect()
    }

    fn servers(dns: &Dictionary) -> Vec<String> {
        let Some(list) = dns
            .find(&CFString::from_static_string("ServerAddresses"))
            .and_then(|list| list.downcast::<CFArray>())
        else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|server| unsafe { CFType::wrap_under_get_rule(*server) }.downcast::<CFString>())
            .map(|server| server.to_string())
            .collect()
    }

    fn dns_path(id: &str) -> String {
        format!("/NetworkServices/{id}/DNS")
    }

    impl Adapters for System {
        fn read(&mut self) -> Result<Vec<(Slot, bool)>, String> {
            let prefs = Prefs::open()?;
            let location = prefs.location().and_then(|path| prefs.at(&format!("{path}/Network/Service")));
            let location = location.map(|services| keys(&services)).unwrap_or_default();
            let services = prefs.at("/NetworkServices").map(|services| keys(&services));
            Ok(services
                .unwrap_or_default()
                .into_iter()
                .map(|id| {
                    let off = prefs.at(&format!("/NetworkServices/{id}")).map_or(true, |service| {
                        service.contains_key(&CFString::from_static_string("__INACTIVE__"))
                    });
                    let used = !off && location.contains(&id);
                    let servers = prefs.at(&dns_path(&id)).map(|dns| servers(&dns)).unwrap_or_default();
                    (Slot { id, servers }, used)
                })
                .collect())
        }

        /// All of them in one change, or none
        fn write(&mut self, slots: &[Slot]) -> Result<(), String> {
            let prefs = Prefs::open()?;
            // Let go again with the preferences
            check(unsafe { SCPreferencesLock(prefs.0.as_CFTypeRef(), 1) } != 0)?;
            let key = CFString::from_static_string("ServerAddresses");
            for slot in slots {
                let path = dns_path(&slot.id);
                // The search domains stay
                let mut dns: CFMutableDictionary<CFString, CFType> = match prefs.at(&path) {
                    Some(dns) => CFMutableDictionary::from(&dns),
                    None => CFMutableDictionary::new(),
                };
                if slot.servers.is_empty() {
                    dns.remove(key.clone());
                } else {
                    let list: Vec<CFString> = slot.servers.iter().map(|server| CFString::new(server)).collect();
                    dns.set(key.clone(), CFArray::from_CFTypes(&list).into_CFType());
                }
                let path = CFString::new(&path);
                check(unsafe {
                    SCPreferencesPathSetValue(
                        prefs.0.as_CFTypeRef(),
                        path.as_concrete_TypeRef(),
                        dns.to_immutable().as_concrete_TypeRef(),
                    )
                } != 0)?;
            }
            check(unsafe { SCPreferencesCommitChanges(prefs.0.as_CFTypeRef()) } != 0)?;
            check(unsafe { SCPreferencesApplyChanges(prefs.0.as_CFTypeRef()) } != 0)
        }

        fn has_dhcp(&mut self, id: &str) -> bool {
            let ip = Prefs::open().ok().and_then(|prefs| prefs.at(&format!("/NetworkServices/{id}/IPv4")));
            ip.and_then(|ip| ip.find(&CFString::from_static_string("ConfigMethod"))?.downcast::<CFString>())
                .map_or(false, |method| method.to_string() == "DHCP")
        }

        fn save(&mut self, before: &Before) -> bool {
            super::super::resources::save_dns(before)
        }
    }
}
