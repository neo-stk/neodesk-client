//! Checking the server's signature on an answer a computer acts on
//! (docs/signed-answers.md). The server signs its resource rules, device
//! policy, recording rule and the answers about a caller with its server
//! key (Ed25519), so whichever process of the app uses one can check it on
//! its own, with the server key from its settings. The app sends a nonce,
//! checks the signature over the bytes it sent and received, and takes no
//! answer the server left unsigned once the server has shown a hybrid key.
//!
//! This file carries the shared test vector
//! (`testdata/signed_answer.json`, the same bytes as the server's
//! `neodesk-server/api/testdata/signed_answer.json`); a change to what is
//! signed breaks every app that is out there, so the vector is checked both
//! sides.

use hbb_common::sodiumoxide::crypto::sign;

/// The header the signature comes in, base64.
pub const SIGNATURE_HEADER: &str = "X-NeoDesk-Signature";
/// The header with the time the server signed, Unix milliseconds, decimal.
pub const SIGNED_AT_HEADER: &str = "X-NeoDesk-Signed-At";

/// The kind of answer, its name in the signature's label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    ResourcePolicy,
    DevicePolicy,
    RecordingRule,
    DlpPolicies,
    UnattendedCaller,
    SessionCaller,
    ShellCaller,
    SupportCaller,
    AttestationChallenge,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::ResourcePolicy => "resource-policy",
            Kind::DevicePolicy => "device-policy",
            Kind::RecordingRule => "recording-rule",
            Kind::DlpPolicies => "dlp-policies",
            Kind::UnattendedCaller => "unattended-caller",
            Kind::SessionCaller => "session-caller",
            Kind::ShellCaller => "shell-caller",
            Kind::SupportCaller => "support-caller",
            Kind::AttestationChallenge => "attestation-challenge",
        }
    }
}

/// One answer and the request it answers, as the signature covers them.
#[derive(Debug, Clone)]
pub struct Answer<'a> {
    pub kind: Kind,
    pub device_id: &'a str,
    /// The 32 nonce bytes the request carried (decoded from what went into
    /// `?nonce=`), not the base64 text.
    pub nonce: &'a [u8],
    /// Milliseconds, from `X-NeoDesk-Signed-At`.
    pub signed_at: u64,
    /// The request's body as it was sent, empty for a GET.
    pub request: &'a [u8],
    pub status: u16,
    /// The answer's body as it was received.
    pub body: &'a [u8],
}

/// Whether `signature` is the server key's over `answer`. The frame is the
/// one of docs/signed-answers.md: `neodesk answer <kind>`, then the server
/// key, device ID, nonce, time, request, status and body. `server_key` is
/// the Ed25519 key from the settings.
pub fn verify(server_key: &sign::PublicKey, answer: &Answer, signature: &[u8]) -> bool {
    let label = format!("neodesk answer {}", answer.kind.label());
    let parts: [&[u8]; 7] = [
        &server_key.0,
        answer.device_id.as_bytes(),
        answer.nonce,
        &answer.signed_at.to_le_bytes(),
        answer.request,
        &(answer.status as u64).to_le_bytes(),
        answer.body,
    ];
    let message = hbb_common::hybrid::frame(&label, &parts);
    sign::Signature::from_bytes(signature)
        .map_or(false, |signature| sign::verify_detached(&signature, &message, server_key))
}

/// What a signature check of an answer came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The signature is there and holds: the answer is the server's.
    Trusted,
    /// No signature: an older server, or one that has shown no hybrid key.
    /// Whether to act on it is up to the caller ([`Verdict::trusts`]).
    Unsigned,
    /// A signature that is there but does not hold: never act on the answer.
    Bad,
}

impl Verdict {
    /// Whether to act on the answer: a held signature always, and an unsigned
    /// one only while the server need not sign (it has shown no hybrid key).
    pub fn trusts(self, must_be_signed: bool) -> bool {
        self == Verdict::Trusted || (self == Verdict::Unsigned && !must_be_signed)
    }
}

/// The server key the settings keep (base64) as a verify key; None when it is
/// empty or not a key.
pub fn server_key(server_key_b64: &str) -> Option<sign::PublicKey> {
    use hbb_common::base64::Engine;
    let bytes = hbb_common::base64::engine::general_purpose::STANDARD
        .decode(server_key_b64.trim())
        .ok()?;
    sign::PublicKey::from_slice(&bytes)
}

