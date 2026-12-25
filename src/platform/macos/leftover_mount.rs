//! Which mounted volumes are update images that an earlier update of the
//! root service left mounted: the service was ended before it could unmount.
//!
//! This file uses nothing but std, so its tests run on Linux too.

/// Where the updater mounts its images; mktemp fills in the Xs.
pub const MOUNT_TEMPLATE: &str = "/tmp/.rustdeskmount-XXXXXX";

/// Whether the volume at `mounted_on`, mounted by the user `mounted_by`, is
/// one that an update as root mounted: a name [`MOUNT_TEMPLATE`] makes, and
/// root's. The person's own app mounts its images there too while it
/// updates, as the person, and those stay.
pub fn mounted_by_root_update(mounted_on: &str, mounted_by: u32) -> bool {
    // /tmp is a link to /private/tmp, which is what the system reports
    let path = mounted_on.strip_prefix("/private").unwrap_or(mounted_on);
    let fixed = MOUNT_TEMPLATE.trim_end_matches('X');
    mounted_by == 0
        && path.len() == MOUNT_TEMPLATE.len()
        && path
            .strip_prefix(fixed)
            .map_or(false, |random| random.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_mounts_of_an_update_as_root_are_leftovers() {
        for ours in ["/private/tmp/.rustdeskmount-a1B2c3", "/tmp/.rustdeskmount-ZZZZZZ"] {
            assert!(mounted_by_root_update(ours, 0), "{ours}");
            assert!(!mounted_by_root_update(ours, 501), "{ours} of a person");
        }
        for other in [
            "",
            "/",
            "/private/tmp",
            "/Volumes/NeoDesk Desktop",
            "/Volumes/.rustdeskmount-a1B2c3",
            "/private/tmp/.rustdeskmount-",
            "/private/tmp/.rustdeskmount-a1B2c",
            "/private/tmp/.rustdeskmount-a1B2c3d",
            "/private/tmp/.rustdeskmount-a1/2c3",
            "/private/tmp/.rustdeskmount-../../",
            "/private/tmp/.rustdeskmount-a1B2c3/Volume",
            "/private/tmp/x/.rustdeskmount-a1B2c3",
            "/private/private/tmp/.rustdeskmount-a1B2c3",
            "/private/tmp/.rustdeskdownload-a1B2c3",
            "/private/tmp/.neodeskupdate-verified.a1B2c3/mount",
        ] {
            assert!(!mounted_by_root_update(other, 0), "{other}");
        }
    }
}
