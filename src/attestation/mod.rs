//! Device verification with the security chip (#1465).
//!
//! Every device already owns one Ed25519 key — the device key — that is its
//! identity for every signed answer. The chip key does not replace it: it
//! vouches for it. At the first attestation the device generates a
//! non-exportable P-256 key inside its security chip (a TPM on Windows and
//! Linux, the Secure Enclave on a Mac) and signs a binding over
//! `(device_id, device_key, chip_pub, nonce)`. The device key is NOT sealed
//! to the chip, so a cleared TPM or a new mainboard costs the device its chip
//! key but not its identity.
//!
//! A binding blob alone proves nothing — a cloned disk carries the same blob.
//! So the server runs a challenge: it sends a fresh nonce, the chip key signs
//! `(device_id, device_key, nonce)`, and the server checks the signature
//! against the stored chip public key. Only a device that still holds the
//! chip key can answer, and the device key in both messages binds every
//! proof to the identity.
//!
//! This module holds the platform-independent parts — the message formats
//! and the binding and challenge signing — behind the [`ChipKey`] trait. A
//! real chip plugs in per platform (`windows`, `macos`, `linux`); a software simulator
//! stands in for the TPM in the tests, so the whole sign/verify path runs in
//! CI on any box with no real chip.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::json;
use std::fmt;

/// The tag that opens a binding message. The server
/// (`api/attestation.go`, `attestBindingMessage`) builds the same bytes.
const BINDING_TAG: &str = "nd-attest-bind-v1";
/// The tag that opens a challenge message (`attestChallengeMessage`).
const CHALLENGE_TAG: &str = "nd-attest-chal-v1";

/// What went wrong talking to the chip. Both of these are "can't say" to the
/// caller — it reports nothing and retries. Whether a machine has no chip at
/// all is decided apart from this, never inferred from an error here: by the
/// TPM Base Services on Windows (`windows::tpm_presence`), by the missing
/// device node on Linux and by the model on a Mac.
#[derive(Debug)]
pub enum ChipError {
    /// The chip could not sign.
    Sign(String),
    /// Can't say — the chip could not be reached or made this time.
    Unavailable(String),
}

impl fmt::Display for ChipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChipError::Sign(m) => write!(f, "chip could not sign: {m}"),
            ChipError::Unavailable(m) => write!(f, "security chip unavailable: {m}"),
        }
    }
}

impl std::error::Error for ChipError {}

/// A security-chip key: a non-exportable P-256 key living in a TPM or the
/// Secure Enclave. The private key never leaves the chip; this trait only
/// exports the public key and asks the chip to sign. Send + Sync so the
/// service's async proof can hold it across awaits.
pub trait ChipKey: Send + Sync {
    /// The public key as an uncompressed SEC1 point (0x04 || X || Y, 65 bytes).
    fn public_sec1(&self) -> Vec<u8>;

    /// Sign `message`: ECDSA over SHA-256(message), returned as the raw
    /// `r || s` (64 bytes), each half padded to 32 bytes.
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, ChipError>;

    /// Which kind of chip this is, as the console shows it: "tpm" or "sep".
    fn kind(&self) -> &'static str;
}

/// The binding a device sends on its attestation report.
#[derive(Debug, Clone)]
pub struct Binding {
    pub chip_kind: &'static str,
    /// The chip public key, uncompressed SEC1.
    pub chip_pub: Vec<u8>,
    /// The device-chosen nonce that went into the binding message.
    pub nonce: String,
    /// The chip's signature over the binding message, raw r||s.
    pub signature: Vec<u8>,
}

/// Build the message a chip key signs to bind itself to a device's Ed25519
/// identity. Must match the server byte-for-byte.
pub fn binding_message(device_id: &str, ed25519_pub: &[u8], chip_pub: &[u8], nonce: &str) -> Vec<u8> {
    format!(
        "{}\n{}\n{}\n{}\n{}",
        BINDING_TAG,
        device_id,
        STANDARD.encode(ed25519_pub),
        STANDARD.encode(chip_pub),
        nonce,
    )
    .into_bytes()
}

