//! macOS security-chip key in the Secure Enclave via Security.framework
//! (#1465). The key is a P-256 key that the Enclave makes and never hands out,
//! so a copied disk cannot answer the server's challenge.
//!
//! Switched off: the caller opens this only with the local option
//! `allow-sep-attestation` set to `Y`. Until then nothing here runs.
//!
//! macOS keeps a permanent Enclave key only in the data protection keychain.
//! The System keychain is a file-based one and can't hold it, and naming it
//! (kSecUseKeychain) together with the Enclave's token makes macOS refuse the
//! call. Apple documents the data protection keychain as out of reach for a
//! launchd daemon and wants a keychain access group in the program's signature,
//! so the background service may get an error here. That is "can't say" to the
//! caller, never "no chip".

use super::{der_to_raw, mac_without_enclave, ChipError, ChipKey};
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    data::CFData,
    dictionary::CFDictionary,
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use hbb_common::libc;
use security_framework::{
    access_control::{ProtectionMode, SecAccessControl},
    key::{Algorithm, SecKey},
};
use security_framework_sys::{
    access_control::kSecAccessControlPrivateKeyUsage,
    base::{errSecItemNotFound, errSecSuccess, SecKeyRef},
    item::{
        kSecAttrAccessControl, kSecAttrIsPermanent, kSecAttrKeyClass, kSecAttrKeyClassPrivate,
        kSecAttrKeySizeInBits, kSecAttrKeyType, kSecAttrKeyTypeECSECPrimeRandom, kSecAttrTokenID,
        kSecAttrTokenIDSecureEnclave, kSecClass, kSecClassKey, kSecPrivateKeyAttrs, kSecReturnRef,
    },
    keychain_item::SecItemCopyMatching,
};

/// The tag the chip key is stored and found under.
const KEY_TAG: &[u8] = b"sk.neode.attest.p256";
/// An uncompressed P-256 point: 0x04 || X || Y.
const POINT_LEN: usize = 65;

#[link(name = "Security", kind = "framework")]
extern "C" {
    // security-framework-sys doesn't have this one.
    static kSecAttrApplicationTag: CFStringRef;
}

/// The device's chip key in the Secure Enclave.
pub struct SepChip {
    key: SecKey,
    public_sec1: Vec<u8>,
}

impl SepChip {
    /// Opens the device's chip key, creating it the first time. `None` means
    /// this Mac surely has no Secure Enclave. An error means the Enclave or
    /// the keychain can't be used right now, so the caller reports nothing and
    /// tries again.
    pub fn open() -> Result<Option<Self>, ChipError> {
        if model().map_or(false, |model| mac_without_enclave(&model)) {
            return Ok(None);
        }
        // Only "there is no such key" leads to a new one (find_key), so a
        // keychain that fails for a moment never costs the device its key.
        let key = match find_key()? {
            Some(key) => key,
            None => create_key()?,
        };
        let public_sec1 = key
            .public_key()
            .and_then(|public| public.external_representation())
            .map(|point| point.bytes().to_vec())
            .filter(|point| point.len() == POINT_LEN && point[0] == 4)
            .ok_or_else(|| ChipError::Unavailable("read the Enclave key's public half".into()))?;
        Ok(Some(Self { key, public_sec1 }))
    }
}

impl ChipKey for SepChip {
    fn public_sec1(&self) -> Vec<u8> {
        self.public_sec1.clone()
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, ChipError> {
        // The Enclave's API hashes the message itself and answers in DER.
        let der = self
            .key
            .create_signature(Algorithm::ECDSASignatureMessageX962SHA256, message)
            .map_err(|e| ChipError::Sign(format!("Secure Enclave: {e}")))?;
        der_to_raw(&der).ok_or_else(|| ChipError::Sign("unexpected signature format".into()))
    }

    fn kind(&self) -> &'static str {
        "sep"
    }
}

/// One of Security.framework's constant strings.
fn constant(name: CFStringRef) -> CFString {
    unsafe { CFString::wrap_under_get_rule(name) }
}

/// Finds the chip key. `None` only when the keychain says there is none.
fn find_key() -> Result<Option<SecKey>, ChipError> {
    // The Enclave's token in the query also sends it to the data protection
    // keychain, where the key is.
    let query: CFDictionary<CFString, CFType> = unsafe {
        CFDictionary::from_CFType_pairs(&[
            (constant(kSecClass), constant(kSecClassKey).as_CFType()),
            (
                constant(kSecAttrKeyClass),
                constant(kSecAttrKeyClassPrivate).as_CFType(),
            ),
            (
                constant(kSecAttrKeyType),
                constant(kSecAttrKeyTypeECSECPrimeRandom).as_CFType(),
            ),
            (
                constant(kSecAttrTokenID),
                constant(kSecAttrTokenIDSecureEnclave).as_CFType(),
            ),
            (
                constant(kSecAttrApplicationTag),
                CFData::from_buffer(KEY_TAG).as_CFType(),
            ),
            (constant(kSecReturnRef), CFBoolean::true_value().as_CFType()),
        ])
    };
    let mut found = std::ptr::null();
    let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut found) };
    if status == errSecItemNotFound {
        return Ok(None);
    }
    if status != errSecSuccess || found.is_null() {
        return Err(ChipError::Unavailable(format!(
            "look for the Enclave key: OSStatus {status}"
        )));
    }
    // One match is the default, so this is the key itself, not a list. It is
    // ours to release.
    Ok(Some(unsafe {
        SecKey::wrap_under_create_rule(found as SecKeyRef)
    }))
}

/// Has the Enclave make the chip key and the keychain keep it.
fn create_key() -> Result<SecKey, ChipError> {
    // Usable by the service before anybody signs in after the first unlock,
    // on this Mac only, and only for signing.
    let access = SecAccessControl::create_with_protection(
        Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly),
        kSecAccessControlPrivateKeyUsage,
    )
    .map_err(|e| ChipError::Unavailable(format!("Enclave key access rules: {e}")))?;
    let attributes: CFDictionary<CFString, CFType> = unsafe {
        let private: CFDictionary<CFString, CFType> = CFDictionary::from_CFType_pairs(&[
            (
                constant(kSecAttrIsPermanent),
                CFBoolean::true_value().as_CFType(),
            ),
            (
                constant(kSecAttrApplicationTag),
                CFData::from_buffer(KEY_TAG).as_CFType(),
            ),
            (constant(kSecAttrAccessControl), access.as_CFType()),
        ]);
        CFDictionary::from_CFType_pairs(&[
            (
                constant(kSecAttrKeyType),
                constant(kSecAttrKeyTypeECSECPrimeRandom).as_CFType(),
            ),
            (
                constant(kSecAttrKeySizeInBits),
                CFNumber::from(256i32).as_CFType(),
            ),
            (
                constant(kSecAttrTokenID),
                constant(kSecAttrTokenIDSecureEnclave).as_CFType(),
            ),
            (constant(kSecPrivateKeyAttrs), private.as_CFType()),
        ])
    };
    SecKey::generate(attributes.to_untyped())
        .map_err(|e| ChipError::Unavailable(format!("create the Enclave key: {e}")))
}

/// The Mac's model identifier, such as "MacBookPro18,3".
fn model() -> Option<String> {
    let mut text = [0u8; 64];
    let mut len = text.len();
    let failed = unsafe {
        libc::sysctlbyname(
            c"hw.model".as_ptr(),
            text.as_mut_ptr() as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0;
    if failed {
        return None;
    }
    let text = text.get(..len)?;
    let end = text.iter().position(|b| *b == 0).unwrap_or(len);
    String::from_utf8(text[..end].to_vec()).ok()
}
