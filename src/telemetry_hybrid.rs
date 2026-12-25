//! Heartbeats and API requests sealed in format 2: the hybrid key exchange of
//! hbb_common's `hybrid`, bound to the call it is made for, and an answer
//! sealed to a key made for the one request. The contract is
//! docs/hybrid-encryption.md in the server's repository.

use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    hybrid,
    sha2::{Digest, Sha256},
    sodiumoxide::crypto::{secretbox, sign},
};
use serde_json::{json, Value};

use crate::telemetry::{ROOT_CHANNEL, SERVICE_CHANNEL};

const SERVER_KEY: &str = "neodesk telemetry2 key";
const REQUEST: &str = "neodesk telemetry2 request";
const REQUEST_SIGNED: &str = "neodesk telemetry2 request signed";
/// The same for a request of the root service (root_channel.rs)
const ROOT_REQUEST: &str = "neodesk telemetry2 root request";
const ROOT_REQUEST_SIGNED: &str = "neodesk telemetry2 root request signed";
/// The same for a rule read or report a device's background service seals
/// with the device's key but a count of its own (#1297). The label is part of
/// what is signed, so such a request can't pass for a heartbeat or another
/// channel, nor one of those for this.
const SERVICE_REQUEST: &str = "neodesk telemetry2 service request";
const SERVICE_REQUEST_SIGNED: &str = "neodesk telemetry2 service request signed";
const ANSWER: &str = "neodesk telemetry2 answer";
const ANSWER_SIGNED: &str = "neodesk telemetry2 answer signed";

/// The key comes from a new ciphertext each time and seals one message.
const NONCE: secretbox::Nonce = secretbox::Nonce([0; secretbox::NONCEBYTES]);

/// Which channel a request is sealed on. Each keeps a count of its own on the
/// server, and the channel is part of what is signed, so a request of one
/// never passes for another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    /// The app's own requests, signed with the device's key
    App,
    /// The root service's requests, signed with the service's own key
    /// (root_channel.rs)
    Root,
    /// A device service's rule reads and reports, signed with the device's key
    /// but a count of its own (#1297)
    Service,
}

/// The API call a request is sealed for. It opens only as that one.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    /// In capitals
    pub method: String,
    /// From `/api/` to the end of the query, as it goes over the wire
    pub path: String,
    /// The value of the Authorization header, empty without one
    pub authorization: String,
    /// Which channel it is sealed on
    pub channel: Channel,
}

impl Call {
    pub fn heartbeat() -> Self {
        Self {
            method: "POST".to_owned(),
            path: "/api/heartbeat".to_owned(),
            authorization: String::new(),
            channel: Channel::App,
        }
    }

    /// A request of the root service (docs/root-channel.md)
    pub fn root() -> Self {
        Self {
            channel: Channel::Root,
            ..Self::heartbeat()
        }
    }

    /// The labels of the request's key and of its signature
    fn labels(&self) -> (&'static str, &'static str) {
        match self.channel {
            Channel::App => (REQUEST, REQUEST_SIGNED),
            Channel::Root => (ROOT_REQUEST, ROOT_REQUEST_SIGNED),
            Channel::Service => (SERVICE_REQUEST, SERVICE_REQUEST_SIGNED),
        }
    }

    /// The plaintext `channel` the envelope carries, None for the app's own.
    fn channel_name(&self) -> Option<&'static str> {
        match self.channel {
            Channel::App => None,
            Channel::Root => Some(ROOT_CHANNEL),
            Channel::Service => Some(SERVICE_CHANNEL),
        }
    }
}

/// What opens the answer to a request.
pub struct Reply {
    pub key: hybrid::PrivateKey,
    /// SHA-256 of the server's key the request was sealed to
    pub server_key: [u8; 32],
}

