//! The members of the response actions as the server sends them
//! (docs/response-actions.md, the wire format's sections 3 to 5), read and
//! checked. Nothing here touches the computer: the tests reach every rule
//! alone.

use std::net::IpAddr;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Map, Value};

pub const END_SESSIONS: &str = "response.end_sessions";
pub const LOCK_SCREEN: &str = "response.lock_screen";
pub const MESSAGE: &str = "response.message";

/// Whether `name` is one of the one-shot response commands.
pub fn is_command(name: &str) -> bool {
    matches!(name, END_SESSIONS | LOCK_SCREEN | MESSAGE)
}

/// Refusal codes of section 4.3 the device sends.
pub mod code {
    pub const INVALID_COMMAND: &str = "invalid_command";
    pub const WRONG_DEVICE: &str = "wrong_device";
    pub const WRONG_KEY: &str = "wrong_key";
    pub const EXPIRED: &str = "expired";
    pub const UNSUPPORTED_OS: &str = "unsupported_os";
    pub const NOT_ELEVATED: &str = "not_elevated";
    pub const NO_USER_SESSION: &str = "no_user_session";
    pub const BUSY: &str = "busy";
    pub const FAILED: &str = "failed";
    /// A lock whose screen no running locker reports the state of: shown as
    /// "not known", never "failed" (docs/response-actions.md).
    pub const LOCK_UNCONFIRMED: &str = "lock_unconfirmed";
    pub const NOT_CONFIRMED: &str = "not_confirmed";
    pub const SERVER_UNRESOLVED: &str = "server_unresolved";
    pub const FIREWALL_UNAVAILABLE: &str = "firewall_unavailable";
}

/// A time as the wire format writes it: RFC 3339 in UTC with milliseconds.
pub fn format_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A time of the wire format; None for anything else than RFC 3339 UTC
/// with milliseconds ("2026-12-07T10:15:00.000Z").
pub fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    let b = text.as_bytes();
    if b.len() != 24 || b[10] != b'T' || b[19] != b'.' || b[23] != b'Z' {
        return None;
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Plain text of at most `max` characters without control characters;
/// with `newlines`, `\n` is allowed.
fn plain_text(text: &str, min: usize, max: usize, newlines: bool) -> bool {
    let count = text.chars().count();
    (min..=max).contains(&count)
        && text
            .chars()
            .all(|c| !c.is_control() || (newlines && c == '\n'))
}

/// Whether `c` is a Unicode format character (general category Cf): bidi
/// overrides and isolates, zero-width characters, the byte order mark,
/// tags. A message refuses them as it refuses control characters.
pub fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2
        | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// The members every one-shot command and the lasting state carry
/// (section 3), checked against the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Common {
    pub action_id: String,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub server_time: DateTime<Utc>,
    pub it_name: String,
}

/// Who the device is, as the commands name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Me {
    pub device_id: String,
    pub key_fp: String,
}

/// The device's key fingerprint (section 3.5): SHA-256 in lower-case hex
/// of "neodesk-response-key-v1:" and the standard base64 of its 32-byte
/// Ed25519 public signing key.
pub fn key_fingerprint(public_key: &[u8]) -> String {
    use hbb_common::base64::{engine::general_purpose::STANDARD, Engine as _};
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"neodesk-response-key-v1:");
    hasher.update(STANDARD.encode(public_key).as_bytes());
    hex::encode(hasher.finalize())
}