/// Checks the server's signature on an answer of [`Kind`], from the two
/// headers, over the request the app sent (`nonce` and `request` body) and the
/// answer it got (`status` and `body`). [`Verdict::Unsigned`] when the answer
/// carries no signature, [`Verdict::Bad`] when it carries one that does not
/// hold.
#[allow(clippy::too_many_arguments)]
pub fn check(
    server_key: &sign::PublicKey,
    kind: Kind,
    device_id: &str,
    nonce: &[u8],
    request: &[u8],
    status: u16,
    signature_b64: &str,
    signed_at: &str,
    body: &[u8],
) -> Verdict {
    if signature_b64.trim().is_empty() {
        return Verdict::Unsigned;
    }
    use hbb_common::base64::Engine;
    let (Ok(signature), Ok(at)) = (
        hbb_common::base64::engine::general_purpose::STANDARD.decode(signature_b64.trim()),
        signed_at.trim().parse::<u64>(),
    ) else {
        return Verdict::Bad;
    };
    let answer = Answer {
        kind,
        device_id,
        nonce,
        signed_at: at,
        request,
        status,
        body,
    };
    if verify(server_key, &answer, &signature) {
        Verdict::Trusted
    } else {
        Verdict::Bad
    }
}

/// Whether an answer of [`Kind`] is the server's to act on: its signature
/// holds, or the server has shown no hybrid key and so need not sign yet.
/// `request` is the exact bytes the app sent (empty for a GET). The server key
/// is the one in the settings.
#[allow(clippy::too_many_arguments)]
pub fn trusted(
    kind: Kind,
    device_id: &str,
    nonce: &[u8],
    request: &[u8],
    status: u16,
    signature: &str,
    signed_at: &str,
    body: &[u8],
) -> bool {
    use hbb_common::config::{keys, Config};
    let must_sign = super::neodesk::server_signs_answers();
    match server_key(&Config::get_option(keys::OPTION_KEY)) {
        Some(key) => {
            let verdict =
                check(&key, kind, device_id, nonce, request, status, signature, signed_at, body);
            if verdict == Verdict::Trusted {
                // This process learns the server signs and asks for a
                // signature from now on, also after a restart.
                super::neodesk::note_server_signs_answers();
            }
            verdict.trusts(must_sign)
        }
        None => !must_sign,
    }
}

/// The two signature headers of a response, empty when they are absent.
pub fn read_signature(response: &reqwest::Response) -> (String, String) {
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    (header(SIGNATURE_HEADER), header(SIGNED_AT_HEADER))
}