pub fn hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Whether the server signed its hybrid key for `nonce`. `x25519` is the
/// X25519 key as it was published with it.
pub fn server_key_is_signed(
    signature: &[u8],
    nonce: &[u8],
    x25519: &[u8],
    hybrid_key: &[u8],
    server: &sign::PublicKey,
) -> bool {
    let message = hybrid::frame(SERVER_KEY, &[nonce, x25519, hybrid_key]);
    sign::Signature::from_bytes(signature)
        .map_or(false, |signature| sign::verify_detached(&signature, &message, server))
}

/// The envelope of `payload` for the server's hybrid key `server_key`, and
/// what opens the answer to it.
pub fn seal(
    payload: &[u8],
    device_id: &str,
    device_key: &sign::SecretKey,
    sequence: u64,
    server_key: &[u8],
    call: &Call,
) -> Result<(Value, Reply), String> {
    let failed = |err: hbb_common::anyhow::Error| err.to_string();
    let reply = Reply {
        key: hybrid::PrivateKey::generate().map_err(failed)?,
        server_key: hash(server_key),
    };
    let (kem, secret) = hybrid::encapsulate(server_key).map_err(failed)?;
    let (number, authorization) = (sequence.to_le_bytes(), hash(call.authorization.as_bytes()));
    let mut parts: Vec<&[u8]> = vec![
        device_id.as_bytes(),
        &number,
        &reply.server_key,
        call.method.as_bytes(),
        call.path.as_bytes(),
        &authorization,
        &kem,
        reply.key.public_key(),
    ];
    let (label, signed_label) = call.labels();
    let sealed = secretbox::seal(payload, &NONCE, &secret.key(label, &parts).map_err(failed)?);
    parts.push(&sealed);
    let signature = sign::sign_detached(&hybrid::frame(signed_label, &parts), device_key);
    let mut envelope = json!({
        "version": 2,
        "device_id": device_id,
        "sequence": sequence,
        "server_key_id": hex::encode(reply.server_key),
        "kem_ciphertext": STANDARD.encode(&kem),
        "response_key": STANDARD.encode(reply.key.public_key()),
        "ciphertext": STANDARD.encode(&sealed),
        "signature": STANDARD.encode(signature.as_ref()),
    });
    if let Some(channel) = call.channel_name() {
        envelope["channel"] = json!(channel);
    }
    Ok((envelope, reply))
}