fn str_of<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// The command's `args` checked as section 3 says, in this order: shape,
/// `v`, device, key, then expiry by the server's time. `elapsed_ms` is how
/// long ago the answer arrived on the device's monotonic clock. Err is the
/// refusal code.
pub fn check_common(
    args: &Value,
    command_expires_at: Option<&str>,
    me: &Me,
    elapsed_ms: i64,
) -> Result<Common, &'static str> {
    // The member a command breaks goes to the log by its name, never its
    // value
    let invalid = |member: &str| {
        hbb_common::log::warn!("response: a command was refused invalid_command at its member {member}");
        code::INVALID_COMMAND
    };
    let args = args.as_object().ok_or_else(|| invalid("args"))?;
    if args.get("v").and_then(Value::as_i64) != Some(1) {
        return Err(invalid("v"));
    }
    let action_id = str_of(args, "action_id").ok_or_else(|| invalid("action_id"))?;
    if !is_lower_hex(action_id, 32) {
        return Err(invalid("action_id"));
    }
    let device_id = str_of(args, "device_id").ok_or_else(|| invalid("device_id"))?;
    let key_fp = str_of(args, "key_fp").ok_or_else(|| invalid("key_fp"))?;
    let time = |key: &str| str_of(args, key).and_then(parse_time).ok_or_else(|| invalid(key));
    let issued_at = time("issued_at")?;
    let expires_at = time("expires_at")?;
    let server_time = time("server_time")?;
    // The command's own expires_at must say the same, to the second: the
    // server stores it rounded, and the sealed args' value is the one that
    // counts. A form other than the wire format's isn't compared.
    if let Some(outer) = command_expires_at.and_then(parse_time) {
        if (outer - expires_at).num_milliseconds().abs() >= 1000 {
            return Err(invalid("expires_at of the command"));
        }
    }
    let it_name = match args.get("it_name") {
        None | Some(Value::Null) => "",
        Some(Value::String(name)) if plain_text(name, 0, 64, false) && !name.chars().any(is_format_char) => {
            name.as_str()
        }
        _ => return Err(invalid("it_name")),
    };
    if device_id != me.device_id {
        return Err(code::WRONG_DEVICE);
    }
    if key_fp != me.key_fp {
        return Err(code::WRONG_KEY);
    }
    // The server's clock now: its time in the answer plus what passed on
    // the device since; the device's wall clock never decides
    let server_now = server_time + chrono::Duration::milliseconds(elapsed_ms.max(0));
    if server_now >= expires_at {
        return Err(code::EXPIRED);
    }
    Ok(Common {
        action_id: action_id.to_owned(),
        issued_at,
        expires_at,
        server_time,
        it_name: it_name.to_owned(),
    })
}

/// `response.message`'s own members (section 3.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageArgs {
    pub title: String,
    pub text: String,
    pub wait_seconds: u64,
}

pub fn check_message(args: &Value) -> Result<MessageArgs, &'static str> {
    let title = args.get("title").and_then(Value::as_str).unwrap_or("");
    let text = args.get("text").and_then(Value::as_str).unwrap_or("");
    if !plain_text(title, 1, 80, false)
        || !plain_text(text, 1, 2000, true)
        || title.chars().chain(text.chars()).any(is_format_char)
    {
        return Err(code::INVALID_COMMAND);
    }
    let wait_seconds = match args.get("wait_seconds") {
        None | Some(Value::Null) => 3600,
        Some(value) => match value.as_u64() {
            Some(wait) if (60..=86400).contains(&wait) => wait,
            _ => return Err(code::INVALID_COMMAND),
        },
    };
    Ok(MessageArgs {
        title: title.to_owned(),
        text: text.to_owned(),
        wait_seconds,
    })
}

/// A telemetry result of a one-shot command (section 4).
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// "ok", "rejected", "error", "running" or "timeout".
    pub status: &'static str,
    /// "done", "refused", "failed" or "" (running).
    pub outcome: &'static str,
    pub code: String,
    pub message: String,
    pub data: Value,
}

impl Outcome {
    pub fn done(data: Value) -> Self {
        Self { status: "ok", outcome: "done", code: String::new(), message: String::new(), data }
    }

    pub fn refused(code: &str) -> Self {
        Self { status: "rejected", outcome: "refused", code: code.to_owned(), message: String::new(), data: json!({}) }
    }

