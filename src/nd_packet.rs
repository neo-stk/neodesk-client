//! Format 2 of what the NeoDesk server seals for this device: saved sign-ins
//! (server/nd_signin.rs) and device passwords (nd_device_password.rs). It is
//! sealed to a hybrid key of the device, so a recorded packet stays closed to
//! a quantum computer too (docs/hybrid-encryption.md in neodesk, Packets for
//! a device).
//!
//! The process that holds the device's secrets makes the key
//! ([`Config::packet_key`]). Every sealed heartbeat names it by its hash
//! ([`heartbeat_field`]), and the one after a server asked has the key itself.
//! The server goes back to format 1 for an app that names none.

use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::Config,
    hybrid::{PrivateKey, CIPHERTEXT_SIZE},
    sodiumoxide::crypto::secretbox,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};

/// The number of this format, in `v` and beside the packet
pub const FORMAT: u64 = 2;

/// The heartbeat's field that names the key
pub const HEARTBEAT_FIELD: &str = "packet_key";
/// The sealed answer's field that asks for the key itself
pub const WANTED_FIELD: &str = "packet_key_wanted";

/// What a packet is for, which its key is bound to
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    Signin,
    Password,
}

impl Use {
    fn label(self) -> &'static str {
        match self {
            Self::Signin => "neodesk packet2 signin",
            Self::Password => "neodesk packet2 password",
        }
    }
}

/// Opens a packet for this device, None when it is not for it, for another
/// use, or changed. ed25519 is the device's registered public key.
pub fn open(packet: &[u8], used: Use, device_id: &str, ed25519: &[u8], key: &PrivateKey) -> Option<Vec<u8>> {
    if packet.len() < CIPHERTEXT_SIZE + secretbox::MACBYTES {
        return None;
    }
    let (kem, sealed) = packet.split_at(CIPHERTEXT_SIZE);
    let parts = [device_id.as_bytes(), ed25519, key.public_key(), kem];
    let key = key.decapsulate(kem).ok()?.key(used.label(), &parts).ok()?;
    // The key is made for this one message
    secretbox::open(sealed, &secretbox::Nonce([0; secretbox::NONCEBYTES]), &key).ok()
}

/// Opens a packet with this device's keys.
pub fn open_mine(packet: &[u8], used: Use) -> Option<Vec<u8>> {
    let key = Config::packet_key()?;
    open(packet, used, &Config::get_id(), &Config::get_key_pair().1, &key)
}

/// The server asked for the key itself
static WANTED: AtomicBool = AtomicBool::new(false);

/// Notes the sealed answer to a heartbeat.
pub fn note_answer(wanted: Option<&Value>) {
    WANTED.store(wanted == Some(&Value::Bool(true)), Ordering::SeqCst);
}

/// The heartbeat's `packet_key`; None in a process without the key.
pub fn heartbeat_field() -> Option<Value> {
    Some(field(Config::packet_key()?.public_key(), WANTED.load(Ordering::SeqCst)))
}

fn field(public_key: &[u8], whole: bool) -> Value {
    let hash: String = Sha256::digest(public_key).iter().map(|b| format!("{b:02x}")).collect();
    let mut field = json!({"format": FORMAT, "sha256": hash});
    if whole {
        field["public_key"] = json!(STANDARD.encode(public_key));
    }
    field
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use hbb_common::hybrid;

    /// Seals as the server does.
    pub(crate) fn seal(plain: &[u8], used: Use, device_id: &str, ed25519: &[u8], public_key: &[u8]) -> Vec<u8> {
        let (kem, secret) = hybrid::encapsulate(public_key).unwrap();
        let key = secret.key(used.label(), &[device_id.as_bytes(), ed25519, public_key, &kem]).unwrap();
        [kem, secretbox::seal(plain, &secretbox::Nonce([0; secretbox::NONCEBYTES]), &key)].concat()
    }

    /// The server's own bytes: hbb_common has the file the Go code is tested
    /// with.
    #[test]
    fn packets_of_the_shared_vectors_open() {
        let unhex = |value: &Value| hex::decode(value.as_str().unwrap()).unwrap();
        let v: Value =
            serde_json::from_str(include_str!("../libs/hbb_common/src/testdata/hybrid_vectors.json")).unwrap();
        let mut opened = 0;
        for case in v["uses"].as_array().unwrap() {
            let used = match case["label"].as_str().unwrap() {
                "neodesk packet2 signin" => Use::Signin,
                "neodesk packet2 password" => Use::Password,
                _ => continue,
            };
            let kem = v["kem"].as_array().unwrap().iter().find(|kem| kem["name"] == case["kem"]).unwrap();
            let stored = [vec![1], unhex(&kem["mlkem_expanded"]), unhex(&kem["x25519"])].concat();
            let key = PrivateKey::from_stored(&stored).unwrap();
            let part = |i: usize| unhex(&case["parts"][i]["value"]);
            let packet = [part(3), unhex(&case["box"])].concat();
            let id = String::from_utf8(part(0)).unwrap();
            assert_eq!(open(&packet, used, &id, &part(1), &key).unwrap(), unhex(&case["plain"]));
            opened += 1;
        }
        assert_eq!(opened, 2);
    }

    #[test]
    fn a_packet_opens_for_its_use_and_device_only() {
        let key = PrivateKey::generate().unwrap();
        let ed = [3u8; 32];
        let packet = seal(b"{}", Use::Signin, "123456789", &ed, key.public_key());
        assert_eq!(open(&packet, Use::Signin, "123456789", &ed, &key).unwrap(), b"{}");
        assert!(open(&packet, Use::Password, "123456789", &ed, &key).is_none());
        assert!(open(&packet, Use::Signin, "123456780", &ed, &key).is_none());
        assert!(open(&packet, Use::Signin, "123456789", &[4u8; 32], &key).is_none());
        assert!(open(&packet, Use::Signin, "123456789", &ed, &PrivateKey::generate().unwrap()).is_none());
        for at in [0, 1100, 1125, packet.len() - 1] {
            let mut changed = packet.clone();
            changed[at] ^= 1;
            assert!(open(&changed, Use::Signin, "123456789", &ed, &key).is_none(), "byte {at}");
        }
        assert!(open(&packet[..1130], Use::Signin, "123456789", &ed, &key).is_none());
        assert!(open(&[], Use::Signin, "123456789", &ed, &key).is_none());
    }

    #[test]
    fn the_heartbeat_has_the_key_only_when_the_server_asked() {
        let named = field(&[7; 1216], false);
        assert_eq!(named["format"], 2);
        assert_eq!(named["sha256"].as_str().unwrap().len(), 64);
        assert!(named.get("public_key").is_none());
        assert_eq!(field(&[7; 1216], true)["public_key"], STANDARD.encode([7; 1216]));
    }
}
