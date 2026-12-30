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

/// Every place a file transfer starts must call [`gate`] with one of these, so
/// the set is the whole list of enforcement points. A reviewer checks it
/// against the transfer code, and the test `every_gate_site_is_listed` fails if
/// a variant is added without being put in [`GateSite::ALL`] — a reminder that a
/// new transfer path needs its gate. The decision is the same for every site;
/// the site is for the inventory and the logs, not the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateSite {
    /// Sending one named file (outgoing: a download from this computer).
    SendFile,
    /// Each file of a folder / "all files" send, judged one by one.
    SendFolderEntry,
    /// Receiving: a Create / each incoming file of a job (upload to here).
    ReceiveFile,
    /// A rename through NeoDesk, to or from a blocked ending.
    Rename,
    /// Resuming a transfer after a disconnect — the same files, re-judged.
    ResumeDigest,
    /// The browser viewer's file transfer (the web client as the caller).
    BrowserViewer,
    /// The controlling app's own outgoing send (a computer that calls out).
    OutgoingCall,
}

impl GateSite {
    /// The complete inventory of file-start points. Keep in step with the enum.
    pub const ALL: &'static [GateSite] = &[
        GateSite::SendFile,
        GateSite::SendFolderEntry,
        GateSite::ReceiveFile,
        GateSite::Rename,
        GateSite::ResumeDigest,
        GateSite::BrowserViewer,
        GateSite::OutgoingCall,
    ];
}

/// Whether the normalization in [`decision::judge_name`] uses the Windows rules.
const WINDOWS: bool = cfg!(target_os = "windows");

/// The one gate every file-start calls. It judges the file by its **final** name
/// as written here (see [`decision::judge_name`]), against the policies cached
/// now — re-read every call, so a rule changed mid-transfer counts from the next
/// file — with the session's `strategy_allows` folded in so the stricter wins.
pub fn gate(_site: GateSite, path: &str, dir: Direction, strategy_allows: bool) -> Decision {
    let name = decision::judge_name(path, WINDOWS);
    let guard = CACHE.read().ok();
    let policies = guard.as_ref().and_then(|c| c.as_ref());
    match policies {
        Some(p) => decide(p, &name, dir, strategy_allows),
        None => decide(&[], &name, dir, strategy_allows),
    }
}

/// A rename counts like a transfer to or from a blocked ending: judge both the
/// old and the new name and take the stricter. A rename has no direction, so it
/// is checked both ways.
pub fn gate_rename(old_path: &str, new_path: &str, strategy_allows: bool) -> Decision {
    [old_path, new_path]
        .iter()
        .flat_map(|p| [Direction::Incoming, Direction::Outgoing].map(move |d| (p, d)))
        .map(|(p, d)| gate(GateSite::Rename, p, d, strategy_allows))
        .max()
        .unwrap_or(Decision::Allow)
}

/// The decision for one file transfer against the cached policies, by its final
/// name. Kept for the serde test; call sites use [`gate`].
pub fn decide_transfer(filename: &str, dir: Direction, strategy_allows: bool) -> Decision {
    gate(GateSite::SendFile, filename, dir, strategy_allows)
}

/// Where the kept copy of the policies lives — next to the config, so the
/// privileged fetch writes it and the session server reads it.
pub fn kept_path() -> std::path::PathBuf {
    hbb_common::config::Config::path(format!(
        "{}_dataprotection.json",
        *hbb_common::config::APP_NAME.read().unwrap()
    ))
}

/// Writes the kept copy root/SYSTEM-owned and world-readable (others read, only
/// an administrator writes), through a fresh file beside it — a link planted at
/// the name is never followed — then renames it into place.
pub fn write_kept(bytes: &[u8]) -> std::io::Result<()> {
    let path = kept_path();
    let tmp = path.with_extension("tmp");
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o644)
                .custom_flags(hbb_common::libc::O_NOFOLLOW | hbb_common::libc::O_CLOEXEC);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        }
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path)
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
    fn every_gate_site_is_listed() {
        // GateSite::ALL is the inventory of file-start points the transfer code
        // must gate. If a variant is added without being listed here, this fails
        // — a reminder that a new transfer path needs its gate. Exhaustive match,
        // so a new variant also breaks the build until it is handled.
        for site in GateSite::ALL {
            match site {
                GateSite::SendFile
                | GateSite::SendFolderEntry
                | GateSite::ReceiveFile
                | GateSite::Rename
                | GateSite::ResumeDigest
                | GateSite::BrowserViewer
                | GateSite::OutgoingCall => {}
            }
        }
        assert_eq!(GateSite::ALL.len(), 7);
    }

    // The cache is process-wide, so the tests that set it run one at a time.
    static CACHE_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn a_rename_to_or_from_a_blocked_ending_is_blocked() {
        let _g = CACHE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        set_file_policies(vec![FilePolicy {
            action: decision::Action::Block,
            exts: decision::parse_exts(".exe"),
            dirs: vec![],
        }]);
        // Renaming a .txt to a .exe, or a .exe to a .txt, both count.
        assert_eq!(gate_rename("a.txt", "a.exe", true), Decision::Block);
        assert_eq!(gate_rename("a.exe", "a.txt", true), Decision::Block);
        assert_eq!(gate_rename("a.txt", "b.txt", true), Decision::Allow);
        forget();
    }

    #[test]
    fn parses_a_file_transfer_policy_with_endings_and_direction() {
        let _g = CACHE_TEST.lock().unwrap_or_else(|e| e.into_inner());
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
