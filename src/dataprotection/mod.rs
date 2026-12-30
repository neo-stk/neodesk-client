//! Data protection (neodeskapp/neodesk#1464): the apps apply the console's
//! Data protection rules. This slice carries the **file transfer** and **file
//! types** policies — pulled over the device token like resource_control pulls
//! its policy, kept for offline, reported per type (an unknown type or rule key
//! is reported "not supported", never silently ignored), and turned into an
//! allow/log/block decision on each file transfer, with the session's own
//! file-transfer permission folded in so the stricter wins.
//!
//! What is here: the pure [`decision`] core (unit-tested on its own) and the
//! parsing/caching of the policies the server sends. The fetch loop (mirror of
//! `hbbs_http::resource_policy`) and the enforcement call site in
//! `server::connection` are wired on top of this; see NOTES-dataprotection.md.
// Scaffolding for the next slice: the fetch loop and the connection.rs call
// site use these. Remove once they are wired.
#![allow(dead_code)]

use hbb_common::log;
use serde_json::Value;
use std::sync::RwLock;

pub mod decision;
pub use decision::{decide, Decision, Direction, FilePolicy};

/// One line of the per-type report sent back to the server: the type and
/// whether the apps can apply it. Mirrors resource_control's compliant /
/// unsupported idea for the Data protection types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeSupport {
    pub policy_type: String,
    pub supported: bool,
    /// Why not, when unsupported (an unknown type, or an unknown rule key).
    pub reason: String,
}

/// What a device makes of the policies it was sent: the file-transfer rules to
/// enforce now, and the report of what it can and can't apply.
#[derive(Debug, Clone, Default)]
pub struct Parsed {
    pub file_policies: Vec<FilePolicy>,
    pub support: Vec<TypeSupport>,
}

/// Parses the answer of `GET /api/nd/dlp-policies`: an array of policies, each
/// `{policy_type, action, scope, rules:[{key,value}]}`. The server has already
/// narrowed scope to this device. A policy whose type or any rule key the apps
/// don't know is left out of enforcement and marked unsupported.
pub fn parse(answer: &Value) -> Parsed {
    let list = answer
        .get("policies")
        .or(Some(answer))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Parsed::default();
    for p in &list {
        let ptype = p
            .get("policy_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !decision::type_supported(&ptype) {
            out.support.push(TypeSupport {
                policy_type: ptype.clone(),
                supported: false,
                reason: format!("NeoDesk does not apply the \"{ptype}\" rule yet"),
            });
            continue;
        }
        match parse_file_policy(p) {
            Ok(fp) => {
                out.file_policies.push(fp);
                out.support.push(TypeSupport {
                    policy_type: ptype,
                    supported: true,
                    reason: String::new(),
                });
            }
            Err(unknown_key) => {
                // A rule key from a newer server: do not guess, report it.
                out.support.push(TypeSupport {
                    policy_type: ptype,
                    supported: false,
                    reason: format!("an unknown rule \"{unknown_key}\" from a newer server"),
                });
            }
        }
    }
    out
}

/// Turns one supported policy into a [`FilePolicy`]. Returns the first unknown
/// rule key so the caller can report the whole policy unsupported.
fn parse_file_policy(p: &Value) -> Result<FilePolicy, String> {
    let action = p
        .get("action")
        .and_then(Value::as_str)
        .and_then(decision::Action::parse)
        .unwrap_or(decision::Action::Log); // the page's default is log
    let mut exts = Vec::new();
    let mut dirs = Vec::new();
    if let Some(rules) = p.get("rules").and_then(Value::as_array) {
        for rule in rules {
            let key = rule.get("key").and_then(Value::as_str).unwrap_or("");
            let value = rule.get("value").and_then(Value::as_str).unwrap_or("");
            if !decision::rule_key_supported(key) {
                return Err(key.to_string());
            }
            match key.trim().to_ascii_lowercase().as_str() {
                "file_ext" | "file_extension" | "extension" => {
                    exts.extend(decision::parse_exts(value))
                }
                "direction" => dirs.extend(decision::parse_dirs(value)),
                _ => {}
            }
        }
    }
    Ok(FilePolicy { action, exts, dirs })
}

/// The last policies the server sent, kept so they keep applying while the
/// device is offline. Updated by the fetch loop, read by the enforcement.
static CACHE: RwLock<Option<Vec<FilePolicy>>> = RwLock::new(None);

/// Stores the file policies for offline use. Empty replaces them with nothing
/// (a server that stops sending rules stops enforcing them).
pub fn set_file_policies(policies: Vec<FilePolicy>) {
    if let Ok(mut c) = CACHE.write() {
        *c = Some(policies);
    }
}

/// Forgets the policies — on app removal or a server change, so nothing is
/// enforced from a server that no longer governs this computer.
pub fn forget() {
    if let Ok(mut c) = CACHE.write() {
        *c = None;
    }
}

/// The decision for one file transfer against the cached policies. `strategy_
/// allows` is the session's own file-transfer permission (stricter wins). With
/// no policies cached, only the strategy decides.
pub fn decide_transfer(filename: &str, dir: Direction, strategy_allows: bool) -> Decision {
    let guard = CACHE.read().ok();
    let policies = guard.as_ref().and_then(|c| c.as_ref());
    match policies {
        Some(p) => decide(p, filename, dir, strategy_allows),
        None => decide(&[], filename, dir, strategy_allows),
    }
}

/// Logs the per-type report for now; the fetch loop sends it to the server
/// with the events (POST /api/nd/dlp-events) — see NOTES.
pub fn log_support(report: &[TypeSupport]) {
    for t in report {
        if !t.supported {
            log::info!("[dataprotection] {} not applied: {}", t.policy_type, t.reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_a_file_transfer_policy_with_endings_and_direction() {
        let answer = json!({"policies": [
            {"policy_type": "file_transfer", "action": "block",
             "rules": [{"key": "file_ext", "value": ".exe,.bat"}, {"key": "direction", "value": "outgoing"}]},
            {"policy_type": "usb", "action": "block", "rules": []},
            {"policy_type": "file_types", "action": "log",
             "rules": [{"key": "max_size", "value": "10"}]}
        ]});
        let parsed = parse(&answer);
        // One enforceable file policy; usb + the newer-rule file_types are unsupported.
        assert_eq!(parsed.file_policies.len(), 1);
        let unsupported: Vec<_> = parsed.support.iter().filter(|t| !t.supported).collect();
        assert_eq!(unsupported.len(), 2);
        assert!(unsupported.iter().any(|t| t.policy_type == "usb"));
        assert!(unsupported.iter().any(|t| t.reason.contains("max_size")));
        // The policy blocks .exe outgoing, allows it incoming.
        set_file_policies(parsed.file_policies);
        assert_eq!(decide_transfer("a.exe", Direction::Outgoing, true), Decision::Block);
        assert_eq!(decide_transfer("a.exe", Direction::Incoming, true), Decision::Allow);
        assert_eq!(decide_transfer("a.pdf", Direction::Outgoing, true), Decision::Allow);
        forget();
        // Forgotten: only the strategy decides.
        assert_eq!(decide_transfer("a.exe", Direction::Outgoing, true), Decision::Allow);
        assert_eq!(decide_transfer("a.exe", Direction::Outgoing, false), Decision::Block);
    }
}