/// 32 random bytes and their text for `?nonce=` (base64url without
/// padding). The bytes go into [`Answer::nonce`] for the check.
pub fn nonce() -> ([u8; 32], String) {
    use hbb_common::base64::Engine;
    let mut bytes = [0u8; 32];
    hbb_common::sodiumoxide::randombytes::randombytes_into(&mut bytes);
    let text = hbb_common::base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    (bytes, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::base64::Engine;
    use serde_json::Value;

    fn b64(value: &Value, key: &str) -> Vec<u8> {
        hbb_common::base64::engine::general_purpose::STANDARD
            .decode(value[key].as_str().unwrap())
            .unwrap()
    }

    fn kind_of(name: &str) -> Kind {
        [
            Kind::ResourcePolicy,
            Kind::DevicePolicy,
            Kind::RecordingRule,
            Kind::DlpPolicies,
            Kind::UnattendedCaller,
            Kind::SessionCaller,
            Kind::ShellCaller,
            Kind::SupportCaller,
            Kind::AttestationChallenge,
        ]
        .into_iter()
        .find(|k| k.label() == name)
        .unwrap()
    }

    /// check() and the verdict: a held signature is Trusted and acted on; a
    /// missing one is Unsigned (ignored once the server must sign); a wrong one
    /// is Bad and never acted on.
    #[test]
    fn the_verdict_decides_whether_to_act() {
        use hbb_common::base64::Engine;
        let v: Value = serde_json::from_str(include_str!("testdata/signed_answer.json")).unwrap();
        let key = sign::PublicKey::from_slice(&b64(&v, "server_key")).unwrap();
        let device_id = v["device_id"].as_str().unwrap();
        let nonce = b64(&v, "nonce");
        let at = v["signed_at"].as_u64().unwrap().to_string();
        let a = &v["answers"][3]; // unattended-caller, with a request body
        let kind = kind_of(a["kind"].as_str().unwrap());
        let request = a["request"].as_str().unwrap().as_bytes();
        let status = a["status"].as_u64().unwrap() as u16;
        let body = a["body"].as_str().unwrap().as_bytes();
        let sig = hbb_common::base64::engine::general_purpose::STANDARD.encode(b64(a, "signature"));

        let good = check(&key, kind, device_id, &nonce, request, status, &sig, &at, body);
        assert_eq!(good, Verdict::Trusted);
        assert!(good.trusts(true) && good.trusts(false));

        // No signature: Unsigned, acted on only while the server need not sign
        let none = check(&key, kind, device_id, &nonce, request, status, "", &at, body);
        assert_eq!(none, Verdict::Unsigned);
        assert!(none.trusts(false) && !none.trusts(true));

        // A tampered body, a wrong nonce, a wrong request: Bad, never acted on
        for bad in [
            check(&key, kind, device_id, &nonce, request, status, &sig, &at, b"{}"),
            check(&key, kind, device_id, &[0u8; 32], request, status, &sig, &at, body),
            check(&key, kind, device_id, &nonce, b"{}", status, &sig, &at, body),
            check(&key, kind, device_id, &nonce, request, status, "bad base64 !!", &at, body),
            check(&key, kind, device_id, &nonce, request, status, &sig, "not a number", body),
        ] {
            assert_eq!(bad, Verdict::Bad);
            assert!(!bad.trusts(true) && !bad.trusts(false));
        }
    }

    /// The shared vector (the same file the server records): the server key
    /// verifies every answer, and a wrong device, nonce, status, request or
    /// body does not.
    #[test]
    fn the_shared_vector_verifies() {
        let v: Value =
            serde_json::from_str(include_str!("testdata/signed_answer.json")).unwrap();
        let server_key = sign::PublicKey::from_slice(&b64(&v, "server_key")).unwrap();
        let device_id = v["device_id"].as_str().unwrap();
        let nonce = b64(&v, "nonce");
        let at = v["signed_at"].as_u64().unwrap();
        assert_eq!(v["answers"].as_array().unwrap().len(), 9);
        for a in v["answers"].as_array().unwrap() {
            let kind = kind_of(a["kind"].as_str().unwrap());
            let request = a["request"].as_str().unwrap().as_bytes();
            let status = a["status"].as_u64().unwrap() as u16;
            let body = a["body"].as_str().unwrap().as_bytes();
            let signature = b64(a, "signature");
            let answer = Answer { kind, device_id, nonce: &nonce, signed_at: at, request, status, body };
            assert!(verify(&server_key, &answer, &signature), "{}", kind.label());

            // Any change breaks the check
            let other_device = Answer { device_id: "999999999", ..answer.clone() };
            assert!(!verify(&server_key, &other_device, &signature), "{} other device", kind.label());
            let other_nonce = Answer { nonce: &[7u8; 32], ..answer.clone() };
            assert!(!verify(&server_key, &other_nonce, &signature), "{} other nonce", kind.label());
            let other_status = Answer { status: status ^ 1, ..answer.clone() };
            assert!(!verify(&server_key, &other_status, &signature), "{} other status", kind.label());
            let other_body = Answer { body: b"{}", ..answer.clone() };
            assert!(!verify(&server_key, &other_body, &signature), "{} other body", kind.label());
            if !request.is_empty() {
                let other_request = Answer { request: b"{}", ..answer.clone() };
                assert!(!verify(&server_key, &other_request, &signature), "{} other request", kind.label());
            }
            // Another server's key never verifies
            let (other, _) = sign::gen_keypair();
            assert!(!verify(&other, &answer, &signature), "{} other key", kind.label());
        }
    }

    /// A nonce is 32 bytes and its text decodes back to them.
    #[test]
    fn a_nonce_is_32_bytes_as_text_and_back() {
        let (bytes, text) = nonce();
        assert_eq!(
            hbb_common::base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&text).unwrap(),
            bytes
        );
        assert_ne!(nonce().0, nonce().0);
    }

    /// A signature that is not 64 bytes is refused, not a panic.
    #[test]
    fn a_short_signature_is_refused() {
        let (key, _) = sign::gen_keypair();
        let answer = Answer { kind: Kind::RecordingRule, device_id: "1", nonce: &[0u8; 32], signed_at: 1, request: b"", status: 200, body: b"{}" };
        assert!(!verify(&key, &answer, b"short"));
    }
}