/// Build the message a chip key signs to answer a fresh server challenge. It
/// carries the device key, so each proof is bound to the identity, not only
/// the first report.
pub fn challenge_message(device_id: &str, device_key: &[u8], nonce: &str) -> Vec<u8> {
    format!(
        "{}\n{}\n{}\n{}",
        CHALLENGE_TAG,
        device_id,
        STANDARD.encode(device_key),
        nonce,
    )
    .into_bytes()
}

/// A fresh random nonce for a binding, base64 of 32 bytes.
pub fn new_nonce() -> String {
    STANDARD.encode(hbb_common::sodiumoxide::randombytes::randombytes(32))
}

/// Build a binding for this chip and device identity. The device key is used
/// unchanged; it is not sealed to the chip.
pub fn build_binding<C: ChipKey + ?Sized>(
    chip: &C,
    device_id: &str,
    ed25519_pub: &[u8],
) -> Result<Binding, ChipError> {
    let chip_pub = chip.public_sec1();
    let nonce = new_nonce();
    let signature = chip.sign(&binding_message(device_id, ed25519_pub, &chip_pub, &nonce))?;
    Ok(Binding {
        chip_kind: chip.kind(),
        chip_pub,
        nonce,
        signature,
    })
}

/// The `platform_data.attestation` object the attestation report carries. The
/// server reads exactly these fields (`handlePostAttestation`).
pub fn report_attestation<C: ChipKey + ?Sized>(
    chip: &C,
    device_id: &str,
    ed25519_pub: &[u8],
) -> Result<serde_json::Value, ChipError> {
    let b = build_binding(chip, device_id, ed25519_pub)?;
    Ok(json!({
        "chip_kind": b.chip_kind,
        "chip_pub": STANDARD.encode(&b.chip_pub),
        "ed25519_pub": STANDARD.encode(ed25519_pub),
        "binding_nonce": b.nonce,
        "binding_sig": STANDARD.encode(&b.signature),
    }))
}

/// Answer a server challenge: sign the challenge message (bound to the
/// device key) and return the signature as base64, ready for the device
/// API's POST /api/nd/attestation-challenge.
pub fn answer_challenge<C: ChipKey + ?Sized>(
    chip: &C,
    device_id: &str,
    device_key: &[u8],
    nonce: &str,
) -> Result<String, ChipError> {
    let sig = chip.sign(&challenge_message(device_id, device_key, nonce))?;
    Ok(STANDARD.encode(sig))
}

/// What the root service keeps in the file at `path`, or what `make` gives,
/// kept there from now on. Only a missing file is made: one that can't be read
/// or isn't `trusted`, which means root's alone, is an error. A new one would
/// make this computer look like another to the server.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn kept_by_root(
    path: &std::path::Path,
    trusted: impl Fn(&std::path::Path) -> bool,
    make: impl FnOnce() -> Result<Vec<u8>, String>,
) -> Result<Vec<u8>, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let kept = match std::fs::read(path) {
        Ok(kept) => kept,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let made = make()?;
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder).map_err(failed)?;
            }
            crate::response::write_private(path, &made).map_err(failed)?;
            made
        }
        Err(e) => return Err(failed(e)),
    };
    if !trusted(path) {
        return Err(format!("{} is not root's alone", path.display()));
    }
    Ok(kept)
}

