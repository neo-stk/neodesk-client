//! Windows resource control. Blocking USB turns off the two storage
//! drivers for drives plugged in later and disables the ones in already.
//! Allowlisting uses layered PnP policy and the USB mass-storage compatible
//! ID, with higher-priority exceptions for the matching device instances.
//! CD/DVD access uses Windows Removable Storage Access policy.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{
    Backend, OpticalRule, Outcome, UsbRule, COMPLIANT, NONCOMPLIANT, PARTIAL, UNSUPPORTED,
};

pub const USB_DRIVERS: [&str; 2] = [
    r"SYSTEM\CurrentControlSet\Services\USBSTOR",
    r"SYSTEM\CurrentControlSet\Services\UASPStor",
];
pub const OPTICAL_POLICY: &str = r"SOFTWARE\Policies\Microsoft\Windows\RemovableStorageDevices\{53f56308-b6bf-11d0-94f2-00a0c91efb8b}";
pub const OPTICAL_VALUES: [&str; 2] = ["Deny_Read", "Deny_Write"];
const RESTRICTIONS: &str = r"SOFTWARE\Policies\Microsoft\Windows\DeviceInstall\Restrictions";
const DENY_IDS: &str =
    r"SOFTWARE\Policies\Microsoft\Windows\DeviceInstall\Restrictions\DenyDeviceIDs";
const ALLOW_INSTANCES: &str =
    r"SOFTWARE\Policies\Microsoft\Windows\DeviceInstall\Restrictions\AllowInstanceIDs";
const USB_STORAGE_ID: &str = r"USB\Class_08";
const MODES: [&str; 4] = [
    "AllowDenyLayered",
    "AllowInstanceIDs",
    "DenyDeviceIDsRetroactive",
    "DenyDeviceIDs",
];
const WINDOWS_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

// The bare numbers match the state saved by earlier versions.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Value {
    Dword(u32),
    String(String),
}

#[derive(Clone)]
pub struct StorageDevice {
    instance_id: String,
    #[cfg_attr(not(windows), allow(dead_code))]
    node: u32,
    started: bool,
    needs_install: bool,
}

pub trait System {
    fn get(&self, key: &str, name: &str) -> Result<Option<Value>, String>;
    fn names(&self, key: &str) -> Result<Vec<String>, String>;
    fn key_exists(&self, key: &str) -> bool;
    fn subkeys(&self, key: &str) -> Result<Vec<String>, String>;
    /// Deletes a key that has no values and no subkeys
    fn delete_key(&mut self, key: &str) -> Result<(), String>;
    fn set(&mut self, key: &str, name: &str, value: &Value) -> Result<(), String>;
    fn delete(&mut self, key: &str, name: &str) -> Result<(), String>;
    fn storage_devices(&self) -> Result<Vec<StorageDevice>, String>;
    fn disable(&mut self, device: &StorageDevice) -> Result<(), String>;
    fn enable(&mut self, device: &StorageDevice) -> Result<(), String>;
    fn rescan(&mut self, device: &StorageDevice) -> Result<(), String>;
    fn save(&mut self, changed: &Changed) -> Result<(), String>;
    /// Whether the Windows drive sits on a USB disk (Windows To Go, or a
    /// system installed on an external drive)
    fn system_disk_on_usb(&self) -> Result<bool, String>;
    /// Whether BitLocker protects the Windows drive
    fn system_disk_encrypted(&self) -> Result<bool, String>;
    /// The disk and usage rules that aren't registry values, each in a
    /// file of its own; the defaults are a system without them
    fn disk_health(&self) -> Option<Result<Vec<super::health::Disk>, String>> {
        None
    }
    fn user_limits(&mut self, limits: &super::UserLimits) -> Outcome {
        super::NoBackend.user_limits(limits)
    }
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        super::NoBackend.disk_quota(bytes)
    }
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        super::NoBackend.allowed_programs(allowed)
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Changed {
    #[serde(default)]
    pub values: BTreeMap<String, (Option<Value>, Value)>,
    #[serde(default)]
    disabled: BTreeSet<String>,
    /// Keys NeoDesk created for its values, which go once they are empty
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    created: BTreeSet<String>,
}

