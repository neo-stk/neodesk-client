//! The device password the NeoDesk server's console sets (part 3, device
//! passwords from the console).
//!
//! The server keeps the password and hands this device only its salted
//! hash, sealed to the device's key, in the sealed answer to a heartbeat
//! (`device_password`). The server process takes it as its permanent
//! password ([`handle_push`]) and reports what it did in the next
//! heartbeat ([`report`]): applied, refused with a reason, or changed when
//! someone set another permanent password at the device afterwards. The
//! wire format is the server's (neodesk-server
//! crypto/devicevault/password.go); `src/testdata/device-password-v1.json`
//! is its test vector.
//!
//! The viewer side: a desktop app signed in to the server asks the server
//! for the answer to a device's password question when it has no password
//! of its own for the device ([`server_answer`]), so it connects with the
//! console's password without ever holding it.
//!
//! The password belongs to the server that set it ([`Taken::server`]). When
//! the computer moved to another server, the first sealed answer of that one
//! ends it ([`note_answer`]), once the server approved the computer: a server
//! that merely answers changes nothing. A password in the same answer is
//! taken first, so a computer that gets a new one is never without. A
//! password set at the device stays. [`OPTION`] tells the window about it.
//!
//! A server that no administrator allowed sets none (server_rights.rs). One it
//! set earlier stays, so nobody loses a computer, until it is cleared, changed
//! at the device or ended by a move.
//!
//! Nothing here logs the hash or an answer.

use crate::nd_packet;
use hbb_common::{
    base64::{engine::general_purpose::STANDARD, Engine as _},
    config::{self, Config, LocalConfig},
    log,
    sodiumoxide::crypto::{sealedbox, sign},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The capability the heartbeat names.
pub const CAPABILITY: &str = "device_password_v1";

/// The packet format of crypto_box_seal; the other one is nd_packet.rs.
const FORMAT: i64 = 1;

/// How far past a packet's not_after the device's clock may be.
const CLOCK_SLACK_SECS: i64 = 3600;

/// The longest salt the device stores.
const MAX_SALT_LEN: usize = 128;

/// Where the server process keeps what it took last (config::Status).
const STATUS_KEY: &str = "device-password-from-server";

/// The option that tells the window about the console's password: "active"
/// while it is the permanent password, "ended" once a move ended it and
/// until there is another one or the person closed the notice. Nothing goes
/// by it but the texts.
pub const OPTION: &str = "nd-console-password";
const ACTIVE: &str = "active";
const ENDED: &str = "ended";

/// The plaintext of a pushed packet.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Packet {
    pub v: i64,
    pub device_id: String,
    pub op: String,
    #[serde(default)]
    pub salt: String,
    #[serde(default)]
    pub h1: String,
    pub serial: i64,
    pub not_after: i64,
    #[serde(default)]
    pub nonce: String,
}

/// What the device took last and reports.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Taken {
    pub serial: i64,
    /// set or clear
    pub op: String,
    /// applied, refused or changed
    pub state: String,
    #[serde(default)]
    pub reason: String,
    /// The fingerprint of the stored permanent password the console's
    /// password became ([`fingerprint`]), "" after a clear. A refused packet
    /// keeps the one from before: that password stays in force
    #[serde(default)]
    pub fp: String,
    /// The fingerprint of a former server's password that could not be
    /// removed yet ([`end_former`])
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub former_fp: String,
    /// The public key of the server that sent it, "" for one from before the
    /// key was kept ([`mark_server`])
    #[serde(default)]
    pub server: String,
}

impl Taken {
    /// Whether another server than the one with this key sent it.
    pub fn of_former_server(&self, server_key: &str) -> bool {
        let server_key = server_key.trim();
        !self.server.is_empty() && !server_key.is_empty() && self.server != server_key
    }
}

/// Why a packet was not taken, as the report names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    BadPacket,
    Expired,
    /// A serial older than one already taken: no report changes
    Old,
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::BadPacket => "bad_packet",
            Refusal::Expired => "expired",
            Refusal::Old => "old",
        }
    }
}

/// Checks the opened plaintext of a packet for this device: its `format`,
/// its own ID, the clock and a serial higher than `last_serial` (the same
/// serial is taken again without change, see [`handle_push`]).
pub fn check_packet(plain: &[u8], format: i64, device_id: &str, now: i64, last_serial: i64) -> Result<Packet, Refusal> {
    let p: Packet = serde_json::from_slice(plain).map_err(|_| Refusal::BadPacket)?;
    if p.v != format || p.device_id != device_id || p.serial <= 0 {
        return Err(Refusal::BadPacket);
    }
    match p.op.as_str() {
        "set" => {
            if p.salt.is_empty() || p.salt.len() > MAX_SALT_LEN || h1_of(&p).is_none() {
                return Err(Refusal::BadPacket);
            }
        }
        "clear" => {}
        _ => return Err(Refusal::BadPacket),
    }
    if p.serial < last_serial {
        return Err(Refusal::Old);
    }
    if now > p.not_after + CLOCK_SLACK_SECS {
        return Err(Refusal::Expired);
    }
    Ok(p)
}

