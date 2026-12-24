//! Trusted devices, version 2 (neodeskapp/neodesk#1298): a caller that was
//! trusted once skips the second factor by proving it holds a key only it
//! has, bound to the device it is for and to the live session, so a recorded
//! login is worth nothing later and a proof can't be carried from one
//! connection to another by someone who sits in between.
//!
//! When the person ticks "Trust this device" after the code was right, the
//! caller makes a fresh key pair for that device, keeps the private half
//! (protected like a saved password) and sends the public half. The device
//! stores the public key. At a later login the caller signs a frame of this
//! session with the private key, and the device checks the signature against
//! the stored public key, so trust rests on that signature over the live
//! session.
//!
//! What is signed ([`Binding`]) carries the device's ID and identity key, the
//! caller's trust key, and both sides' handshake messages of this session.
//! So the key never signs something the other side chose freely, and the
//! proof is tied to this one encrypted connection. It is made only over an
//! encrypted session: both handshake messages are empty otherwise, and the
//! device then asks for the code.
//!
//! This file uses nothing but hbb_common's crypto, so its tests run on their
//! own and on both sides (the caller proves, the device checks).

use hbb_common::sodiumoxide::crypto::sign;

/// The label the proof is signed under, so a signature for this can never
/// pass for anything else.
const DOMAIN: &str = "neodesk trusted device 1";

/// The byte length of a trust public key (Ed25519): what a key the device
/// stores or a caller sends must be, so a stray value can't be kept as a key.
pub const PUBLIC_KEY_LEN: usize = sign::PUBLICKEYBYTES;

/// Everything the proof binds, which both sides of one session hold.
#[derive(Debug, Clone, Copy)]
pub struct Binding<'a> {
    /// The device's ID (the caller logs in to it).
    pub device_id: &'a str,
    /// The device's identity key (its Ed25519 sign public key), so a proof
    /// is worth nothing at another computer that reuses the ID, or after a
    /// reinstall with a new key.
    pub device_identity_key: &'a [u8],
    /// The caller's trust public key, so the proof names the key it is for.
    pub caller_trusted_key: &'a [u8],
    /// The device's handshake message of this session (`SignedId.id`): the
    /// bytes it signed, new every session. Empty for an unencrypted session.
    pub device_handshake: &'a [u8],
    /// The caller's handshake message of this session (its `PublicKey`
    /// reply), so the caller's part of the handshake is signed too. Empty for
    /// an unencrypted session.
    pub caller_handshake: &'a [u8],
}

impl Binding<'_> {
    /// Whether this is an encrypted session (both handshake messages are
    /// there). A proof is made and checked only then.
    fn encrypted(&self) -> bool {
        !self.device_handshake.is_empty() && !self.caller_handshake.is_empty()
    }

    /// The bytes signed: the label and every part, each with its length in
    /// front (hbb_common's frame).
    fn bytes(&self) -> Vec<u8> {
        hbb_common::hybrid::frame(
            DOMAIN,
            &[
                self.device_id.as_bytes(),
                self.device_identity_key,
                self.caller_trusted_key,
                self.device_handshake,
                self.caller_handshake,
            ],
        )
    }
}

/// A fresh trust key pair for one device: (public key to send and store,
/// secret key to keep). The secret key is 64 bytes and holds the public key.
pub fn gen_keypair() -> (Vec<u8>, Vec<u8>) {
    let (pk, sk) = sign::gen_keypair();
    (pk.as_ref().to_vec(), sk.as_ref().to_vec())
}

/// The public key that goes with a stored trust secret key, to send and to
/// find the device's entry. None when the bytes are not a key.
pub fn public_of(trust_secret_key: &[u8]) -> Option<Vec<u8>> {
    sign::SecretKey::from_slice(trust_secret_key).map(|sk| sk.public_key().as_ref().to_vec())
}

/// The caller's proof for this session: a signature over the binding with the
/// trust secret key. None for an unencrypted session or a secret key that is
/// not a key.
pub fn prove(trust_secret_key: &[u8], binding: &Binding) -> Option<Vec<u8>> {
    if !binding.encrypted() {
        return None;
    }
    let sk = sign::SecretKey::from_slice(trust_secret_key)?;
    Some(sign::sign_detached(&binding.bytes(), &sk).as_ref().to_vec())
}

/// Whether `proof` is `trust_public_key`'s signature over this session's
/// binding. A proof made for another session, another device, another caller
/// key or an unencrypted session does not pass; a public key copied without
/// the secret half cannot make one.
pub fn verify(trust_public_key: &[u8], binding: &Binding, proof: &[u8]) -> bool {
    if !binding.encrypted() {
        return false;
    }
    let (Some(pk), Some(signature)) = (
        sign::PublicKey::from_slice(trust_public_key),
        sign::ed25519::Signature::from_bytes(proof).ok(),
    ) else {
        return false;
    };
    sign::verify_detached(&signature, &binding.bytes(), &pk)
}

