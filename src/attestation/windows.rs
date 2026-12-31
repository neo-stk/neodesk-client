//! Windows security-chip key via CNG in the Microsoft Platform Crypto
//! Provider (#1465). The key is a P-256 key that lives on the TPM and is
//! non-exportable: the provider keeps the private key inside the chip, so a
//! copied disk cannot carry it and cannot answer the server's challenge.
//!
//! This proves the chip key lives on this TPM. It does NOT prove that Windows
//! is untampered or that the key was in a chip the very first time — the EK
//! certificate and measured boot (PCR quotes) are a later slice.
//!
//! Only compiled on Windows. It needs a real (or virtual) TPM 2.0, so it can
//! be exercised only on hardware; the platform-independent binding and
//! challenge logic in the parent module is what the tests cover.

use super::{ChipError, ChipKey};
use sha2::{Digest, Sha256};
use windows::core::{w, HRESULT, PCWSTR};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{GetSecurityDescriptorLength, PSECURITY_DESCRIPTOR};
use windows::Win32::Security::Cryptography::{
    NCryptCreatePersistedKey, NCryptExportKey, NCryptFinalizeKey, NCryptFreeObject,
    NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty, NCryptSignHash,
    BCRYPT_ECCKEY_BLOB, CERT_KEY_SPEC, NCRYPT_FLAGS, NCRYPT_HANDLE, NCRYPT_KEY_HANDLE,
    NCRYPT_MACHINE_KEY_FLAG, NCRYPT_PROV_HANDLE, NCRYPT_SECURITY_DESCR_PROPERTY,
    NCRYPT_SILENT_FLAG,
};
use windows::Win32::System::TpmBaseServices::{Tbsi_GetDeviceInfo, TBS_SUCCESS, TPM_DEVICE_INFO};

/// The TPM-backed provider that keeps the private key inside the chip.
const PROVIDER: PCWSTR = w!("Microsoft Platform Crypto Provider");
/// A P-256 ECDSA key.
const ALGORITHM: PCWSTR = w!("ECDSA_P256");
/// The persistent name NeoDesk's chip key is stored under.
const KEY_NAME: PCWSTR = w!("NeoDesk Device Attestation P256");
/// The export blob type for a public EC key (BCRYPT_ECCPUBLIC_BLOB).
const ECC_PUBLIC_BLOB: PCWSTR = w!("ECCPUBLICBLOB");
/// The key's rights: the local system and the administrators may use it,
/// nobody else — a protected DACL granting GenericAll to SYSTEM (SY) and the
/// built-in administrators (BA). A signed-in user is not on it.
const KEY_SDDL: PCWSTR = w!("D:P(A;;GA;;;SY)(A;;GA;;;BA)");
/// NTE_BAD_KEYSET: Windows says there is no such key yet. Only this error
/// means "create one"; any other open error is a busy or broken TPM, which
/// the caller treats as "no answer" and retries, so it is never mistaken for
/// a new chip.
const NTE_BAD_KEYSET: HRESULT = HRESULT(0x8009_0016u32 as i32);
/// Set the DACL of a key's security descriptor.
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
/// P-256 coordinates are 32 bytes each.
const COORD_LEN: usize = 32;
/// TBS_E_TPM_NOT_FOUND: the TPM Base Services report no TPM device on this
/// machine. It is not exported by the windows crate, so it is named here.
const TBS_E_TPM_NOT_FOUND: u32 = 0x8028_400F;

/// What the TPM Base Services say about a chip on this machine. This is kept
/// apart from opening the crypto provider: the provider can also fail for a
/// moment at boot or when the TPM is busy, so only TBS decides "surely no
/// chip".
pub enum TpmPresence {
    /// A TPM is there.
    Present,
    /// Surely no TPM: TBS reports the device is not found.
    NotFound,
    /// Can't say — TBS failed for another reason (busy, access, boot).
    Unknown,
}

/// Ask the TPM Base Services whether this machine has a TPM, without opening
/// the crypto provider or touching a key. Only TBS_E_TPM_NOT_FOUND is "surely
/// none"; a success is "present" and any other result is "can't say".
pub fn tpm_presence() -> TpmPresence {
    // TPM_DEVICE_INFO is four u32 fields; zero-init and let TBS fill it. We
    // read only the result code, not the contents.
    let mut info: TPM_DEVICE_INFO = unsafe { core::mem::zeroed() };
    let rc = unsafe {
        Tbsi_GetDeviceInfo(
            core::mem::size_of::<TPM_DEVICE_INFO>() as u32,
            &mut info as *mut TPM_DEVICE_INFO as *mut core::ffi::c_void,
        )
    };
    match rc {
        TBS_SUCCESS => TpmPresence::Present,
        TBS_E_TPM_NOT_FOUND => TpmPresence::NotFound,
        _ => TpmPresence::Unknown,
    }
}

/// A handle to the device's chip key. Opening it creates the key on the TPM
/// on first use.
pub struct TpmChip {
    provider: NCRYPT_PROV_HANDLE,
    key: NCRYPT_KEY_HANDLE,
}