fn h1_of(p: &Packet) -> Option<[u8; 32]> {
    let raw = STANDARD.decode(p.h1.as_bytes()).ok()?;
    raw.try_into().ok()
}

/// Opens a packet (standard base64 of crypto_box_seal) with the device's
/// Ed25519 key pair as Config::get_key_pair keeps it.
pub fn open_packet(packet_b64: &str, pk: &[u8], sk: &[u8]) -> Option<Vec<u8>> {
    let sealed = STANDARD.decode(packet_b64.as_bytes()).ok()?;
    let pk = sign::PublicKey::from_slice(pk)?;
    let sk = sign::SecretKey::from_slice(sk)?;
    let xpk = sign::to_curve25519_pk(&pk).ok()?;
    let xsk = sign::to_curve25519_sk(&sk).ok()?;
    sealedbox::open(&sealed, &xpk, &xsk).ok()
}

/// The fingerprint of a stored permanent password: SHA-256 of its hash and
/// salt, "" when there is none. A password changed at the device has
/// another one.
pub fn fingerprint(storage: &str, salt: &str) -> String {
    let Some(h1) = config::decode_permanent_password_h1_from_storage(storage) else {
        return String::new();
    };
    let mut h = Sha256::new();
    h.update(h1);
    h.update(salt.as_bytes());
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The stored form of a permanent password given as its salted hash, the
/// one hbb_common's `Config::set_permanent_password` makes for a typed
/// password ("01" and the encrypted "00" + base64 of the hash). The test
/// checks it against hbb_common's own decoder.
pub fn storage_of(h1: &[u8; 32]) -> Option<String> {
    let hashed = format!("00{}", STANDARD.encode(h1));
    let encrypted = hbb_common::password_security::symmetric_crypt(hashed.as_bytes(), true).ok()?;
    Some(format!("01{}", STANDARD.encode(encrypted)))
}

/// Stores the console's password as the permanent password, as
/// `Config::set_permanent_password` would store it typed: only in the
/// process that holds the device's secrets, and not when changing the
/// permanent password is turned off.
fn store(h1: &[u8; 32], salt: &str) -> Result<(), &'static str> {
    if Config::is_disable_change_permanent_password() {
        return Err("locked");
    }
    if !Config::holds_secrets() {
        return Err("not_holder");
    }
    let storage = storage_of(h1).ok_or("store_failed")?;
    Config::set_permanent_password_storage_for_sync(&storage, salt).map_err(|_| "store_failed")?;
    Ok(())
}

fn current_fingerprint() -> String {
    let (storage, salt) = Config::get_local_permanent_password_storage_and_salt();
    fingerprint(&storage, &salt)
}

/// What the device did with a packet, given how storing went. `previous` is
/// what it had taken from this server before.
pub fn taken_after(p: &Packet, stored: Result<String, &'static str>, previous: &Taken) -> Taken {
    let taken = Taken { serial: p.serial, op: p.op.clone(), ..Default::default() };
    match stored {
        Ok(fp) => Taken { state: "applied".into(), fp, ..taken },
        Err(reason) => Taken { state: "refused".into(), reason: reason.into(), fp: previous.fp.clone(), ..taken },
    }
}

/// The report for what was taken, with the stored password's fingerprint
/// now: a console password someone replaced at the device is changed.
pub fn report_of(taken: &Taken, current_fp: &str) -> Taken {
    let mut out = taken.clone();
    if out.op == "set" && out.state == "applied" && out.fp != current_fp {
        out.state = "changed".into();
    }
    out
}

/// Removes the permanent password; a profile that still has it doesn't bring
/// it back.
fn remove_password() -> bool {
    crate::ipc::note_held_secrets();
    Config::set_permanent_password("")
}

/// Whether the console's password is the device's permanent password now,
/// also when the device refused a later packet.
pub fn console_password_in_use(taken: &Taken, current_fp: &str) -> bool {
    !taken.fp.is_empty() && taken.fp == current_fp
}

fn load() -> Option<Taken> {
    let text = config::Status::get(STATUS_KEY);
    if text.is_empty() {
        return None;
    }
    serde_json::from_str(&text).ok()
}

fn save(taken: &Taken) {
    if let Ok(text) = serde_json::to_string(taken) {
        config::Status::set(STATUS_KEY, text);
    }
}

/// Whether the server may set the password: with an administrator's word
/// (server_rights.rs).
fn may_set(withheld: bool) -> Result<(), &'static str> {
    if withheld {
        Err("not_elevated")
    } else {
        Ok(())
    }
}