pub struct RegistryBackend<S: System> {
    pub registry: S,
    pub changed: Changed,
}

fn id(key: &str, name: &str) -> String {
    format!(r"{key}\{name}")
}

fn vendor_product(instance: &str) -> Option<(u16, u16)> {
    let ids = instance.strip_prefix(r"USB\")?.split('\\').next()?;
    let mut ids = ids.split('&');
    let vendor = ids.next()?.strip_prefix("VID_")?;
    let product = ids.next()?.strip_prefix("PID_")?;
    super::usb_id(&format!("{vendor}:{product}"))
}

impl<S: System> RegistryBackend<S> {
    fn change(&mut self, key: &str, name: &str, value: Value) -> Result<(), String> {
        let path = id(key, name);
        let current = self.registry.get(key, name)?;
        if current.as_ref() == Some(&value) {
            return Ok(());
        }
        let before = self
            .changed
            .values
            .get(&path)
            .map_or(current, |(before, _)| before.clone());
        self.changed.values.insert(path, (before, value.clone()));
        // The key and the parents of it that aren't there yet
        let mut missing = key;
        while !self.registry.key_exists(missing) {
            self.changed.created.insert(missing.to_owned());
            match missing.rsplit_once('\\') {
                Some((parent, _)) => missing = parent,
                None => break,
            }
        }
        self.registry.save(&self.changed)?;
        self.registry.set(key, name, &value)
    }

    /// Deletes the keys NeoDesk created that are empty now, deepest first.
    fn prune(&mut self) -> Result<(), String> {
        let mut keys: Vec<_> = self.changed.created.iter().cloned().collect();
        keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
        let before = self.changed.created.len();
        for key in keys {
            if self.registry.key_exists(&key) {
                if !self.registry.names(&key)?.is_empty()
                    || !self.registry.subkeys(&key)?.is_empty()
                {
                    continue;
                }
                self.registry.delete_key(&key)?;
            }
            self.changed.created.remove(&key);
        }
        if self.changed.created.len() != before {
            self.registry.save(&self.changed)?;
        }
        Ok(())
    }

    fn restore(&mut self, key: &str, name: &str) -> Result<(), String> {
        let path = id(key, name);
        let Some((before, set)) = self.changed.values.get(&path) else {
            return Ok(());
        };
        if self.registry.get(key, name)?.as_ref() == Some(set) {
            match before {
                Some(value) => self.registry.set(key, name, value)?,
                None => self.registry.delete(key, name)?,
            }
        }
        self.changed.values.remove(&path);
        self.registry.save(&self.changed)?;
        self.prune()
    }

    fn restore_drivers(&mut self) -> Result<(), String> {
        for key in USB_DRIVERS {
            self.restore(key, "Start")?;
        }
        Ok(())
    }

    /// Layering can change how other local or domain install rules work.
    /// Leave that policy to its existing owner.
    fn pnp_policy_available(&self) -> Result<bool, String> {
        for key in [RESTRICTIONS, DENY_IDS, ALLOW_INSTANCES] {
            for name in self.registry.names(key)? {
                let current = self.registry.get(key, &name)?;
                if current != Some(Value::Dword(0))
                    && self.changed.values.get(&id(key, &name)).map(|(_, set)| set)
                        != current.as_ref()
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn set_allowed_instances(&mut self, allowed: &BTreeSet<String>) -> Result<(), String> {
        let mut existing = BTreeSet::new();
        for name in self.registry.names(ALLOW_INSTANCES)? {
            if let Some(Value::String(instance)) = self.registry.get(ALLOW_INSTANCES, &name)? {
                if allowed.contains(&instance) {
                    existing.insert(instance);
                } else {
                    self.restore(ALLOW_INSTANCES, &name)?;
                }
            }
        }
        let mut occupied: BTreeSet<String> =
            self.registry.names(ALLOW_INSTANCES)?.into_iter().collect();
        let mut slots = (1..).map(|i| i.to_string());
        for instance in allowed.difference(&existing) {
            let name = slots
                .find(|name| occupied.insert(name.clone()))
                .expect("numeric registry list slots");
            self.change(ALLOW_INSTANCES, &name, Value::String(instance.clone()))?;
        }
        Ok(())
    }

    fn clear_pnp_policy(&mut self) -> Result<(), String> {
        for name in MODES.into_iter().rev() {
            self.restore(RESTRICTIONS, name)?;
        }
        self.restore(DENY_IDS, "1")?;
        let prefix = format!("{ALLOW_INSTANCES}\\");
        let names: Vec<_> = self
            .changed
            .values
            .keys()
            .filter_map(|path| path.strip_prefix(&prefix).map(str::to_owned))
            .collect();
        for name in names {
            self.restore(ALLOW_INSTANCES, &name)?;
        }
        Ok(())
    }

    fn disable(&mut self, device: &StorageDevice) -> Result<(), String> {
        self.changed.disabled.insert(device.instance_id.clone());
        self.registry.save(&self.changed)?;
        if let Err(err) = self.registry.disable(device) {
            self.changed.disabled.remove(&device.instance_id);
            self.registry.save(&self.changed)?;
            return Err(err);
        }
        Ok(())
    }

    fn enable(&mut self, device: &StorageDevice) -> Result<(), String> {
        if self.changed.disabled.contains(&device.instance_id) {
            if !device.started {
                self.registry.enable(device)?;
            }
            self.changed.disabled.remove(&device.instance_id);
            self.registry.save(&self.changed)?;
        }
        Ok(())
    }

    fn lift_whitelist(&mut self) -> Result<(), String> {
        let was_active = self
            .changed
            .values
            .contains_key(&id(RESTRICTIONS, "DenyDeviceIDs"));
        self.clear_pnp_policy()?;
        if was_active || !self.changed.disabled.is_empty() {
            for device in self.registry.storage_devices()? {
                self.enable(&device)?;
                if was_active && device.needs_install {
                    self.registry.rescan(&device)?;
                }
            }
        }
        Ok(())
    }

    fn whitelist(&mut self, rule: &UsbRule) -> Result<Outcome, String> {
        let build = self.registry.get(WINDOWS_VERSION, "CurrentBuildNumber")?;
        if !matches!(build, Some(Value::String(build)) if build.parse::<u32>().unwrap_or_default() >= 19044)
        {
            return Ok(Outcome::new(
                UNSUPPORTED,
                "This Windows version does not support layered device installation policies",
            ));
        }
        if !self.pnp_policy_available()? {
            return Ok(Outcome::new(
                UNSUPPORTED,
                "Windows device installation restrictions are already managed by another policy",
            ));
        }
        let list: BTreeSet<_> = rule
            .whitelist
            .iter()
            .filter_map(|entry| super::usb_id(entry))
            .collect();
        let permits =
            |instance: &str| vendor_product(instance).map_or(false, |pair| list.contains(&pair));
        let devices = self.registry.storage_devices()?;
        let mut allowed: BTreeSet<_> = devices
            .iter()
            .map(|d| d.instance_id.clone())
            .filter(|id| permits(id))
            .collect();
        for (path, (_, value)) in &self.changed.values {
            if path.starts_with(ALLOW_INSTANCES) {
                if let Value::String(instance) = value {
                    if permits(instance) {
                        allowed.insert(instance.clone());
                    }
                }
            }
        }

        // Instance IDs outrank hardware and compatible IDs in layered
        // evaluation. The deny matches USB storage, not the disk setup class.
        self.set_allowed_instances(&allowed)?;
        self.change(DENY_IDS, "1", Value::String(USB_STORAGE_ID.to_owned()))?;
        for name in MODES {
            self.change(RESTRICTIONS, name, Value::Dword(1))?;
        }
        self.restore_drivers()?;

        let mut incomplete = false;
        for device in devices {
            if allowed.contains(&device.instance_id) {
                incomplete |= self.enable(&device).is_err();
                if device.needs_install {
                    let _ = self.registry.rescan(&device);
                    incomplete = true;
                }
            } else if device.started {
                incomplete |= self.disable(&device).is_err();
            }
        }
        Ok(if incomplete {
            Outcome::new(
                PARTIAL,
                "USB allowlist active. A connected device may need to be reconnected.",
            )
        } else {
            Outcome::new(
                COMPLIANT,
                "USB mass storage restricted to listed vendor and product IDs",
            )
        })
    }

    fn block(&mut self) -> Result<Outcome, String> {
        let mut found = false;
        for key in USB_DRIVERS {
            if self.registry.key_exists(key) {
                found = true;
                self.change(key, "Start", Value::Dword(4))?;
            }
        }
        if !found {
            return Err("Windows has no USB storage driver to block".to_owned());
        }
        self.clear_pnp_policy()?;
        // The drivers stay off for drives plugged in later; those in
        // already go now, and come back when the rule goes
        let mut in_use = false;
        for device in self.registry.storage_devices()? {
            if device.started {
                in_use |= self.disable(&device).is_err();
            }
        }
        Ok(if in_use {
            Outcome::new(
                PARTIAL,
                "USB storage blocked. A drive in use keeps working until it is unplugged.",
            )
        } else {
            Outcome::new(COMPLIANT, "USB storage blocked")
        })
    }
}

impl<S: System> Backend for RegistryBackend<S> {
    fn usb(&mut self, rule: &UsbRule) -> Outcome {
        let result = match rule.storage_policy.as_str() {
            "whitelist" => self.whitelist(rule),
            "blocked" => self.block(),
            "allowed" => self
                .restore_drivers()
                .and_then(|_| self.lift_whitelist())
                .map(|_| Outcome::new(COMPLIANT, "")),
            _ => Err("Invalid USB storage policy".to_owned()),
        };
        result
            .unwrap_or_else(|err| Outcome::new(NONCOMPLIANT, format!("USB storage policy: {err}")))
    }

    fn system_disk_on_usb(&mut self) -> Result<bool, String> {
        self.registry.system_disk_on_usb()
    }

    fn system_disk_encrypted(&mut self) -> Option<Result<bool, String>> {
        Some(self.registry.system_disk_encrypted())
    }

    fn optical(&mut self, rule: &OpticalRule) -> Outcome {
        for name in OPTICAL_VALUES {
            let result = if rule.limits() {
                self.change(OPTICAL_POLICY, name, Value::Dword(1))
            } else {
                self.restore(OPTICAL_POLICY, name)
            };
            if let Err(err) = result {
                return Outcome::new(NONCOMPLIANT, format!("Optical drive policy: {err}"));
            }
        }
        Outcome::new(COMPLIANT, "")
    }

    fn readonly_disks(&mut self, on: bool) -> Outcome {
        self.readonly(on)
    }
    fn disk_health(&mut self) -> Option<Result<Vec<super::health::Disk>, String>> {
        self.registry.disk_health()
    }
    fn hidden_partitions(&mut self, entries: &[String]) -> Outcome {
        self.hide(entries)
    }
    fn user_limits(&mut self, limits: &super::UserLimits) -> Outcome {
        self.registry.user_limits(limits)
    }
    fn bandwidth(&mut self, bps: Option<u64>) -> Outcome {
        super::nothing_to_do_or(bps.is_some(), NO_BANDWIDTH)
    }
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        self.registry.disk_quota(bytes)
    }
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        self.registry.allowed_programs(allowed)
    }
}

/// Windows limits bandwidth only with QoS policies, per computer and only
/// for what it sends, so NeoDesk doesn't claim to follow a limit per user.
pub const NO_BANDWIDTH: &str =
    "Windows can't limit each user's bandwidth: its QoS policies limit only what the whole computer sends";

// The disk and usage rules of neo-stk/neodesk#708 and #709, one file each
mod hidden;
mod readonly;
#[cfg(windows)]
mod health;
#[cfg(windows)]
mod limits;
#[cfg(windows)]
mod procs;
#[cfg(windows)]
mod programs;
#[cfg(windows)]
mod quota;

#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::{load_changed, LocalMachine};

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Memory {
        values: BTreeMap<String, Value>,
        devices: Vec<StorageDevice>,
        rescans: usize,
        fail_set: bool,
        /// instance IDs whose disable is vetoed (a drive in use)
        in_use: Vec<String>,
        system_on_usb: bool,
        keys: BTreeSet<String>,
    }

    impl System for Memory {
        fn get(&self, key: &str, name: &str) -> Result<Option<Value>, String> {
            Ok(self.values.get(&id(key, name)).cloned())
        }
        fn names(&self, key: &str) -> Result<Vec<String>, String> {
            let prefix = format!("{key}\\");
            Ok(self
                .values
                .keys()
                .filter_map(|path| path.strip_prefix(&prefix))
                .filter(|name| !name.contains('\\'))
                .map(str::to_owned)
                .collect())
        }
        fn key_exists(&self, key: &str) -> bool {
            self.keys.contains(key)
        }
        fn subkeys(&self, key: &str) -> Result<Vec<String>, String> {
            let prefix = format!("{key}\\");
            Ok(self
                .keys
                .iter()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|name| !name.contains('\\'))
                .map(str::to_owned)
                .collect())
        }
        fn delete_key(&mut self, key: &str) -> Result<(), String> {
            assert!(self.names(key)?.is_empty() && self.subkeys(key)?.is_empty());
            self.keys.remove(key);
            Ok(())
        }
        fn set(&mut self, key: &str, name: &str, value: &Value) -> Result<(), String> {
            if self.fail_set {
                return Err("Access denied".to_owned());
            }
            self.values.insert(id(key, name), value.clone());
            let mut k = key;
            loop {
                self.keys.insert(k.to_owned());
                match k.rsplit_once('\\') {
                    Some((parent, _)) => k = parent,
                    None => break,
                }
            }
            Ok(())
        }
        fn delete(&mut self, key: &str, name: &str) -> Result<(), String> {
            self.values.remove(&id(key, name));
            Ok(())
        }
        fn storage_devices(&self) -> Result<Vec<StorageDevice>, String> {
            Ok(self.devices.clone())
        }
        fn disable(&mut self, device: &StorageDevice) -> Result<(), String> {
            if self.in_use.contains(&device.instance_id) {
                return Err("vetoed".to_owned());
            }
            self.devices[device.node as usize].started = false;
            Ok(())
        }
        fn enable(&mut self, device: &StorageDevice) -> Result<(), String> {
            self.devices[device.node as usize].started = true;
            Ok(())
        }
        fn rescan(&mut self, device: &StorageDevice) -> Result<(), String> {
            self.rescans += 1;
            self.devices[device.node as usize].needs_install = false;
            self.devices[device.node as usize].started = true;
            Ok(())
        }
        fn save(&mut self, _: &Changed) -> Result<(), String> {
            Ok(())
        }
        fn system_disk_on_usb(&self) -> Result<bool, String> {
            Ok(self.system_on_usb)
        }
        fn system_disk_encrypted(&self) -> Result<bool, String> {
            Ok(false)
        }
    }

    fn setup() -> RegistryBackend<Memory> {
        let mut registry = Memory::default();
        for key in USB_DRIVERS {
            registry.set(key, "Start", &Value::Dword(3)).unwrap();
        }
        registry
            .set(
                WINDOWS_VERSION,
                "CurrentBuildNumber",
                &Value::String("22631".into()),
            )
            .unwrap();
        // Windows has these keys; their policy subkeys come with policies
        for key in [
            "SOFTWARE",
            r"SOFTWARE\Policies",
            r"SOFTWARE\Policies\Microsoft",
            r"SOFTWARE\Policies\Microsoft\Windows",
        ] {
            registry.keys.insert(key.to_owned());
        }
        RegistryBackend {
            registry,
            changed: Changed::default(),
        }
    }

    #[test]
    fn only_listed_storage_is_allowed_and_policy_lift_restores_access() {
        let mut backend = setup();
        backend.registry.devices = vec![
            StorageDevice {
                instance_id: r"USB\VID_0781&PID_5583&MI_00\ALLOWED".into(),
                node: 0,
                started: false,
                needs_install: true,
            },
            StorageDevice {
                instance_id: r"USB\VID_0781&PID_1234\DENIED".into(),
                node: 1,
                started: true,
                needs_install: false,
            },
        ];
        backend.usb(&UsbRule {
            storage_policy: "blocked".into(),
            ..UsbRule::default()
        });
        let whitelist = UsbRule {
            storage_policy: "whitelist".into(),
            whitelist: vec!["0781:5583".into()],
        };
        assert_eq!(backend.usb(&whitelist).state, PARTIAL);
        assert!(backend.registry.devices[0].started);
        assert!(!backend.registry.devices[1].started);
        assert_eq!(
            backend.registry.get(DENY_IDS, "1").unwrap(),
            Some(Value::String(USB_STORAGE_ID.into()))
        );
        assert_eq!(
            backend.registry.get(ALLOW_INSTANCES, "1").unwrap(),
            Some(Value::String(
                backend.registry.devices[0].instance_id.clone()
            ))
        );
        assert_eq!(
            backend.registry.get(USB_DRIVERS[0], "Start").unwrap(),
            Some(Value::Dword(3))
        );
        assert_eq!(backend.usb(&whitelist).state, COMPLIANT);
        assert_eq!(backend.usb(&UsbRule::default()).state, COMPLIANT);
        assert!(backend.registry.devices.iter().all(|d| d.started));
        assert_eq!(backend.registry.get(DENY_IDS, "1").unwrap(), None);
        assert_eq!(backend.registry.get(ALLOW_INSTANCES, "1").unwrap(), None);
        assert_eq!(backend.changed, Changed::default());
        // The policy keys NeoDesk made go too; the ones Windows had stay
        for key in [
            DENY_IDS,
            ALLOW_INSTANCES,
            RESTRICTIONS,
            r"SOFTWARE\Policies\Microsoft\Windows\DeviceInstall",
        ] {
            assert!(!backend.registry.key_exists(key), "{key}");
        }
        assert!(backend
            .registry
            .key_exists(r"SOFTWARE\Policies\Microsoft\Windows"));
        assert!(backend.registry.key_exists(USB_DRIVERS[0]));
    }

    /// Windows running from a USB disk: neither the drivers nor the
    /// device that holds the system drive may go, so apply() refuses the
    /// rule and the backend gets the one that allows everything.
    #[test]
    fn windows_on_a_usb_disk_keeps_its_usb_storage() {
        use crate::resource_control::{apply, Policy, SYSTEM_DISK_ON_USB};
        let mut backend = setup();
        backend.registry.system_on_usb = true;
        backend.registry.devices = vec![StorageDevice {
            instance_id: r"USB\VID_0781&PID_5583\SYSTEM".into(),
            node: 0,
            started: true,
            needs_install: false,
        }];
        for rule in [
            serde_json::json!({"storage_policy": "blocked"}),
            serde_json::json!({"storage_policy": "whitelist", "whitelist": []}),
        ] {
            let policy = Policy::from_answer(&serde_json::json!({
                "policy": {"usb": rule}, "updated_at": "t"
            }))
            .unwrap();
            let out = apply(&policy, true, &mut backend);
            assert_eq!(out["usb"].state, UNSUPPORTED, "{rule}");
            assert_eq!(out["usb"].detail, SYSTEM_DISK_ON_USB);
            assert_eq!(
                backend.registry.get(USB_DRIVERS[0], "Start").unwrap(),
                Some(Value::Dword(3))
            );
            assert_eq!(backend.registry.get(DENY_IDS, "1").unwrap(), None);
            assert!(backend.registry.devices[0].started);
            assert_eq!(backend.changed, Changed::default());
        }
    }

    #[test]
    fn a_block_takes_drives_plugged_in_already_and_gives_them_back() {
        let mut backend = setup();
        let stick = |node: u32, name: &str| StorageDevice {
            instance_id: format!(r"USB\VID_0781&PID_5583\{name}"),
            node,
            started: true,
            needs_install: false,
        };
        backend.registry.devices = vec![stick(0, "IDLE"), stick(1, "BUSY")];
        backend.registry.in_use = vec![backend.registry.devices[1].instance_id.clone()];
        let blocked = UsbRule {
            storage_policy: "blocked".into(),
            ..UsbRule::default()
        };
        let out = backend.usb(&blocked);
        assert_eq!(out.state, PARTIAL, "{out:?}");
        assert!(!backend.registry.devices[0].started);
        assert!(backend.registry.devices[1].started);
        assert_eq!(
            backend.registry.get(USB_DRIVERS[0], "Start").unwrap(),
            Some(Value::Dword(4))
        );
        // Once the busy drive is free, the next turn takes it too
        backend.registry.in_use.clear();
        assert_eq!(backend.usb(&blocked).state, COMPLIANT);
        assert!(backend.registry.devices.iter().all(|d| !d.started));
        // The rule goes: drivers and drives as they were
        assert_eq!(backend.usb(&UsbRule::default()).state, COMPLIANT);
        assert!(backend.registry.devices.iter().all(|d| d.started));
        assert_eq!(
            backend.registry.get(USB_DRIVERS[0], "Start").unwrap(),
            Some(Value::Dword(3))
        );
        assert_eq!(backend.changed, Changed::default());
    }

    #[test]
    fn external_pnp_policy_is_left_to_its_owner() {
        let mut backend = setup();
        backend
            .registry
            .set(RESTRICTIONS, "DenyRemovableDevices", &Value::Dword(1))
            .unwrap();
        let rule = UsbRule {
            storage_policy: "whitelist".into(),
            ..UsbRule::default()
        };
        assert_eq!(backend.usb(&rule).state, UNSUPPORTED);
        assert_eq!(backend.changed, Changed::default());
    }

    #[test]
    fn optical_policy_restores_only_the_values_neodesk_changed() {
        let mut backend = setup();
        backend
            .registry
            .set(OPTICAL_POLICY, "Deny_Write", &Value::Dword(1))
            .unwrap();
        assert_eq!(
            backend
                .optical(&OpticalRule {
                    policy: "blocked".into()
                })
                .state,
            COMPLIANT
        );
        backend.changed =
            serde_json::from_str(&serde_json::to_string(&backend.changed).unwrap()).unwrap();
        assert_eq!(backend.optical(&OpticalRule::default()).state, COMPLIANT);
        assert_eq!(
            backend.registry.get(OPTICAL_POLICY, "Deny_Read").unwrap(),
            None
        );
        assert_eq!(
            backend.registry.get(OPTICAL_POLICY, "Deny_Write").unwrap(),
            Some(Value::Dword(1))
        );
        // The key was there before NeoDesk, so it stays
        assert!(backend.registry.key_exists(OPTICAL_POLICY));
    }

    #[test]
    fn an_optical_block_leaves_no_policy_key_behind() {
        let mut backend = setup();
        let blocked = OpticalRule {
            policy: "blocked".into(),
        };
        assert_eq!(backend.optical(&blocked).state, COMPLIANT);
        assert!(backend.registry.key_exists(OPTICAL_POLICY));
        // Reloaded state, as the next service start reads it
        backend.changed =
            serde_json::from_str(&serde_json::to_string(&backend.changed).unwrap()).unwrap();
        assert_eq!(backend.optical(&OpticalRule::default()).state, COMPLIANT);
        assert!(!backend.registry.key_exists(OPTICAL_POLICY));
        assert!(!backend
            .registry
            .key_exists(r"SOFTWARE\Policies\Microsoft\Windows\RemovableStorageDevices"));
        assert!(backend
            .registry
            .key_exists(r"SOFTWARE\Policies\Microsoft\Windows"));
        assert_eq!(backend.changed, Changed::default());
    }

    #[test]
    fn a_failed_registry_change_is_not_compliant() {
        let mut backend = setup();
        backend.registry.fail_set = true;
        assert_eq!(
            backend
                .usb(&UsbRule {
                    storage_policy: "blocked".into(),
                    ..UsbRule::default()
                })
                .state,
            NONCOMPLIANT
        );
        assert_eq!(
            backend
                .optical(&OpticalRule {
                    policy: "blocked".into()
                })
                .state,
            NONCOMPLIANT
        );
    }

    #[test]
    fn removable_disks_are_read_only_until_the_rule_goes() {
        let mut backend = setup();
        let out = backend.readonly_disks(true);
        assert_eq!(out.state, COMPLIANT, "{out:?}");
        let get = |b: &RegistryBackend<Memory>| {
            b.registry
                .get(readonly::REMOVABLE_DISKS, readonly::DENY_WRITE)
                .unwrap()
        };
        assert_eq!(get(&backend), Some(Value::Dword(1)));
        assert_eq!(backend.readonly_disks(false).state, COMPLIANT);
        assert_eq!(get(&backend), None);
        assert!(
            !backend.registry.key_exists(readonly::REMOVABLE_DISKS),
            "the policy key NeoDesk made goes too"
        );
        // Windows on a USB disk keeps its disks writable
        backend.registry.system_on_usb = true;
        let out = backend.readonly_disks(true);
        assert_eq!(out.state, UNSUPPORTED);
        assert_eq!(get(&backend), None);
    }

    #[test]
    fn hidden_drives_add_to_the_bits_another_policy_set_and_leave_them() {
        let mut backend = setup();
        for key in [
            r"SOFTWARE\Microsoft",
            r"SOFTWARE\Microsoft\Windows",
            r"SOFTWARE\Microsoft\Windows\CurrentVersion",
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies",
        ] {
            backend.registry.keys.insert(key.to_owned());
        }
        // Z: hidden by another policy
        backend
            .registry
            .set(hidden::EXPLORER, hidden::NO_DRIVES, &Value::Dword(1 << 25))
            .unwrap();
        let entries = ["D:".to_owned(), "C:".to_owned(), "/mnt/x".to_owned()];
        let out = backend.hide_with(&entries, 'C');
        assert_eq!(out.state, PARTIAL, "{out:?}");
        assert!(out.detail.starts_with("D: hidden in File Explorer"), "{out:?}");
        let get = |b: &RegistryBackend<Memory>| b.registry.get(hidden::EXPLORER, hidden::NO_DRIVES).unwrap();
        assert_eq!(get(&backend), Some(Value::Dword(1 << 25 | 1 << 3)));
        // E: instead of D:: still on top of Z:
        backend.hide_with(&["E:".to_owned()], 'C');
        assert_eq!(get(&backend), Some(Value::Dword(1 << 25 | 1 << 4)));
        assert_eq!(backend.hide_with(&[], 'C').state, COMPLIANT);
        assert_eq!(get(&backend), Some(Value::Dword(1 << 25)));
        // Only the system drive: nothing hidden, and said why
        let out = backend.hide_with(&["c:".to_owned()], 'C');
        assert_eq!(out.state, UNSUPPORTED);
        assert_eq!(get(&backend), Some(Value::Dword(1 << 25)));
    }

    #[test]
    fn windows_does_not_claim_a_bandwidth_limit_per_user() {
        let mut backend = setup();
        assert_eq!(backend.bandwidth(Some(10_000_000)).state, UNSUPPORTED);
        assert_eq!(backend.bandwidth(None).state, COMPLIANT);
    }
}