    /// `message` goes to the console: short, English, no paths or secrets.
    pub fn failed(code: &str, message: &str) -> Self {
        Self {
            status: "error",
            outcome: "failed",
            code: code.to_owned(),
            message: message.chars().take(200).collect(),
            data: json!({}),
        }
    }

    pub fn running(data: Value) -> Self {
        Self { status: "running", outcome: "", code: String::new(), message: String::new(), data }
    }

    pub fn timeout(data: Value) -> Self {
        Self {
            status: "timeout",
            outcome: "failed",
            code: code::NOT_CONFIRMED.to_owned(),
            message: String::new(),
            data,
        }
    }

    pub fn is_final(&self) -> bool {
        self.status != "running"
    }

    /// The entry of the heartbeat's telemetry `results`.
    pub fn entry(&self, id: i64, action_id: &str) -> Value {
        json!({
            "id": id,
            "status": self.status,
            "result": {
                "v": 1,
                "action_id": action_id,
                "outcome": self.outcome,
                "code": self.code,
                "message": self.message,
                "data": self.data,
            }
        })
    }

    pub fn to_json(&self) -> Value {
        json!({"status": self.status, "outcome": self.outcome, "code": self.code,
            "message": self.message, "data": self.data})
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let pick = |s: &str, known: &[&'static str]| known.iter().copied().find(|k| *k == s);
        Some(Self {
            status: pick(
                value.get("status")?.as_str()?,
                &["ok", "rejected", "error", "running", "timeout"],
            )?,
            outcome: pick(value.get("outcome")?.as_str()?, &["done", "refused", "failed", ""])?,
            code: value.get("code")?.as_str()?.to_owned(),
            message: value.get("message")?.as_str()?.to_owned(),
            data: value.get("data").cloned().unwrap_or_else(|| json!({})),
        })
    }
}

/// One port of an allow list entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Port {
    pub port: u16,
    pub tcp: bool,
}

/// One entry of the allow list (section 5.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowEntry {
    pub role: String,
    pub host: String,
    pub ports: Vec<Port>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowList {
    pub version: String,
    pub entries: Vec<AllowEntry>,
}

/// A DNS name as section 5.3 allows it, or an IP address.
pub fn host_ok(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    (1..=253).contains(&host.len())
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn parse_allow(value: &Value) -> Option<AllowList> {
    let version = value.get("version")?.as_str()?;
    if !is_lower_hex(version, 64) {
        return None;
    }
    let entries = value.get("entries")?.as_array()?;
    if !(1..=64).contains(&entries.len()) {
        return None;
    }
    let mut out = Vec::new();
    for entry in entries {
        let role = entry.get("role")?.as_str()?;
        let host = entry.get("host")?.as_str()?;
        if role.is_empty() || role.len() > 32 || !role.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            || !host_ok(host)
        {
            return None;
        }
        let ports = entry.get("ports")?.as_array()?;
        if !(1..=8).contains(&ports.len()) {
            return None;
        }
        let mut list = Vec::new();
        for port in ports {
            let number = port.get("port")?.as_u64()?;
            if !(1..=65535).contains(&number) {
                return None;
            }
            let tcp = match port.get("proto")?.as_str()? {
                "tcp" => true,
                "udp" => false,
                _ => return None,
            };
            list.push(Port { port: number as u16, tcp });
        }
        out.push(AllowEntry { role: role.to_owned(), host: host.to_lowercase(), ports: list });
    }
    Some(AllowList { version: version.to_owned(), entries: out })
}

/// The block part of the lasting state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub action_id: String,
}

/// The isolation part of the lasting state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Isolation {
    pub action_id: String,
    /// The server's `until`, None for no end.
    pub until: Option<DateTime<Utc>>,
    /// None (`null`): the server took the isolation over from the
    /// device's report before it could build a list; the device keeps the
    /// list in force.
    pub allow: Option<AllowList>,
}