/// Opens the answer to the request `reply` belongs to. Its sequence isn't
/// compared with earlier ones: no other answer is sealed to that key.
pub fn open(
    answer: &Value,
    device_id: &str,
    server: &sign::PublicKey,
    reply: &Reply,
) -> Result<Vec<u8>, String> {
    let field = |name: &str| {
        answer
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the sealed answer has no {name}"))
    };
    let decode = |name: &str| {
        STANDARD
            .decode(field(name)?)
            .map_err(|_| format!("the sealed answer's {name} is not base64"))
    };
    let number = |name: &str| answer.get(name).and_then(Value::as_u64);
    if number("version") != Some(2)
        || field("device_id")? != device_id
        || field("server_key_id")? != hex::encode(reply.server_key)
    {
        return Err("the sealed answer is not one to this request".to_owned());
    }
    let sequence = number("sequence").ok_or("the sealed answer has no sequence")?.to_le_bytes();
    let (kem, sealed) = (decode("kem_ciphertext")?, decode("ciphertext")?);
    let mut parts: Vec<&[u8]> = vec![
        device_id.as_bytes(),
        &sequence,
        &reply.server_key,
        &kem,
        reply.key.public_key(),
    ];
    let key_parts = parts.clone();
    parts.push(&sealed);
    let signature = decode("signature")?;
    let signed = sign::Signature::from_bytes(&signature).map_or(false, |signature| {
        sign::verify_detached(&signature, &hybrid::frame(ANSWER_SIGNED, &parts), server)
    });
    if !signed {
        return Err("the sealed answer's signature does not hold".to_owned());
    }
    let key = reply
        .key
        .decapsulate(&kem)
        .and_then(|secret| secret.key(ANSWER, &key_parts))
        .map_err(|err| err.to_string())?;
    secretbox::open(&sealed, &NONCE, &key).map_err(|_| "the sealed answer does not open".to_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn vectors() -> Value {
        serde_json::from_str(include_str!("../libs/hbb_common/src/testdata/hybrid_vectors.json"))
            .unwrap()
    }

    pub fn unhex(value: &Value) -> Vec<u8> {
        hex::decode(value.as_str().unwrap()).unwrap()
    }

    fn bytes(value: &Value) -> Vec<u8> {
        STANDARD.decode(value.as_str().unwrap()).unwrap()
    }

    /// The key pair that signs the layout `label` in the vectors
    pub fn signer(v: &Value, label: &str) -> (sign::PublicKey, sign::SecretKey) {
        let uses = v["uses"].as_array().unwrap();
        let seed = unhex(&uses.iter().find(|u| u["label"] == label).unwrap()["seed"]);
        sign::keypair_from_seed(&sign::Seed::from_slice(&seed).unwrap())
    }

    fn key_of(case: &Value) -> hybrid::PrivateKey {
        let stored = [vec![1], unhex(&case["mlkem_expanded"]), unhex(&case["x25519"])].concat();
        hybrid::PrivateKey::from_stored(&stored).unwrap()
    }

    /// An answer the way the server seals it, to the response key `to`.
    pub fn seal_answer(
        plain: &[u8],
        device_id: &str,
        server_key: &[u8; 32],
        to: &[u8],
        server: &sign::SecretKey,
    ) -> Value {
        let (kem, secret) = hybrid::encapsulate(to).unwrap();
        let sequence = 7u64.to_le_bytes();
        let mut parts: Vec<&[u8]> = vec![device_id.as_bytes(), &sequence, server_key, &kem, to];
        let sealed = secretbox::seal(plain, &NONCE, &secret.key(ANSWER, &parts).unwrap());
        parts.push(&sealed);
        let signature = sign::sign_detached(&hybrid::frame(ANSWER_SIGNED, &parts), server);
        json!({
            "version": 2, "device_id": device_id, "sequence": 7,
            "server_key_id": hex::encode(server_key),
            "kem_ciphertext": STANDARD.encode(&kem),
            "ciphertext": STANDARD.encode(&sealed),
            "signature": STANDARD.encode(signature.as_ref()),
        })
    }

    /// Opens a request the way the server does, for the call it came as.
    fn open_request(
        e: &Value,
        call: &Call,
        device: &sign::PublicKey,
        server: &hybrid::PrivateKey,
    ) -> Option<Vec<u8>> {
        let sequence = e["sequence"].as_u64().unwrap().to_le_bytes();
        let (kem, response, sealed) =
            (bytes(&e["kem_ciphertext"]), bytes(&e["response_key"]), bytes(&e["ciphertext"]));
        let (server_key, authorization) =
            (hash(server.public_key()), hash(call.authorization.as_bytes()));
        assert_eq!(e["server_key_id"], hex::encode(server_key));
        let mut parts: Vec<&[u8]> = vec![
            e["device_id"].as_str().unwrap().as_bytes(),
            &sequence,
            &server_key,
            call.method.as_bytes(),
            call.path.as_bytes(),
            &authorization,
            &kem,
            &response,
        ];
        let (label, signed_label) = call.labels();
        let key = server.decapsulate(&kem).unwrap().key(label, &parts).unwrap();
        parts.push(&sealed);
        let signature = sign::Signature::from_bytes(&bytes(&e["signature"])).unwrap();
        if !sign::verify_detached(&signature, &hybrid::frame(signed_label, &parts), device) {
            return None;
        }
        secretbox::open(&sealed, &NONCE, &key).ok()
    }

    #[test]
    fn a_request_is_the_one_the_server_opens() {
        let v = vectors();
        let (device, device_secret) = signer(&v, REQUEST_SIGNED);
        let server = key_of(&v["kem"][0]);
        for (name, plain) in [
            ("heartbeat", r#"{"id":"123456789","telemetry_schema":1}"#),
            ("api_request", "{}"),
        ] {
            let message = &v["messages"][name];
            let text = |field: &str| message[field].as_str().unwrap().to_owned();
            let call = Call {
                method: text("method"),
                path: text("path"),
                authorization: text("authorization"),
                channel: Channel::App,
            };
            let theirs = &message["body"]["neodesk_envelope"];
            assert_eq!(open_request(theirs, &call, &device, &server).unwrap(), plain.as_bytes());

            let (ours, _) = seal(
                plain.as_bytes(), "123456789", &device_secret, 44, server.public_key(), &call,
            )
            .unwrap();
            assert_eq!(open_request(&ours, &call, &device, &server).unwrap(), plain.as_bytes());
            let names = |e: &Value| e.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
            assert_eq!(names(&ours), names(theirs));
            // As another call it opens for nobody
            for other in [
                Call { method: "DELETE".into(), ..call.clone() },
                Call { path: format!("{}&x=1", call.path), ..call.clone() },
                Call { authorization: "Bearer other".into(), ..call.clone() },
                // The app's request is none of the other channels'
                Call { channel: Channel::Root, ..call.clone() },
                Call { channel: Channel::Service, ..call.clone() },
            ] {
                assert_eq!(open_request(&ours, &other, &device, &server), None, "{other:?}");
            }
        }
        assert_eq!(Call::heartbeat().path, v["messages"]["heartbeat"]["path"]);
    }

    /// A rule read on the service channel (#1297) is signed with the device's
    /// key and carries `channel: "service"`, and opens only as a service call,
    /// not as the app's own.
    #[test]
    fn a_service_request_opens_only_as_the_service_channel() {
        let v = vectors();
        let (device, device_secret) = signer(&v, REQUEST_SIGNED);
        let server = key_of(&v["kem"][0]);
        let call = Call {
            method: "GET".into(),
            path: "/api/nd/resource-policy".into(),
            authorization: "Bearer token".into(),
            channel: Channel::Service,
        };
        let (envelope, _) =
            seal(b"{}", "123456789", &device_secret, 88, server.public_key(), &call).unwrap();
        assert_eq!(envelope["channel"].as_str(), Some("service"));
        assert_eq!(open_request(&envelope, &call, &device, &server).unwrap(), b"{}");
        // The service channel's label keeps it apart from the other channels.
        for other in [Channel::App, Channel::Root] {
            let as_other = Call { channel: other, ..call.clone() };
            assert_eq!(open_request(&envelope, &as_other, &device, &server), None, "{other:?}");
        }
    }

    #[test]
    fn an_answer_opens_only_as_it_was_sealed() {
        let v = vectors();
        let (server, _) = signer(&v, ANSWER_SIGNED);
        let answer = &v["messages"]["answer"]["neodesk_envelope"];
        let server_key = hash(&unhex(&v["kem"][0]["public_key"]));
        let reply = |case: usize| Reply { key: key_of(&v["kem"][case]), server_key };
        assert_eq!(
            open(answer, "123456789", &server, &reply(2)).unwrap(),
            br#"{"min_kx_version":2}"#
        );
        assert!(open(answer, "987654321", &server, &reply(2)).is_err());
        assert!(open(answer, "123456789", &server, &reply(1)).is_err());
        assert!(open(answer, "123456789", &server, &Reply { server_key: [0; 32], ..reply(2) }).is_err());
        let (stranger, _) = signer(&v, REQUEST_SIGNED);
        assert!(open(answer, "123456789", &stranger, &reply(2)).is_err());
        for (name, value) in [("version", json!(1)), ("sequence", json!(1)), ("server_key_id", json!("x"))] {
            let mut changed = answer.clone();
            changed[name] = value;
            assert!(open(&changed, "123456789", &server, &reply(2)).is_err(), "{name}");
        }
    }
}