fn refusal_of_store() -> &'static str {
    if Config::is_disable_change_permanent_password() {
        "locked"
    } else if !Config::holds_secrets() {
        "not_holder"
    } else {
        "store_failed"
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Keeps what a version from before [`Taken::server`] took as the
/// configured server's. For the start of the service, before the settings
/// change.
pub fn mark_server() {
    let server_key = Config::get_option(config::keys::OPTION_KEY).trim().to_owned();
    if let Some(mut taken) = load().filter(|t| t.server.is_empty() && !server_key.is_empty()) {
        taken.server = server_key;
        save(&taken);
    }
}

/// Takes what a sealed heartbeat answer of the configured server, whose key
/// is `server_key`, says about the password: its `device_password` field
/// from inside the envelope, if it has one, and after that the end of a
/// former server's password. `approved` is whether this server approved the
/// computer.
pub fn note_answer(push: Option<&Value>, server_key: &str, approved: bool) {
    let before = current_fingerprint();
    // Whether a caller may already get in with the console password, to tell
    // if this answer changes that
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let let_in_before = console_password_active();
    let former = load().and_then(|taken| {
        if taken.of_former_server(server_key) && (taken.former_fp.is_empty() || taken.fp == before) {
            Some(taken.fp)
        } else {
            Some(taken.former_fp).filter(|fp| !fp.is_empty())
        }
    });
    if former.is_some() && !approved {
        return;
    }
    if let Some(push) = push {
        handle_push(push, server_key);
    }
    if let Some(former_fp) = former {
        end_former(former_fp, server_key);
    }
    publish();
    // On an installed Companion, when this answer changed whether the console
    // password lets a caller in, the way in follows it at once instead of
    // waiting for the next policy read
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if console_password_active() != let_in_before && crate::onboard::is_installed_companion() {
        crate::onboard::companion::apply_connection_options();
    }
    if current_fingerprint() != before {
        pass_password_to_service();
    }
}

/// The root process at the login window writes a changed device password only
/// to the file, so it passes it to the service; the session host, which holds
/// the secrets in memory, syncs its own changes (neo-stk/neodesk#472).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn pass_password_to_service() {
    // Only the installed root login-window server has a separate service to
    // tell. The session host holds the secrets in memory and syncs itself; an
    // uninstalled app runs its server as the person (not root); and NeoDesk
    // Headless is the service itself, with none to reach. Those leave quietly.
    if !(crate::is_server()
        && !Config::secrets_in_memory()
        && crate::platform::is_root()
        && !crate::headless::ENABLED)
    {
        return;
    }
    std::thread::spawn(move || {
        for _ in 0..30 {
            // Read the password on each try, so a change that arrives while the
            // service is away doesn't let an older thread put an old one back.
            let (storage, salt) = Config::get_local_permanent_password_storage_and_salt();
            if crate::ipc::send_device_password_to_service(storage, salt).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        log::warn!("Could not pass the console's device password to the service");
    });
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn pass_password_to_service() {}

/// Ends the password with the fingerprint `former_fp`, when it is still the
/// permanent one, and forgets it. One that can't be removed is tried again with the
/// next answer.
fn end_former(former_fp: String, server_key: &str) {
    if !former_fp.is_empty() && former_fp == current_fingerprint() {
        if !remove_password() {
            log::warn!("The former server's device password could not be removed: {}", refusal_of_store());
            if let Some(taken) = load().filter(|taken| !taken.of_former_server(server_key)) {
                save(&Taken { former_fp, ..taken });
            }
            return;
        }
        log::info!("The computer moved to another server: the device password its former server set was removed");
        Config::set_option(OPTION.to_owned(), ENDED.to_owned());
    }
    match load() {
        Some(taken) if taken.of_former_server(server_key) => config::Status::set(STATUS_KEY, String::new()),
        Some(taken) if !taken.former_fp.is_empty() => save(&Taken { former_fp: String::new(), ..taken }),
        _ => {}
    }
}

/// What [`OPTION`] says next, given what it says.
fn shown_next(shown: &str, active: bool, has_password: bool) -> &'static str {
    if active {
        ACTIVE
    } else if shown == ENDED && !has_password {
        ENDED
    } else {
        ""
    }
}

/// Tells the window how it stands with the console's password.
fn publish() {
    let shown = Config::get_option(OPTION);
    let next = shown_next(&shown, console_password_active(), !current_fingerprint().is_empty());
    if next != shown {
        Config::set_option(OPTION.to_owned(), next.to_owned());
    }
}

/// Takes the `device_password` field of the sealed answer.
fn handle_push(push: &Value, server_key: &str) {
    let Some(packet) = push.get("packet").and_then(Value::as_str) else {
        return;
    };
    // Not answered, so the server sends it again
    if crate::server_rights::undecided() {
        return;
    }
    // Another server's numbers mean nothing to this one
    let previous = load().filter(|taken| !taken.of_former_server(server_key)).unwrap_or_default();
    // Beside a packet of format 1 stands no format
    let format = match push.get("format") {
        None => FORMAT,
        Some(format) => format.as_i64().unwrap_or_default(),
    };
    let opened = if format == FORMAT {
        let (mut sk, pk) = Config::get_key_pair();
        let opened = open_packet(packet, &pk, &sk);
        hbb_common::sodiumoxide::utils::memzero(&mut sk);
        opened
    } else if format == nd_packet::FORMAT as i64 {
        STANDARD
            .decode(packet)
            .ok()
            .and_then(|packet| nd_packet::open_mine(&packet, nd_packet::Use::Password))
    } else {
        log::warn!("The server sent a device password in format {format}, which this app does not know");
        return;
    };
    let Some(mut plain) = opened else {
        log::warn!("The device password from the server does not open with this device's key");
        return;
    };
    let checked = check_packet(&plain, format, &Config::get_id(), now_secs(), previous.serial);
    let serial_seen = serde_json::from_slice::<Value>(&plain)
        .ok()
        .and_then(|v| v.get("serial")?.as_i64())
        .unwrap_or(0);
    hbb_common::sodiumoxide::utils::memzero(&mut plain);
    let p = match checked {
        Ok(p) => p,
        Err(Refusal::Old) => return,
        Err(refusal) => {
            log::warn!("The device password from the server was not taken: {}", refusal.reason());
            if serial_seen > previous.serial {
                save(&Taken {
                    serial: serial_seen,
                    op: String::new(),
                    state: "refused".into(),
                    reason: refusal.reason().into(),
                    server: server_key.trim().to_owned(),
                    ..previous
                });
            }
            return;
        }
    };
    if p.serial == previous.serial && previous.state != "refused" {
        // Taken before; the report says so again
        return;
    }
    let stored = match p.op.as_str() {
        "set" => {
            let h1 = h1_of(&p).unwrap_or_default();
            may_set(crate::server_rights::withheld())
                .and_then(|()| store(&h1, &p.salt))
                .map(|()| current_fingerprint())
        }
        _ => {
            // Only the console's own password goes; one set at the device
            // stays
            let current = current_fingerprint();
            if console_password_in_use(&previous, &current) {
                if remove_password() {
                    Ok(String::new())
                } else {
                    Err(refusal_of_store())
                }
            } else {
                Ok(String::new())
            }
        }
    };
    let taken = Taken {
        server: server_key.trim().to_owned(),
        former_fp: previous.former_fp.clone(),
        ..taken_after(&p, stored, &previous)
    };
    log::info!(
        "Device password from the server, serial {}: {} {}",
        taken.serial,
        taken.state,
        taken.reason
    );
    save(&taken);
}

/// The `device_password` field of the next heartbeat, None before the
/// device took or refused any packet.
pub fn report() -> Option<Value> {
    // A new server hears nothing of the former one's
    let taken = load().filter(|taken| !taken.of_former_server(&Config::get_option(config::keys::OPTION_KEY)))?;
    let now = report_of(&taken, &current_fingerprint());
    if now != taken {
        log::info!("The device password the console set was changed at the device");
        save(&now);
    }
    Some(json!({"serial": now.serial, "state": now.state, "reason": now.reason}))
}

/// Whether the device's permanent password is the one the console set:
/// the Companion then lets a caller in with it.
///
/// Not on a Companion that waits for an administrator's word
/// (onboard waits_for_administrator), where it can only be left of an app that
/// was removed.
pub fn console_password_active() -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::onboard::waits_for_administrator() {
        return false;
    }
    load().map_or(false, |taken| console_password_in_use(&taken, &current_fingerprint()))
}