/// `response_state` (section 5), read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub revision: u64,
    pub server_time: DateTime<Utc>,
    pub it_name: String,
    pub block: Option<Block>,
    pub isolation: Option<Isolation>,
}

/// What the device does with a `response_state` it can't take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateRefusal {
    /// `v` is another number: ignore it and keep the state.
    UnknownVersion,
    /// Not this device or not its key: ignore it, report the code.
    Mismatch(&'static str),
    /// A member breaks a rule: ignore it, report invalid_command.
    Invalid,
}

pub fn parse_state(value: &Value, me: &Me) -> Result<State, StateRefusal> {
    let obj = value.as_object().ok_or(StateRefusal::Invalid)?;
    match obj.get("v").and_then(Value::as_i64) {
        Some(1) => {}
        Some(_) => return Err(StateRefusal::UnknownVersion),
        None => return Err(StateRefusal::Invalid),
    }
    let device_id = str_of(obj, "device_id").ok_or(StateRefusal::Invalid)?;
    let key_fp = str_of(obj, "key_fp").ok_or(StateRefusal::Invalid)?;
    if device_id != me.device_id {
        return Err(StateRefusal::Mismatch(code::WRONG_DEVICE));
    }
    if key_fp != me.key_fp {
        return Err(StateRefusal::Mismatch(code::WRONG_KEY));
    }
    let revision = obj.get("revision").and_then(Value::as_u64).ok_or(StateRefusal::Invalid)?;
    let server_time = str_of(obj, "server_time")
        .and_then(parse_time)
        .ok_or(StateRefusal::Invalid)?;
    let it_name = match obj.get("it_name") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(name)) if plain_text(name, 0, 64, false) && !name.chars().any(is_format_char) => {
            name.clone()
        }
        _ => return Err(StateRefusal::Invalid),
    };
    let action_id = |part: &Value| -> Result<String, StateRefusal> {
        match part.get("action_id").and_then(Value::as_str) {
            Some(id) if is_lower_hex(id, 32) => Ok(id.to_owned()),
            _ => Err(StateRefusal::Invalid),
        }
    };
    let block = match obj.get("block_sessions") {
        None | Some(Value::Null) => None,
        Some(part) if part.is_object() => Some(Block { action_id: action_id(part)? }),
        _ => return Err(StateRefusal::Invalid),
    };
    let isolation = match obj.get("isolation") {
        None | Some(Value::Null) => None,
        Some(part) if part.is_object() => {
            let until = match part.get("until") {
                None | Some(Value::Null) => None,
                Some(Value::String(at)) => Some(parse_time(at).ok_or(StateRefusal::Invalid)?),
                _ => return Err(StateRefusal::Invalid),
            };
            let allow = match part.get("allow") {
                None | Some(Value::Null) => None,
                Some(list) => Some(parse_allow(list).ok_or(StateRefusal::Invalid)?),
            };
            Some(Isolation { action_id: action_id(part)?, until, allow })
        }
        _ => return Err(StateRefusal::Invalid),
    };
    Ok(State { revision, server_time, it_name, block, isolation })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Me {
        Me { device_id: "123456789".into(), key_fp: "a".repeat(64) }
    }

    fn args() -> Value {
        json!({
            "v": 1,
            "action_id": "0123456789abcdef0123456789abcdef",
            "device_id": "123456789",
            "key_fp": "a".repeat(64),
            "issued_at": "2026-12-07T10:10:00.000Z",
            "expires_at": "2026-12-07T10:15:00.000Z",
            "server_time": "2026-12-07T10:10:03.120Z",
            "it_name": "Example Ltd",
        })
    }

    #[test]
    fn times_take_only_utc_with_milliseconds() {
        assert!(parse_time("2026-12-07T10:15:00.000Z").is_some());
        for bad in ["2026-12-07T10:15:00Z", "2026-12-07T10:15:00.000+01:00", "2026-12-07 10:15:00.000Z", "1765102500"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
        let at = parse_time("2026-12-07T10:15:00.120Z").unwrap();
        assert_eq!(format_time(at), "2026-12-07T10:15:00.120Z");
    }

    #[test]
    fn a_command_for_this_device_and_key_is_taken() {
        let common = check_common(&args(), Some("2026-12-07T10:15:00.000Z"), &me(), 0).unwrap();
        assert_eq!(common.action_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(common.it_name, "Example Ltd");
    }

    #[test]
    fn another_device_is_refused_wrong_device() {
        let mut a = args();
        a["device_id"] = json!("987654321");
        assert_eq!(check_common(&a, None, &me(), 0), Err(code::WRONG_DEVICE));
    }

    #[test]
    fn another_key_is_refused_wrong_key() {
        let mut a = args();
        a["key_fp"] = json!("b".repeat(64));
        assert_eq!(check_common(&a, None, &me(), 0), Err(code::WRONG_KEY));
    }

    #[test]
    fn expiry_goes_by_the_servers_clock_not_the_devices() {
        // server_time 10:10:03.120, expires 10:15:00.000: 296.88 s left
        assert!(check_common(&args(), None, &me(), 296_000).is_ok());
        assert_eq!(check_common(&args(), None, &me(), 296_880), Err(code::EXPIRED));
        let mut a = args();
        a["server_time"] = json!("2026-12-07T10:15:00.001Z");
        assert_eq!(check_common(&a, None, &me(), 0), Err(code::EXPIRED));
    }

    #[test]
    fn broken_members_are_invalid_command() {
        for (key, value) in [
            ("v", json!(2)),
            ("action_id", json!("0123456789ABCDEF0123456789ABCDEF")),
            ("action_id", json!("0123")),
            ("issued_at", json!("yesterday")),
            ("it_name", json!("a\u{7}b")),
            ("it_name", json!("x".repeat(65))),
            ("it_name", json!("Example\u{202E}dtL")),
        ] {
            let mut a = args();
            a[key] = value;
            assert_eq!(check_common(&a, None, &me(), 0), Err(code::INVALID_COMMAND), "{key}");
        }
        // The command's own expires_at must be the same
        assert_eq!(
            check_common(&args(), Some("2026-12-07T10:16:00.000Z"), &me(), 0),
            Err(code::INVALID_COMMAND)
        );
        // Rounded by the server, it still says the same
        assert!(check_common(&args(), Some("2026-12-07T10:14:59.546Z"), &me(), 0).is_ok());
        // A server that writes it as Go's time.String() is read by the args
        assert!(check_common(&args(), Some("2026-12-07 10:15:00.0004 +0000 UTC"), &me(), 0).is_ok());
        assert_eq!(check_common(&json!([]), None, &me(), 0), Err(code::INVALID_COMMAND));
    }

    #[test]
    fn message_limits() {
        let ok = json!({"title": "Notice", "text": "Line one\nLine two"});
        assert_eq!(check_message(&ok).unwrap().wait_seconds, 3600);
        for bad in [
            json!({"title": "", "text": "x"}),
            json!({"title": "x".repeat(81), "text": "x"}),
            json!({"title": "x", "text": "x".repeat(2001)}),
            json!({"title": "x", "text": "tab\there"}),
            json!({"title": "line\nbreak", "text": "x"}),
            json!({"title": "x", "text": "x", "wait_seconds": 59}),
            json!({"title": "x", "text": "x", "wait_seconds": 86401}),
            // Format characters: a right-to-left override, a zero-width
            // space, a tag
            json!({"title": "Invoice\u{202E}fdp.exe", "text": "x"}),
            json!({"title": "x", "text": "pay\u{200B}pal"}),
            json!({"title": "x", "text": "a\u{E0041}"}),
        ] {
            assert_eq!(check_message(&bad), Err(code::INVALID_COMMAND), "{bad}");
        }
        assert_eq!(
            check_message(&json!({"title": "x", "text": "x", "wait_seconds": 60})).unwrap().wait_seconds,
            60
        );
    }

    #[test]
    fn the_key_fingerprint_hashes_the_prefixed_base64_key() {
        // sha256("neodesk-response-key-v1:" + base64 of 32 zero bytes)
        let fp = key_fingerprint(&[0u8; 32]);
        use sha2::{Digest, Sha256};
        let expected = hex::encode(Sha256::digest(
            b"neodesk-response-key-v1:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        ));
        assert_eq!(fp, expected);
        assert_eq!(fp.len(), 64);
    }

    fn state() -> Value {
        json!({
            "v": 1,
            "device_id": "123456789",
            "key_fp": "a".repeat(64),
            "revision": 7,
            "server_time": "2026-12-07T10:00:03.120Z",
            "it_name": "Example Ltd",
            "block_sessions": {"since": "2026-12-07T09:58:00.000Z", "action_id": "0".repeat(32)},
            "isolation": {
                "since": "2026-12-07T10:00:00.000Z",
                "until": "2026-12-07T14:00:00.000Z",
                "action_id": "1".repeat(32),
                "allow": {"version": "c".repeat(64), "entries": [
                    {"role": "api", "host": "Desk.Example.com", "ports": [{"port": 443, "proto": "tcp"}]},
                    {"role": "signal", "host": "192.0.2.7", "ports": [{"port": 21116, "proto": "udp"}]}
                ]}
            }
        })
    }

    #[test]
    fn the_lasting_state_is_read() {
        let s = parse_state(&state(), &me()).unwrap();
        assert_eq!(s.revision, 7);
        assert!(s.block.is_some());
        let iso = s.isolation.unwrap();
        assert_eq!(iso.until, parse_time("2026-12-07T14:00:00.000Z"));
        let allow = iso.allow.unwrap();
        assert_eq!(allow.entries[0].host, "desk.example.com");
        assert_eq!(allow.entries[1].ports, vec![Port { port: 21116, tcp: false }]);
        // A null list is no list, not an empty one
        let mut s = state();
        s["isolation"]["allow"] = Value::Null;
        assert_eq!(parse_state(&s, &me()).unwrap().isolation.unwrap().allow, None);
    }

    #[test]
    fn a_lasting_state_for_another_device_or_key_or_version_is_ignored() {
        let mut s = state();
        s["device_id"] = json!("1");
        assert_eq!(parse_state(&s, &me()), Err(StateRefusal::Mismatch(code::WRONG_DEVICE)));
        let mut s = state();
        s["key_fp"] = json!("b".repeat(64));
        assert_eq!(parse_state(&s, &me()), Err(StateRefusal::Mismatch(code::WRONG_KEY)));
        let mut s = state();
        s["v"] = json!(2);
        assert_eq!(parse_state(&s, &me()), Err(StateRefusal::UnknownVersion));
        let mut s = state();
        s["it_name"] = json!("IT\u{200B}");
        assert_eq!(parse_state(&s, &me()), Err(StateRefusal::Invalid));
    }

    #[test]
    fn a_broken_allow_list_is_invalid() {
        for (path, value) in [
            ("host", json!("bad host")),
            ("host", json!("10.0.0.0/8")),
            ("proto", json!("icmp")),
            ("port", json!(0)),
        ] {
            let mut s = state();
            let entry = &mut s["isolation"]["allow"]["entries"][0];
            if path == "host" {
                entry["host"] = value;
            } else {
                entry["ports"][0][path] = value;
            }
            assert_eq!(parse_state(&s, &me()), Err(StateRefusal::Invalid), "{path}");
        }
        let mut s = state();
        s["isolation"]["allow"]["entries"] = json!([]);
        assert_eq!(parse_state(&s, &me()), Err(StateRefusal::Invalid));
    }
}
