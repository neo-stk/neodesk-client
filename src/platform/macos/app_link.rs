//! An app in /Applications that is a link: macOS names its programs by where
//! the link leads, such as a folder on another disk.

use super::{renamed_bundle, service_copy};
use std::path::{Path, PathBuf};

/// The installed app: the one in /Applications, which the signed-in person
/// runs, the copy that runs as root (service_copy.rs), and where a link in
/// /Applications leads.
pub fn installed_bundles(app: &str) -> Vec<PathBuf> {
    let listed = PathBuf::from(renamed_bundle::bundle_of(app));
    let copy = service_copy::bundle(Path::new(service_copy::LIBRARY), app);
    let linked = service_copy::leads_to(&listed, &open_to_others);
    [listed, copy].into_iter().chain(linked).collect()
}

/// Whether a folder's owner and mode say nothing about who can change it: it
/// has an access list that allows somebody something, or its disk ignores
/// owners.
fn open_to_others(path: &Path) -> bool {
    use hbb_common::libc::{self, c_char, c_int, c_void};
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    extern "C" {
        fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, which: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }
    const ACL_TYPE_EXTENDED: c_int = 0x100;
    const ACL_FIRST_ENTRY: c_int = 0;
    const ACL_NEXT_ENTRY: c_int = -1;
    const ACL_EXTENDED_DENY: c_int = 2;

    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    unsafe {
        let mut disk: libc::statfs = std::mem::zeroed();
        if libc::statfs(name.as_ptr(), &mut disk) != 0 || disk.f_flags & libc::MNT_IGNORE_OWNERSHIP as u32 != 0 {
            return true;
        }
        let acl = acl_get_link_np(name.as_ptr(), ACL_TYPE_EXTENDED);
        if acl.is_null() {
            // Without a list that is ENOENT
            return std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT);
        }
        let mut entry = std::ptr::null_mut();
        let mut which = ACL_FIRST_ENTRY;
        let mut allows = false;
        while !allows && acl_get_entry(acl, which, &mut entry) == 0 {
            let mut tag = 0;
            allows = acl_get_tag_type(entry, &mut tag) != 0 || tag != ACL_EXTENDED_DENY;
            which = ACL_NEXT_ENTRY;
        }
        acl_free(acl);
        allows
    }
}
