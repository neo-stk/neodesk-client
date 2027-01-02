//! The disk rule's **Make disks read-only** and **Hidden partitions** on
//! macOS (neo-stk/neodesk#831), through the root service's Disk
//! Arbitration session in macos.mm, which also refuses blocked USB storage:
//!
//! - Read-only: a volume of a removable or external disk (USB, SD card,
//!   removable or ejectable media) is refused as it mounts and mounted again
//!   with `rdonly`; mounted ones are unmounted and mounted that way. The
//!   disk the system runs from and internal disks stay writable.
//! - Hidden: a volume whose mount point is on the list is mounted with
//!   `nobrowse`, which keeps it out of Finder; programs can still open it.
//!
//! Lifting a rule, or the uninstall, mounts those volumes plainly again.
//! A volume that is busy stays as it is, and the report says so.

use std::{ffi::CString, os::raw::c_char, path::Path};

use super::super::{hidden, readonly, Outcome, COMPLIANT, NONCOMPLIANT, PARTIAL, UNSUPPORTED};

extern "C" {
    fn neodesk_macos_volume_rules(
        readonly: i32,
        images: bool,
        hide: *const *const c_char,
        count: usize,
        set_hide: bool,
    ) -> i32;
}

/// The parts macos.mm reports as not done yet.
const READONLY_BUSY: i32 = 4;
const HIDDEN_BUSY: i32 = 8;

/// With this file there (root only, gone at a restart), disk images count
/// as removable disks, so the harness can prove the rule without a USB
/// drive. Never written by the app.
pub const TEST_IMAGES: &str = "/var/run/neodesk-test-disk-images";

fn images() -> bool {
    Path::new(TEST_IMAGES).exists()
}

pub const READONLY_BUSY_DETAIL: &str =
    "Some volumes are busy and stay writable until they are plugged in again";

/// Makes the volumes of removable and external disks read-only, or lifts
/// it. `system_on_usb` tells whether the system runs from a USB disk, which
/// must stay writable.
pub fn readonly(on: bool, system_on_usb: impl Fn() -> Result<bool, String>) -> Outcome {
    let refused = on && system_on_usb().unwrap_or(false);
    let set = on && !refused;
    let result = unsafe {
        neodesk_macos_volume_rules(i32::from(set), images(), std::ptr::null(), 0, false)
    };
    if refused {
        return Outcome::new(UNSUPPORTED, readonly::SYSTEM_DISK_EXTERNAL);
    }
    if result < 0 {
        return Outcome::new(
            NONCOMPLIANT,
            if on {
                "Could not make disks read-only: Disk Arbitration did not start"
            } else {
                "Could not lift read-only disks: Disk Arbitration did not start"
            },
        );
    }
    if result & READONLY_BUSY != 0 {
        return Outcome::new(PARTIAL, READONLY_BUSY_DETAIL);
    }
    Outcome::new(COMPLIANT, if on { readonly::MACOS_DETAIL } else { "" })
}

/// Hides the volumes at the mount points of `entries` from Finder, and
/// shows the ones no longer listed again.
pub fn hidden(entries: &[String]) -> Outcome {
    let plan = hidden::macos(entries);
    let points: Vec<CString> = plan
        .hide
        .iter()
        .filter_map(|point| CString::new(point.as_str()).ok())
        .collect();
    let pointers: Vec<*const c_char> = points.iter().map(|point| point.as_ptr()).collect();
    let result = unsafe {
        neodesk_macos_volume_rules(-1, images(), pointers.as_ptr(), pointers.len(), true)
    };
    if result < 0 {
        return Outcome::new(
            NONCOMPLIANT,
            "Could not hide the volumes: Disk Arbitration did not start",
        );
    }
    let mut detail = Vec::new();
    if !plan.hide.is_empty() {
        detail.push(format!(
            "{} hidden from Finder when mounted, programs can still open them",
            plan.hide.join(", ")
        ));
    }
    let busy = result & HIDDEN_BUSY != 0;
    if busy {
        detail.push("some are busy and stay visible until they are mounted again".to_owned());
    }
    let left_out = hidden::left_out(&plan, "not a volume's mount point under /Volumes");
    if !left_out.is_empty() {
        detail.push(left_out);
    }
    let state = if plan.hide.is_empty() && plan.refused.is_empty() && plan.ignored.is_empty() {
        COMPLIANT
    } else if plan.hide.is_empty() {
        UNSUPPORTED
    } else if plan.refused.is_empty() && plan.ignored.is_empty() && !busy {
        COMPLIANT
    } else {
        PARTIAL
    };
    Outcome::new(state, detail.join(". "))
}
