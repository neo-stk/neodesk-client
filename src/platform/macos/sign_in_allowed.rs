//! Whether macOS lets an account sign in, asked of its directory service. That
//! knows every way to shut an account out: `pwpolicy -disableuser` and a
//! management profile leave nothing in the account's own record, an account
//! can expire by a policy, and `;DisabledUser;` is the old mark.
//!
//! Std only, so the check on a Mac (neodesk-client-test, part mac-signed-out)
//! runs this very file.

use std::{ffi::c_void, ptr::null};

type Ref = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithBytes(allocator: Ref, bytes: *const u8, length: isize, encoding: u32, external: u8) -> Ref;
    fn CFErrorGetCode(error: Ref) -> isize;
    fn CFRelease(object: Ref);
}

#[link(name = "OpenDirectory", kind = "framework")]
extern "C" {
    static kODRecordTypeUsers: Ref;
    fn ODNodeCreateWithNodeType(allocator: Ref, session: Ref, kind: u32, error: *mut Ref) -> Ref;
    fn ODNodeCopyRecord(node: Ref, kind: Ref, name: Ref, attributes: Ref, error: *mut Ref) -> Ref;
    fn ODRecordAuthenticationAllowed(record: Ref, error: *mut Ref) -> bool;
}

const UTF8: u32 = 0x0800_0100;
/// The directories the login window asks too, the Mac's own among them.
const NODE_TYPE_AUTHENTICATION: u32 = 0x2201;

/// An object this file has to release.
struct Owned(Ref);

impl Owned {
    /// None for null, which must not become an `Owned`: that would release it.
    fn new(object: Ref) -> Option<Self> {
        if object.is_null() {
            return None;
        }
        Some(Self(object))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: it came from a Create or Copy function and isn't null
        unsafe { CFRelease(self.0) }
    }
}

/// Err when macOS lets nobody sign in as the account, and when it can't be
/// asked. The text is for the log.
pub fn sign_in_allowed(name: &str) -> Result<(), String> {
    let refused = |what: &str, error: Ref| match Owned::new(error) {
        // SAFETY: a CFError that the call before returned
        Some(error) => format!("{what} (code {})", unsafe { CFErrorGetCode(error.0) }),
        None => what.to_owned(),
    };
    // SAFETY: every object is one the call before returned, is checked for null
    // and lives until the end of the function; null is each default
    unsafe {
        let name = Owned::new(CFStringCreateWithBytes(null(), name.as_ptr(), name.len() as isize, UTF8, 0))
            .ok_or("the name can't be read")?;
        let mut error = null();
        let node = Owned::new(ODNodeCreateWithNodeType(null(), null(), NODE_TYPE_AUTHENTICATION, &mut error))
            .ok_or_else(|| refused("the directory service doesn't answer", error))?;
        let mut error = null();
        let record = Owned::new(ODNodeCopyRecord(node.0, kODRecordTypeUsers, name.0, null(), &mut error))
            .ok_or_else(|| refused("the directory service doesn't find it", error))?;
        let mut error = null();
        if !ODRecordAuthenticationAllowed(record.0, &mut error) {
            return Err(refused("the directory service doesn't allow it", error));
        }
        Owned::new(error);
    }
    Ok(())
}