impl TpmChip {
    /// Open the device's chip key, creating a non-exportable P-256 key on the
    /// TPM the first time. An error here means the chip is there but not usable
    /// this moment — the caller retries and never reports "no chip" from it;
    /// whether a chip exists at all is [`tpm_presence`]'s call.
    ///
    /// The key is a MACHINE key: it lives in the service (SYSTEM) store, not
    /// the signed-in user's, so only the background service can use it. Call
    /// this from the service, which runs as SYSTEM.
    pub fn open() -> Result<Self, ChipError> {
        unsafe {
            let mut provider = NCRYPT_PROV_HANDLE::default();
            // Whether a TPM exists at all is tpm_presence's call (TBS), not
            // this provider's: the provider can also fail for a moment at boot
            // or when the TPM is busy. So a failure here is "can't say"
            // (Unavailable) — the caller retries, never reports "no chip".
            NCryptOpenStorageProvider(&mut provider, PROVIDER, 0)
                .map_err(|e| ChipError::Unavailable(format!("open TPM provider: {e}")))?;

            // Reuse the key if it is already on the TPM. Only NTE_BAD_KEYSET
            // (no key yet) leads to creating one; any other open error is a
            // busy or broken TPM, surfaced as "no answer" so it is retried and
            // never mistaken for a new chip (#15).
            let mut key = NCRYPT_KEY_HANDLE::default();
            match NCryptOpenKey(
                provider,
                &mut key,
                KEY_NAME,
                CERT_KEY_SPEC(0),
                NCRYPT_MACHINE_KEY_FLAG | NCRYPT_SILENT_FLAG,
            ) {
                Ok(()) => {}
                Err(e) if e.code() == NTE_BAD_KEYSET => {
                    NCryptCreatePersistedKey(provider, &mut key, ALGORITHM, KEY_NAME, CERT_KEY_SPEC(0), NCRYPT_MACHINE_KEY_FLAG)
                        .map_err(|e| ChipError::Unavailable(format!("create TPM key: {e}")))?;
                    // Lock the key to SYSTEM and administrators before it is
                    // finalized. No NCRYPT_ALLOW_EXPORT: the private key stays
                    // in the chip.
                    set_key_security(key)?;
                    NCryptFinalizeKey(key, NCRYPT_SILENT_FLAG)
                        .map_err(|e| ChipError::Unavailable(format!("finalize TPM key: {e}")))?;
                }
                Err(e) => {
                    return Err(ChipError::Unavailable(format!("open TPM key: {e}")));
                }
            }
            Ok(Self { provider, key })
        }
    }
}

/// Sets a new key's DACL to SYSTEM and administrators only (KEY_SDDL), so the
/// signed-in user cannot use the chip key (#15). Called before finalize.
unsafe fn set_key_security(key: NCRYPT_KEY_HANDLE) -> Result<(), ChipError> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    ConvertStringSecurityDescriptorToSecurityDescriptorW(KEY_SDDL, SDDL_REVISION_1, &mut sd, None)
        .map_err(|e| ChipError::Unavailable(format!("build key DACL: {e}")))?;
    let len = GetSecurityDescriptorLength(sd) as usize;
    let bytes = std::slice::from_raw_parts(sd.0 as *const u8, len);
    let result = NCryptSetProperty(
        NCRYPT_HANDLE(key.0),
        NCRYPT_SECURITY_DESCR_PROPERTY,
        bytes,
        NCRYPT_FLAGS(DACL_SECURITY_INFORMATION),
    )
    .map_err(|e| ChipError::Unavailable(format!("set key DACL: {e}")));
    let _ = LocalFree(Some(HLOCAL(sd.0)));
    result
}

impl Drop for TpmChip {
    fn drop(&mut self) {
        unsafe {
            let _ = NCryptFreeObject(NCRYPT_HANDLE(self.key.0));
            let _ = NCryptFreeObject(NCRYPT_HANDLE(self.provider.0));
        }
    }
}

impl ChipKey for TpmChip {
    fn public_sec1(&self) -> Vec<u8> {
        unsafe {
            // Size the BCRYPT_ECCPUBLIC_BLOB, then export it.
            let mut size = 0u32;
            if NCryptExportKey(self.key, None, ECC_PUBLIC_BLOB, None, None, &mut size, NCRYPT_FLAGS(0)).is_err()
                || size as usize <= std::mem::size_of::<BCRYPT_ECCKEY_BLOB>()
            {
                return Vec::new();
            }
            let mut blob = vec![0u8; size as usize];
            if NCryptExportKey(
                self.key,
                None,
                ECC_PUBLIC_BLOB,
                None,
                Some(&mut blob),
                &mut size,
                NCRYPT_FLAGS(0),
            )
            .is_err()
            {
                return Vec::new();
            }
            // The blob is a BCRYPT_ECCKEY_BLOB header followed by X and Y, each
            // cbKey bytes. Turn it into an uncompressed SEC1 point.
            let header = std::mem::size_of::<BCRYPT_ECCKEY_BLOB>();
            if blob.len() < header + COORD_LEN * 2 {
                return Vec::new();
            }
            let x = &blob[header..header + COORD_LEN];
            let y = &blob[header + COORD_LEN..header + COORD_LEN * 2];
            let mut sec1 = Vec::with_capacity(1 + COORD_LEN * 2);
            sec1.push(4);
            sec1.extend_from_slice(x);
            sec1.extend_from_slice(y);
            sec1
        }
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, ChipError> {
        unsafe {
            let digest = Sha256::digest(message);
            // ECDSA: no padding info. First size the signature, then produce
            // it. NCrypt returns the raw r||s, which is what the server reads.
            let mut size = 0u32;
            NCryptSignHash(self.key, None, &digest, None, &mut size, NCRYPT_FLAGS(0))
                .map_err(|e| ChipError::Sign(format!("size signature: {e}")))?;
            let mut sig = vec![0u8; size as usize];
            NCryptSignHash(self.key, None, &digest, Some(&mut sig), &mut size, NCRYPT_FLAGS(0))
                .map_err(|e| ChipError::Sign(format!("sign hash: {e}")))?;
            sig.truncate(size as usize);
            Ok(sig)
        }
    }

    fn kind(&self) -> &'static str {
        "tpm"
    }
}
