//! Disk Arbitration mount approval for USB storage and optical media.
use super::{OpticalRule, Outcome, Policy, UsbRule, COMPLIANT, NONCOMPLIANT, PARTIAL};
use hbb_common::{config::Config, log};

// The disk and usage rules of neodeskapp/neodesk#708 and #709, one file each
mod health;
mod programs;
mod volumes;


extern "C" {
    fn neodesk_macos_resource_rules(
        usb: bool,
        allowed: *const u32,
        count: usize,
        optical: bool,
    ) -> i32;
    fn neodesk_macos_system_disk_on_usb() -> i32;
}

fn system_disk_on_usb() -> Result<bool, String> {
    match unsafe { neodesk_macos_system_disk_on_usb() } {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err("Disk Arbitration does not know the disk of /".to_owned()),
    }
}

/// The rules the root service keeps for its next start, in root's
/// preferences whatever HOME says: the uninstall's --lift-resource-rules
/// runs as root with the person's HOME (neodeskapp/neodesk#837).
fn state_path() -> std::path::PathBuf {
    let file = Config::file();
    let folder = file.parent().and_then(|dir| dir.file_name()).map(|name| name.to_owned());
    match folder {
        Some(folder) => std::path::Path::new("/var/root/Library/Preferences")
            .join(folder)
            .join("resource-control.json"),
        None => file.with_file_name("resource-control.json"),
    }
}

fn load() -> Policy {
    std::fs::read(state_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .and_then(|answer| Policy::from_answer(&answer))
        .unwrap_or_default()
}

fn persist(policy: &Policy) -> std::io::Result<()> {
    use std::{fs, io::Write, os::unix::fs::OpenOptionsExt};
    let path = state_path();
    if policy.rules.is_empty() {
        return match fs::remove_file(path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .mode(0o600)
        .open(&temp)?;
    serde_json::to_writer(
        &mut file,
        &serde_json::json!({
            "policy": policy.rules, "updated_at": policy.updated_at,
        }),
    )?;
    file.flush()?;
    fs::rename(temp, path)
}

/// The kinds Disk Arbitration doesn't handle: FileVault for the disk rule.
/// USB and optical outcomes are replaced by apply's own.
struct Checks;

impl super::Backend for Checks {
    fn system_disk_encrypted(&mut self) -> Option<Result<bool, String>> {
        // isactive prints true or false whatever the language
        Some(
            std::process::Command::new("/usr/bin/fdesetup")
                .arg("isactive")
                .output()
                .map_err(|err| format!("fdesetup: {err}"))
                .and_then(|out| match String::from_utf8_lossy(&out.stdout).trim() {
                    "true" => Ok(true),
                    "false" => Ok(false),
                    other => Err(format!("fdesetup isactive answered {other:?}")),
                }),
        )
    }
    fn readonly_disks(&mut self, on: bool) -> Outcome {
        volumes::readonly(on, system_disk_on_usb)
    }
    fn disk_health(&mut self) -> Option<Result<Vec<super::health::Disk>, String>> {
        health::disks()
    }
    fn hidden_partitions(&mut self, entries: &[String]) -> Outcome {
        volumes::hidden(entries)
    }
    fn user_limits(&mut self, limits: &super::UserLimits) -> Outcome {
        super::nothing_to_do_or(limits.limits(), super::jobs::MACOS)
    }
    fn bandwidth(&mut self, bps: Option<u64>) -> Outcome {
        super::nothing_to_do_or(bps.is_some(), super::bandwidth::MACOS_UNSUPPORTED)
    }
    fn disk_quota(&mut self, bytes: Option<u64>) -> Outcome {
        super::nothing_to_do_or(bytes.is_some(), super::disk_quota::MACOS)
    }
    fn allowed_programs(&mut self, allowed: &[String]) -> Outcome {
        programs::apply(allowed)
    }
}

pub fn restore() {
    super::run(&load());
}

pub(super) fn apply(
    policy: &Policy,
    elevated: bool,
) -> std::collections::BTreeMap<String, Outcome> {
    if !elevated {
        return super::apply(policy, false, &mut super::NoBackend);
    }

    let previous = load();
    let usb = policy.rule::<UsbRule>("usb").filter(|rule| {
        matches!(
            rule.storage_policy.as_str(),
            "allowed" | "blocked" | "whitelist"
        )
    });
    let optical = policy
        .rule::<OpticalRule>("optical")
        .filter(|rule| matches!(rule.policy.as_str(), "allowed" | "blocked"));
    let (current_usb, refused) = super::guard_usb(
        usb.clone()
            .or_else(|| previous.rule("usb"))
            .unwrap_or_default(),
        system_disk_on_usb,
    );
    let current_optical = optical
        .clone()
        .or_else(|| previous.rule("optical"))
        .unwrap_or_default();
    let allowed: Vec<u32> = if current_usb.storage_policy == "whitelist" {
        current_usb
            .whitelist
            .iter()
            .filter_map(|entry| {
                super::usb_id(entry)
                    .map(|(vendor, product)| (u32::from(vendor) << 16) | u32::from(product))
            })
            .collect()
    } else {
        Vec::new()
    };

    let result = unsafe {
        neodesk_macos_resource_rules(
            current_usb.limits(),
            allowed.as_ptr(),
            allowed.len(),
            current_optical.limits(),
        )
    };

    let mut saved = Policy::default();
    for (kind, valid, restricted) in [
        ("usb", usb.is_some(), current_usb.limits()),
        ("optical", optical.is_some(), current_optical.limits()),
    ] {
        if restricted {
            if let Some(rule) = if valid {
                policy.rules.get(kind)
            } else {
                previous.rules.get(kind)
            } {
                saved.rules.insert(kind.to_owned(), rule.clone());
            }
        }
    }
    // Read-only disks and hidden volumes live in this process's Disk
    // Arbitration session: kept for the next service start too
    let disks_limit = policy
        .rule::<super::DisksRule>("disks")
        .map_or(false, |rule| rule.readonly || !super::entries(&rule.hidden_partitions).is_empty());
    if let Some(value) = policy.rules.get("disks").filter(|_| disks_limit) {
        saved.rules.insert("disks".to_owned(), value.clone());
    }
    let saved_ok = result >= 0
        && (saved == previous
            || persist(&saved)
                .map_err(|err| {
                    log::warn!("resource control state could not be saved: {err}");
                })
                .is_ok());
    let mut outcomes = super::apply(policy, true, &mut Checks);
    for (kind, valid, restricted, mask, detail) in [
        (
            "usb",
            usb.is_some(),
            current_usb.limits(),
            1,
            "USB storage mount policy active",
        ),
        (
            "optical",
            optical.is_some(),
            current_optical.limits(),
            2,
            "Optical media mount and eject policy active",
        ),
    ] {
        if !valid {
            continue;
        }
        let outcome = if let Some(refused) = refused.as_ref().filter(|_| kind == "usb") {
            refused.clone()
        } else if result < 0 {
            Outcome::new(NONCOMPLIANT, "Could not start Disk Arbitration enforcement")
        } else if !saved_ok {
            Outcome::new(
                PARTIAL,
                "Could not save the policy for the next service start",
            )
        } else if result & mask != 0 {
            Outcome::new(
                PARTIAL,
                "Some existing media is still mounted or is being ejected",
            )
        } else {
            Outcome::new(COMPLIANT, if restricted { detail } else { "" })
        };
        if policy.rules.contains_key(kind) || outcome.state != COMPLIANT {
            outcomes.insert(kind.to_owned(), outcome);
        }
    }
    outcomes
}