/// The answer to a device's password question from the console's device
/// password, for a desktop app signed in to the server; None when the app
/// is not signed in, the account may not use it, or the server has none.
pub async fn server_answer(id: &str, salt: &str, challenge: &str) -> Option<Vec<u8>> {
    let token = LocalConfig::get_option("access_token");
    if token.is_empty() || salt.is_empty() || challenge.is_empty() {
        return None;
    }
    let api = crate::common::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    );
    if api.is_empty() {
        return None;
    }
    let url = format!("{}/api/device-password/answer", api.trim_end_matches('/'));
    let body = json!({"id": id, "salt": salt, "challenge": challenge}).to_string();
    let header = format!("Authorization: Bearer {token}");
    let call = crate::common::post_request_with_status(url, body, &header);
    let (status, text) = match hbb_common::tokio::time::timeout(std::time::Duration::from_secs(5), call).await {
        Ok(Ok(answer)) => answer,
        _ => return None,
    };
    if status != 200 {
        return None;
    }
    answer_of(&text)
}

/// The answer bytes of the server's reply, None unless it holds 32 bytes.
pub fn answer_of(text: &str) -> Option<Vec<u8>> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("password_set").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let raw = STANDARD.decode(v.get("answer")?.as_str()?.as_bytes()).ok()?;
    (raw.len() == 32).then_some(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTOR: &str = include_str!("testdata/device-password-v1.json");

    fn field(name: &str) -> String {
        let v: Value = serde_json::from_str(VECTOR).unwrap();
        v[name].as_str().unwrap().to_owned()
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn vector_keys() -> (sign::PublicKey, sign::SecretKey) {
        let seed = sign::Seed::from_slice(&unhex(&field("ed25519_seed_hex"))).unwrap();
        sign::keypair_from_seed(&seed)
    }

    /// The server's vector opens with its key to its plaintext, passes
    /// the checks for its device, and its hash with the salt and challenge
    /// gives the login answer the server would send.
    #[test]
    fn the_servers_vector_opens_and_checks() {
        let (pk, sk) = vector_keys();
        assert_eq!(pk.0.to_vec(), unhex(&field("ed25519_public_hex")));
        let plain = open_packet(&field("packet_base64"), &pk.0, &sk.0).expect("opens");
        assert_eq!(String::from_utf8(plain.clone()).unwrap(), field("plaintext"));
        let p = check_packet(&plain, FORMAT, "123456789", 1795000000, 0).expect("checks");
        assert_eq!(p.op, "set");
        let h1 = h1_of(&p).unwrap();
        let mut hasher = Sha256::new();
        hasher.update(field("password").as_bytes());
        hasher.update(p.salt.as_bytes());
        assert_eq!(hasher.finalize().as_slice(), &h1);
        let mut answer = Sha256::new();
        answer.update(h1);
        answer.update(field("challenge").as_bytes());
        assert_eq!(STANDARD.encode(answer.finalize()), field("login_answer_base64"));
    }

    #[test]
    fn another_key_does_not_open_it() {
        let (pk, sk) = sign::gen_keypair();
        assert!(open_packet(&field("packet_base64"), &pk.0, &sk.0).is_none());
    }

    #[test]
    fn packets_for_another_device_old_or_late_are_refused() {
        let plain = field("plaintext");
        let plain = plain.as_bytes();
        assert_eq!(check_packet(plain, FORMAT, "987654321", 1795000000, 0), Err(Refusal::BadPacket));
        assert_eq!(check_packet(plain, FORMAT, "123456789", 1795000000, 1795000000124), Err(Refusal::Old));
        assert!(check_packet(plain, FORMAT, "123456789", 1795000000, 1795000000123).is_ok());
        assert_eq!(check_packet(plain, FORMAT, "123456789", 1795000600 + 3601, 0), Err(Refusal::Expired));
        assert!(check_packet(plain, FORMAT, "123456789", 1795000600 + 3600, 0).is_ok());
        for bad in [
            r#"{"v":2,"device_id":"123456789","op":"set","salt":"s","h1":"4rGyiGwWFVeoPaZNKCqzq3dAocw4cZhEl7C3ZEJ+OL0=","serial":1,"not_after":9999999999}"#,
            r#"{"v":1,"device_id":"123456789","op":"set","salt":"","h1":"4rGyiGwWFVeoPaZNKCqzq3dAocw4cZhEl7C3ZEJ+OL0=","serial":1,"not_after":9999999999}"#,
            r#"{"v":1,"device_id":"123456789","op":"set","salt":"s","h1":"c2hvcnQ=","serial":1,"not_after":9999999999}"#,
            r#"{"v":1,"device_id":"123456789","op":"wipe","serial":1,"not_after":9999999999}"#,
            r#"{"v":1,"device_id":"123456789","op":"clear","serial":0,"not_after":9999999999}"#,
            "not json",
        ] {
            assert_eq!(check_packet(bad.as_bytes(), FORMAT, "123456789", 1, 0), Err(Refusal::BadPacket), "{bad}");
        }
        let clear = r#"{"v":1,"device_id":"123456789","op":"clear","salt":"","h1":"","serial":5,"not_after":9999999999}"#;
        assert!(check_packet(clear.as_bytes(), FORMAT, "123456789", 1, 0).is_ok());
        // The number inside is the one beside the packet
        assert_eq!(check_packet(clear.as_bytes(), 2, "123456789", 1, 0), Err(Refusal::BadPacket));
        let second = clear.replacen("\"v\":1", "\"v\":2", 1);
        assert!(check_packet(second.as_bytes(), 2, "123456789", 1, 0).is_ok());
    }

    /// A console password stays applied while the stored password is the
    /// one it became, and reads as changed once someone set another one.
    #[test]
    fn a_password_changed_at_the_device_is_reported() {
        let p = Packet { v: 1, device_id: "1".into(), op: "set".into(), salt: "s".into(), h1: String::new(), serial: 7, not_after: 0, nonce: String::new() };
        let taken = taken_after(&p, Ok("fp-console".into()), &Taken::default());
        assert_eq!(report_of(&taken, "fp-console").state, "applied");
        assert!(console_password_in_use(&taken, "fp-console"));
        let changed = report_of(&taken, "fp-other");
        assert_eq!((changed.state.as_str(), changed.serial), ("changed", 7));
        assert!(!console_password_in_use(&taken, "fp-other"));
        let refused = taken_after(&p, Err("locked"), &Taken::default());
        assert_eq!((refused.state.as_str(), refused.reason.as_str()), ("refused", "locked"));
        assert_eq!(report_of(&refused, "anything").state, "refused");
        assert!(!console_password_in_use(&refused, ""));
    }

    /// The sealed field of a heartbeat answer that sets `password`.
    fn push_of(password: &str, serial: i64) -> Value {
        push_until(password, serial, now_secs() + 600)
    }

    fn push_until(password: &str, serial: i64, not_after: i64) -> Value {
        let h1 = STANDARD.encode(config::compute_permanent_password_h1(password, "salt"));
        sealed_push(json!({"op": "set", "salt": "salt", "h1": h1, "serial": serial, "not_after": not_after}))
    }

    /// The sealed field with `packet` for this device.
    fn sealed_push(mut packet: Value) -> Value {
        let (_, pk) = Config::get_key_pair();
        packet["v"] = json!(1);
        packet["device_id"] = json!(Config::get_id());
        let plain = packet.to_string();
        let xpk = sign::to_curve25519_pk(&sign::PublicKey::from_slice(&pk).unwrap()).unwrap();
        json!({"packet": STANDARD.encode(sealedbox::seal(plain.as_bytes(), &xpk))})
    }

    fn fp_of(password: &str) -> String {
        fingerprint(&storage_of(&config::compute_permanent_password_h1(password, "salt")).unwrap(), "salt")
    }

    /// After a move the former server's password ends with the first answer of
    /// a server that approved the computer: a password in that answer takes
    /// its place, whatever number it has, one set at the device stays, and
    /// without either there is none. A server that only answers ends nothing.
    #[test]
    fn a_former_servers_password_ends_with_the_new_servers_answer() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        let start = || {
            Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-a".to_owned());
            config::Status::set(STATUS_KEY, String::new());
            note_answer(Some(&push_of("of-a", 900)), "server-a", true);
            assert_eq!(current_fingerprint(), fp_of("of-a"));
            assert_eq!(Config::get_option(OPTION), "active");
            assert_eq!(report().unwrap()["serial"], 900);
            Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-b".to_owned());
            assert_eq!(report(), None, "the new server hears of the former one's password");
        };

        start();
        note_answer(Some(&push_of("of-b", 1)), "server-b", false);
        assert_eq!(current_fingerprint(), fp_of("of-a"), "a server that didn't approve the computer changed it");
        note_answer(Some(&push_of("of-b", 1)), "server-b", true);
        assert_eq!(current_fingerprint(), fp_of("of-b"));
        assert_eq!(Config::get_option(OPTION), "active");
        assert_eq!(report().unwrap()["state"], "applied");

        start();
        note_answer(None, "server-b", true);
        assert_eq!(current_fingerprint(), "", "the former server's password still lets people in");
        assert_eq!(Config::get_option(OPTION), "ended");
        assert_eq!(report(), None);
        note_answer(None, "server-b", true);
        assert_eq!(Config::get_option(OPTION), "ended", "the notice went by itself");
        assert!(Config::set_permanent_password("my own"));
        note_answer(None, "server-b", true);
        assert_eq!(Config::get_option(OPTION), "");

        start();
        assert!(Config::set_permanent_password("my own"));
        let own = current_fingerprint();
        note_answer(None, "server-b", true);
        assert_eq!(current_fingerprint(), own, "the person's own password went");
        assert_eq!(Config::get_option(OPTION), "");

        // Taken before the server was kept: the configured one's
        start();
        let mut unmarked = load().unwrap();
        unmarked.server = String::new();
        save(&unmarked);
        Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-a".to_owned());
        mark_server();
        assert_eq!(load().unwrap().server, "server-a");
        note_answer(None, "server-a", true);
        assert_eq!(current_fingerprint(), fp_of("of-a"));

        config::Status::set(STATUS_KEY, String::new());
    }

    /// On an installed Companion a console password takes effect at once: the
    /// way in becomes the console password without waiting for a policy read.
    #[test]
    fn an_installed_companion_follows_the_console_password_at_once() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        struct Forget;
        impl Drop for Forget {
            fn drop(&mut self) {
                config::HARD_SETTINGS.write().unwrap().remove("companion");
                config::Status::set(STATUS_KEY, String::new());
            }
        }
        let _forget = Forget;
        config::HARD_SETTINGS.write().unwrap().insert("companion".to_owned(), "Y".to_owned());
        assert!(crate::onboard::is_installed_companion());
        Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-a".to_owned());
        config::Status::set(STATUS_KEY, String::new());
        // Without a console password the Companion waits for the person's click
        Config::set_option("approve-mode".to_owned(), "click".to_owned());
        Config::set_option("verification-method".to_owned(), "use-temporary-password".to_owned());
        note_answer(Some(&push_of("from-console", 5)), "server-a", true);
        assert!(console_password_active());
        assert_eq!(Config::get_option("approve-mode"), "", "a caller gets in without the click");
        assert_eq!(Config::get_option("verification-method"), "use-permanent-password");
        config::Status::set(STATUS_KEY, String::new());
        Config::set_option("approve-mode".to_owned(), String::new());
        Config::set_option("verification-method".to_owned(), String::new());
    }

    /// A full desktop is no Companion: its own way in stays after an answer
    /// that carries a console password, which only a Companion follows.
    #[test]
    fn a_desktop_keeps_its_own_way_in_after_a_console_password() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        assert!(!crate::onboard::is_installed_companion());
        Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-a".to_owned());
        config::Status::set(STATUS_KEY, String::new());
        // The person's own way in
        Config::set_option("approve-mode".to_owned(), "password".to_owned());
        Config::set_option("verification-method".to_owned(), "use-both-passwords".to_owned());
        note_answer(Some(&push_of("from-console", 5)), "server-a", true);
        assert_eq!(Config::get_option("approve-mode"), "password", "the person's way in stays");
        assert_eq!(Config::get_option("verification-method"), "use-both-passwords");
        config::Status::set(STATUS_KEY, String::new());
        Config::set_option("approve-mode".to_owned(), String::new());
        Config::set_option("verification-method".to_owned(), String::new());
    }

    /// Nobody changes the permanent password until the guard goes.
    fn password_locked() -> impl Drop {
        struct Unlock;
        impl Drop for Unlock {
            fn drop(&mut self) {
                config::BUILTIN_SETTINGS.write().unwrap().remove(config::keys::OPTION_DISABLE_CHANGE_PERMANENT_PASSWORD);
            }
        }
        let key = config::keys::OPTION_DISABLE_CHANGE_PERMANENT_PASSWORD.to_owned();
        config::BUILTIN_SETTINGS.write().unwrap().insert(key, "Y".to_owned());
        Unlock
    }

    /// A packet the device refuses leaves the console's password from before
    /// in force, so that one still ends with a clear and with a move, and a
    /// removal that failed is made up for.
    #[test]
    fn the_password_from_before_a_refusal_still_ends() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        let _allowed = crate::server_rights::test_granted(true);
        let clear = |serial: i64| sealed_push(json!({"op": "clear", "serial": serial, "not_after": now_secs() + 600}));
        let start = || {
            Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-a".to_owned());
            config::Status::set(STATUS_KEY, String::new());
            note_answer(Some(&push_of("first", 1)), "server-a", true);
            assert_eq!(current_fingerprint(), fp_of("first"));
        };
        let refuse = |by_lock: bool| {
            if by_lock {
                let _locked = password_locked();
                note_answer(Some(&push_of("second", 2)), "server-a", true);
            } else {
                note_answer(Some(&sealed_push(json!({"op": "clear", "serial": 2, "not_after": 1}))), "server-a", true);
            }
            assert_eq!(report().unwrap()["state"], "refused");
            assert_eq!(current_fingerprint(), fp_of("first"));
            assert!(console_password_active());
        };
        for by_lock in [true, false] {
            start();
            refuse(by_lock);
            note_answer(Some(&clear(3)), "server-a", true);
            assert_eq!(current_fingerprint(), "", "the password outlived its clear");
            assert_eq!(report().unwrap()["state"], "applied");

            start();
            refuse(by_lock);
            Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-b".to_owned());
            note_answer(None, "server-b", true);
            assert_eq!(current_fingerprint(), "", "the password outlived the move");
        }

        // The new server's packet is refused too, and so is the removal
        start();
        Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-b".to_owned());
        {
            let _locked = password_locked();
            note_answer(Some(&push_of("of-b", 1)), "server-b", true);
        }
        assert_eq!(current_fingerprint(), fp_of("first"));
        assert!(!console_password_active(), "the former server's password reads as the new one's");
        assert_eq!(report().unwrap()["state"], "refused");
        note_answer(None, "server-b", true);
        assert_eq!(current_fingerprint(), "", "the former server's password still lets people in");
        assert_eq!(load().unwrap().former_fp, "");

        // One set at the device stays
        start();
        refuse(true);
        assert!(Config::set_permanent_password("my own"));
        let own = current_fingerprint();
        note_answer(Some(&clear(3)), "server-a", true);
        assert_eq!(current_fingerprint(), own);

        config::Status::set(STATUS_KEY, String::new());
    }

    /// A server that no administrator allowed sets no password. One it set
    /// before stays and goes on being the console's. The person's own stays too.
    #[test]
    fn a_server_that_is_not_allowed_sets_no_password_and_an_earlier_one_stays() {
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        Config::set_option(crate::onboard::unattended_off::OPTION.to_owned(), String::new());
        let note = |value: &str| Config::set_option(crate::server_rights::OPTION.to_owned(), value.to_owned());
        let said = || {
            let report = report().unwrap();
            let text = |name: &str| report[name].as_str().unwrap().to_owned();
            (report["serial"].as_i64().unwrap(), text("state"), text("reason"))
        };
        let refused = |serial: i64, reason: &str| (serial, "refused".to_owned(), reason.to_owned());
        for installed in [false, true] {
            let _installed = crate::server_rights::test_installed(installed);
            Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-a".to_owned());
            config::Status::set(STATUS_KEY, String::new());
            let earlier = |serial: i64| {
                let _allowed = crate::server_rights::test_granted(true);
                note_answer(Some(&push_of("of-a", serial)), "server-a", true);
            };
            earlier(5);
            note(crate::server_rights::OPEN);
            let open = crate::server_rights::test_granted(false);
            assert!(!crate::onboard::permanent_password_refused());
            assert_eq!(said(), (5, "applied".to_owned(), String::new()));
            // A newer one is refused, and the one before stays the console's
            let stays = || {
                assert_eq!(current_fingerprint(), fp_of("of-a"));
                assert!(console_password_active());
                assert_eq!(Config::get_option(OPTION), "active");
            };
            note_answer(Some(&push_of("newer", 6)), "server-a", true);
            assert_eq!(said(), refused(6, "not_elevated"));
            stays();
            note_answer(Some(&push_until("late", 7, 1)), "server-a", true);
            assert_eq!(said(), refused(7, "expired"));
            stays();
            // The console still removes it, and so does a move
            let clear = sealed_push(json!({"op": "clear", "serial": 8, "not_after": now_secs() + 600}));
            note_answer(Some(&clear), "server-a", true);
            assert_eq!(current_fingerprint(), "");
            drop(open);
            earlier(9);
            let _open = crate::server_rights::test_granted(false);
            note_answer(Some(&push_of("newer", 10)), "server-a", true);
            stays();
            Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-b".to_owned());
            note_answer(Some(&push_of("of-b", 1)), "server-b", true);
            assert_eq!(current_fingerprint(), "", "a former server's password ends");

            assert!(Config::set_permanent_password("my own"));
            let own = current_fingerprint();
            note_answer(Some(&push_of("of-b", 2)), "server-b", true);
            assert_eq!(said(), refused(2, "not_elevated"));
            assert_eq!(current_fingerprint(), own, "the person's password stays");
            assert!(!console_password_active());
            // Not known yet whether it is allowed: the server sends it again
            if installed {
                note("");
                note_answer(Some(&push_of("of-b", 3)), "server-b", true);
                assert_eq!(said(), refused(2, "not_elevated"));
                note(crate::server_rights::OPEN);
                note_answer(Some(&push_of("of-b", 3)), "server-b", true);
                assert_eq!(said(), refused(3, "not_elevated"));
            }
        }
        config::Status::set(STATUS_KEY, String::new());
    }

    /// The Companion of a setup file's invite takes no password until an
    /// administrator allowed its server, and one that is left of an app from
    /// before lets nobody in as long.
    #[test]
    fn a_password_left_of_an_earlier_install_waits_for_the_administrator() {
        use crate::onboard::companion::set_test_install_file;
        let _turn = crate::ipc::device_key_tests::lock();
        let _files = crate::ipc::device_key_tests::ConfigFilesGuard::new();
        struct Forget;
        impl Drop for Forget {
            fn drop(&mut self) {
                set_test_install_file(None);
                config::HARD_SETTINGS.write().unwrap().remove("companion");
                config::Status::set(STATUS_KEY, String::new());
            }
        }
        Config::set_option(config::keys::OPTION_KEY.to_owned(), "server-a".to_owned());
        config::Status::set(STATUS_KEY, String::new());
        {
            let _allowed = crate::server_rights::test_granted(true);
            note_answer(Some(&push_of("left", 5)), "server-a", true);
        }
        assert!(console_password_active());
        let _forget = Forget;
        config::HARD_SETTINGS.write().unwrap().insert("companion".to_owned(), "Y".to_owned());
        set_test_install_file(Some(crate::onboard::install_file::InstallFile::parse("invited=17")));
        Config::set_option(crate::server_rights::OPTION.to_owned(), crate::server_rights::OPEN.to_owned());
        {
            let _waits = crate::server_rights::test_granted(false);
            assert!(!console_password_active() && crate::onboard::click_only());
            note_answer(Some(&push_of("newer", 6)), "server-a", true);
            assert_eq!(report().unwrap()["reason"], "not_elevated");
            assert!(!console_password_active() && crate::onboard::click_only());
        }
        let _allowed = crate::server_rights::test_granted(true);
        assert!(console_password_active() && !crate::onboard::click_only());
        note_answer(Some(&push_of("newer", 7)), "server-a", true);
        assert_eq!(current_fingerprint(), fp_of("newer"));
    }

    #[test]
    fn the_fingerprint_follows_the_hash_and_the_salt() {
        let h1 = config::compute_permanent_password_h1("pw-1", "salt");
        let storage = storage_of(&h1).unwrap();
        // hbb_common reads back the hash this stored form holds
        assert_eq!(config::decode_permanent_password_h1_from_storage(&storage), Some(h1));
        let a = fingerprint(&storage, "salt");
        assert_eq!(a.len(), 64);
        assert_ne!(a, fingerprint(&storage, "pepper"));
        let other = storage_of(&config::compute_permanent_password_h1("pw-2", "salt")).unwrap();
        assert_ne!(a, fingerprint(&other, "salt"));
        assert_eq!(fingerprint("", "salt"), "");
    }

    #[test]
    fn only_a_32_byte_answer_counts() {
        let good = STANDARD.encode([7u8; 32]);
        assert_eq!(answer_of(&format!(r#"{{"password_set":true,"answer":"{good}"}}"#)), Some(vec![7u8; 32]));
        assert_eq!(answer_of(&format!(r#"{{"password_set":false,"answer":"{good}"}}"#)), None);
        assert_eq!(answer_of(r#"{"password_set":true,"answer":"c2hvcnQ="}"#), None);
        assert_eq!(answer_of("<html>"), None);
    }
}