/// Whether the device drops the second factor for a login: the key the login
/// names (`named_key`) is the one the device stored for that caller
/// (`stored_key`), and the proof holds over this session's binding. A login
/// that names another key, or whose proof is for another session, device or
/// caller, keeps the second factor.
pub fn accepts(stored_key: &[u8], named_key: &[u8], binding: &Binding, proof: &[u8]) -> bool {
    !stored_key.is_empty() && stored_key == named_key && verify(stored_key, binding, proof)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_binding<'a>(
        device_id: &'a str,
        identity: &'a [u8],
        trusted: &'a [u8],
        dh: &'a [u8],
        ch: &'a [u8],
    ) -> Binding<'a> {
        Binding {
            device_id,
            device_identity_key: identity,
            caller_trusted_key: trusted,
            device_handshake: dh,
            caller_handshake: ch,
        }
    }

    const ID: &str = "123456789";
    const IDENTITY: &[u8] = b"the device's identity key";
    const DH: &[u8] = b"the device's handshake message";
    const CH: &[u8] = b"the caller's handshake message";

    #[test]
    fn a_proof_of_this_session_passes_and_a_copied_key_alone_does_not() {
        let (pk, sk) = gen_keypair();
        let b = a_binding(ID, IDENTITY, &pk, DH, CH);
        let proof = prove(&sk, &b).unwrap();
        assert!(verify(&pk, &b, &proof));

        // The public key is not secret; without the secret half nobody can
        // make a proof, so a copied key alone is worth nothing.
        let (_opk, osk) = gen_keypair();
        let forged = prove(&osk, &b).unwrap();
        assert!(!verify(&pk, &b, &forged), "another key's proof");
    }

    #[test]
    fn a_proof_does_not_carry_to_another_session_device_or_caller() {
        let (pk, sk) = gen_keypair();
        let b = a_binding(ID, IDENTITY, &pk, DH, CH);
        let proof = prove(&sk, &b).unwrap();
        // Another session: either handshake message differs
        assert!(!verify(&pk, &a_binding(ID, IDENTITY, &pk, b"other dh", CH), &proof), "device msg");
        assert!(!verify(&pk, &a_binding(ID, IDENTITY, &pk, DH, b"other ch"), &proof), "caller msg");
        // Another device by ID or by identity key (reinstall, another server)
        assert!(!verify(&pk, &a_binding("999999999", IDENTITY, &pk, DH, CH), &proof), "device id");
        assert!(!verify(&pk, &a_binding(ID, b"another identity key", &pk, DH, CH), &proof), "identity");
        // The right session still passes
        assert!(verify(&pk, &b, &proof));
    }

    #[test]
    fn nothing_is_made_or_taken_over_an_unencrypted_session() {
        let (pk, sk) = gen_keypair();
        // A handshake message is empty when the session is not encrypted
        let no_device = a_binding(ID, IDENTITY, &pk, b"", CH);
        let no_caller = a_binding(ID, IDENTITY, &pk, DH, b"");
        assert!(prove(&sk, &no_device).is_none());
        assert!(prove(&sk, &no_caller).is_none());
        // Even a proof made for the encrypted session is refused when checked
        // as if unencrypted
        let proof = prove(&sk, &a_binding(ID, IDENTITY, &pk, DH, CH)).unwrap();
        assert!(!verify(&pk, &no_device, &proof));
        assert!(!verify(&pk, &no_caller, &proof));
    }

    /// The device side: a login the caller trusted itself for skips the second
    /// factor over this session, and a replay, a login naming another key, or
    /// one with no stored key (a removed or never-trusted entry) does not — "a
    /// normal second sign-in without the code works", and the negatives.
    #[test]
    fn a_trusted_login_skips_the_second_factor_and_the_negatives_do_not() {
        let (pk, sk) = gen_keypair();
        let this = a_binding(ID, IDENTITY, &pk, DH, CH);
        let proof = prove(&sk, &this).unwrap();

        // Normal second sign-in: the stored key, the login's key and the proof
        // all match this session
        assert!(accepts(&pk, &pk, &this, &proof), "a trusted login skips 2FA");

        // A replay from another session (the device signs a new DH each time)
        let other_session = a_binding(ID, IDENTITY, &pk, b"a later session", CH);
        assert!(!accepts(&pk, &pk, &other_session, &proof), "a replay is refused");

        // The login names a key the device did not store
        let (other_pk, _) = gen_keypair();
        assert!(!accepts(&pk, &other_pk, &this, &proof), "another named key is refused");

        // No stored key for this caller (a removed or never-trusted entry)
        assert!(!accepts(b"", &pk, &this, &proof), "no stored key is refused");

        // An empty proof
        assert!(!accepts(&pk, &pk, &this, b""), "an empty proof is refused");
    }

    #[test]
    fn a_short_or_empty_key_or_proof_is_refused_not_a_panic() {
        let (pk, sk) = gen_keypair();
        let b = a_binding(ID, IDENTITY, &pk, DH, CH);
        let proof = prove(&sk, &b).unwrap();
        assert!(!verify(b"", &b, &proof));
        assert!(!verify(&[0u8; 10], &b, &proof));
        assert!(!verify(&pk, &b, b""));
        assert!(!verify(&pk, &b, b"short"));
        assert!(prove(b"not a secret key", &b).is_none());
    }
}