/// Whether the Mac with this model identifier (hw.model) surely has no Secure
/// Enclave: an Intel Mac without a T1 or T2 chip. Every later Mac has one, so
/// the list is complete. A model that isn't on it may have one.
#[cfg(any(target_os = "macos", test))]
fn mac_without_enclave(model: &str) -> bool {
    let digits = model.find(|c: char| c.is_ascii_digit());
    let (family, number) = model.split_at(digits.unwrap_or(model.len()));
    let Some(Ok(generation)) = number.split(',').next().map(str::parse::<u32>) else {
        return false;
    };
    match family {
        "MacBook" => generation <= 10,
        "MacBookAir" => generation <= 7,
        // Of the 2016 and 2017 ones only those without a Touch Bar
        "MacBookPro" => generation <= 12 || matches!(number, "13,1" | "14,1"),
        "iMac" => generation <= 19,
        "Macmini" => generation <= 7,
        "MacPro" => generation <= 6,
        _ => false,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use p256::ecdsa::signature::{Signer, Verifier};
    use p256::ecdsa::{Signature, SigningKey, VerifyingKey};

    /// Verify a raw r||s P-256 signature over SHA-256(message), the way the
    /// server does, so a test can check the simulator's own output.
    pub(super) fn verify_sec1(chip_pub_sec1: &[u8], message: &[u8], signature: &[u8]) -> bool {
        let Ok(vk) = VerifyingKey::from_sec1_bytes(chip_pub_sec1) else {
            return false;
        };
        let Ok(sig) = Signature::from_slice(signature) else {
            return false;
        };
        vk.verify(message, &sig).is_ok()
    }

    /// A software P-256 key — the TPM simulator. It implements the same
    /// [`ChipKey`] contract a real chip does, so the binding and challenge
    /// path runs with no hardware. Tests only.
    pub struct SoftChip {
        signing: SigningKey,
        kind: &'static str,
    }

    impl SoftChip {
        pub fn new(kind: &'static str) -> Self {
            loop {
                let bytes = hbb_common::sodiumoxide::randombytes::randombytes(32);
                if let Ok(signing) = SigningKey::from_slice(&bytes) {
                    return Self { signing, kind };
                }
            }
        }
    }

    impl ChipKey for SoftChip {
        fn public_sec1(&self) -> Vec<u8> {
            VerifyingKey::from(&self.signing)
                .to_encoded_point(false)
                .as_bytes()
                .to_vec()
        }

        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, ChipError> {
            let sig: Signature = self.signing.sign(message);
            Ok(sig.to_bytes().to_vec())
        }

        fn kind(&self) -> &'static str {
            self.kind
        }
    }

    const DEVICE_ID: &str = "attest0device1";

    fn identity() -> Vec<u8> {
        // Any 32 bytes stand in for an Ed25519 public key here: the binding
        // only carries it, it is not verified as a key by this module.
        hbb_common::sodiumoxide::randombytes::randombytes(32)
    }

    #[test]
    fn valid_binding_round_trips() {
        let chip = SoftChip::new("tpm");
        let id = identity();
        let b = build_binding(&chip, DEVICE_ID, &id).unwrap();
        assert_eq!(b.chip_pub.len(), 65);
        assert_eq!(b.signature.len(), 64);
        assert!(verify_sec1(
            &b.chip_pub,
            &binding_message(DEVICE_ID, &id, &b.chip_pub, &b.nonce),
            &b.signature,
        ));
    }

    #[test]
    fn wrong_chip_binding_does_not_verify() {
        let chip = SoftChip::new("tpm");
        let other = SoftChip::new("tpm");
        let id = identity();
        let b = build_binding(&chip, DEVICE_ID, &id).unwrap();
        // The binding message names chip's key, but other's signature is on it.
        let msg = binding_message(DEVICE_ID, &id, &b.chip_pub, &b.nonce);
        let bad = other.sign(&msg).unwrap();
        assert!(!verify_sec1(&b.chip_pub, &msg, &bad));
    }

    #[test]
    fn fresh_challenge_answer_verifies() {
        let chip = SoftChip::new("tpm");
        let id = identity();
        let nonce = new_nonce();
        let sig_b64 = answer_challenge(&chip, DEVICE_ID, &id, &nonce).unwrap();
        let sig = STANDARD.decode(sig_b64).unwrap();
        assert!(verify_sec1(
            &chip.public_sec1(),
            &challenge_message(DEVICE_ID, &id, &nonce),
            &sig,
        ));
    }

    #[test]
    fn cloned_device_cannot_answer_challenge() {
        // The clone holds the binding (same chip_pub) but a different chip
        // key, so its challenge answer fails against the bound key.
        let chip = SoftChip::new("tpm");
        let clone = SoftChip::new("tpm");
        let id = identity();
        let nonce = new_nonce();
        let clone_sig = clone.sign(&challenge_message(DEVICE_ID, &id, &nonce)).unwrap();
        assert!(!verify_sec1(
            &chip.public_sec1(),
            &challenge_message(DEVICE_ID, &id, &nonce),
            &clone_sig,
        ));
    }

    #[test]
    fn a_proof_is_bound_to_the_device_key() {
        // The same chip and nonce under a different device key is a different
        // challenge, so a captured answer cannot move to another identity.
        let chip = SoftChip::new("tpm");
        let nonce = new_nonce();
        let sig = STANDARD.decode(answer_challenge(&chip, DEVICE_ID, &identity(), &nonce).unwrap()).unwrap();
        assert!(!verify_sec1(
            &chip.public_sec1(),
            &challenge_message(DEVICE_ID, &identity(), &nonce),
            &sig,
        ));
    }

    #[test]
    fn report_payload_has_the_fields_the_server_reads() {
        let chip = SoftChip::new("tpm");
        let id = identity();
        let payload = report_attestation(&chip, DEVICE_ID, &id).unwrap();
        for field in ["chip_kind", "chip_pub", "ed25519_pub", "binding_nonce", "binding_sig"] {
            assert!(payload.get(field).is_some(), "missing {field}");
        }
        // The server verifies the binding against exactly these fields.
        let chip_pub = STANDARD
            .decode(payload["chip_pub"].as_str().unwrap())
            .unwrap();
        let sig = STANDARD
            .decode(payload["binding_sig"].as_str().unwrap())
            .unwrap();
        let nonce = payload["binding_nonce"].as_str().unwrap();
        assert!(verify_sec1(
            &chip_pub,
            &binding_message(DEVICE_ID, &id, &chip_pub, nonce),
            &sig,
        ));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_kept_secret_is_private_and_never_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let folder = std::env::temp_dir().join(format!("nd-attest-{}", uuid::Uuid::new_v4()));
        let path = folder.join("secret");
        let never = || -> Result<Vec<u8>, String> { panic!("made again") };

        assert!(kept_by_root(&path, |_| true, || Err("busy".into())).is_err());
        assert!(!path.exists(), "a failure leaves nothing behind");
        let made = kept_by_root(&path, |_| true, || Ok(b"first".to_vec()));
        assert_eq!(made, Ok(b"first".to_vec()));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(kept_by_root(&path, |_| true, never), Ok(b"first".to_vec()));
        // One that others may have read is refused, not replaced
        assert!(kept_by_root(&path, |_| false, never).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn only_intel_macs_without_a_t_chip_have_no_enclave() {
        for model in [
            "MacBook10,1",
            "MacBookAir7,2",
            "MacBookPro12,1",
            "MacBookPro14,1",
            "iMac19,1",
            "Macmini7,1",
            "MacPro6,1",
        ] {
            assert!(mac_without_enclave(model), "{model}");
        }
        for model in [
            "MacBookAir8,1",
            "MacBookPro13,2",
            "MacBookPro14,3",
            "MacBookPro15,1",
            "iMacPro1,1",
            "iMac20,1",
            "Macmini8,1",
            "MacPro7,1",
            "Mac14,2",
            "VirtualMac2,1",
            "",
        ] {
            assert!(!mac_without_enclave(model), "{model}");
        }
    }
}
