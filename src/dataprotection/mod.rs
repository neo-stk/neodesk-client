//! Data protection (neodeskapp/neodesk#1464): the apps apply the console's
//! Data protection rules. This slice carries the **file_transfer** and
//! **file_type** policies — pulled over the device token like resource_control
//! pulls its policy, kept for offline, reported per type (an unknown type, rule
//! key or action is reported "not supported", never silently ignored), and
//! turned into an allow/log/block decision on each file transfer.
//!
//! What is here: the pure [`decision`] core (unit-tested on its own) and the
//! parsing/caching of the policies the server sends. The fetch loop (mirror of
//! `hbbs_http::resource_policy`) and the enforcement call site in
//! `server::connection` are wired on top of this.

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
    /// A short, stable code for why the device applies this type only in part or
    /// not at all, so the console can say it in the reader's language
    /// (`unsupported_type`, `newer_server`, `removable`). Empty when it applies
    /// the type fully.
    pub reason_code: String,
    /// The English wording of [`reason_code`], a fallback for a console that
    /// doesn't know the code.
    pub reason: String,
}

/// What a device makes of the policies it was sent: the file-transfer rules to
/// enforce now, and the report of what it can and can't apply.
#[derive(Debug, Clone, Default)]
pub struct Parsed {
    pub file_policies: Vec<FilePolicy>,
    pub support: Vec<TypeSupport>,
}

/// Parses the answer of `GET /api/nd/dlp-policies`: an **array** of policies,
/// each `{policy_type, action, scope, rules:[{key,value}]}`. The server has
/// already narrowed scope to this device. A policy whose type, rule key or
/// action the apps don't know is left out of enforcement and marked
/// unsupported. `None` means the answer is not a policy list at all (valid JSON
/// but not an array) — damaged, to be reported, never read as "no rules".
pub fn parse(answer: &Value) -> Option<Parsed> {
    let list = answer.get("policies").unwrap_or(answer).as_array()?;
    let mut out = Parsed::default();
    for p in list {
        let ptype = p
            .get("policy_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !decision::type_supported(&ptype) {
            out.support.push(TypeSupport {
                policy_type: ptype.clone(),
                supported: false,
                reason_code: "unsupported_type".to_string(),
                reason: "This rule type isn't supported yet.".to_string(),
            });
            continue;
        }
        match parse_file_policy(p) {
            Ok(fp) => {
                out.file_policies.push(fp);
                out.support.push(TypeSupport {
                    policy_type: ptype,
                    supported: true,
                    reason_code: String::new(),
                    reason: String::new(),
                });
            }
            Err(reason) => {
                // A rule key or action from a newer server: do not guess, report it.
                out.support.push(TypeSupport {
                    policy_type: ptype,
                    supported: false,
                    reason_code: "newer_server".to_string(),
                    reason,
                });
            }
        }
    }
    // Always tell the console which types this app applies, even with no rule of
    // that type, so an up-to-date computer isn't shown as "too old or hasn't
    // reported" (#1464). Only for a type with no entry yet; a policy that was
    // unsupported for its own reason keeps that.
    for known in decision::known_types() {
        if !out.support.iter().any(|t| t.policy_type == known) {
            out.support.push(TypeSupport {
                policy_type: known.to_string(),
                supported: true,
                reason_code: String::new(),
                reason: String::new(),
            });
        }
    }
    Some(out)
}

/// Turns one supported policy into a [`FilePolicy`]. Returns a reason the whole
/// policy is unsupported: a rule key or an action from a newer server.
fn parse_file_policy(p: &Value) -> Result<FilePolicy, String> {
    let action = match p.get("action").and_then(Value::as_str) {
        // The page's default is log; a given action that isn't one we know is
        // reported, never guessed at.
        None => decision::Action::Log,
        Some(s) => decision::Action::parse(s)
            .ok_or_else(|| format!("an unknown action \"{s}\" from a newer server"))?,
    };
    let mut exts = Vec::new();
    let mut dirs = Vec::new();
    // An empty `exts` means every file, so a `file_ext` rule that parses to
    // nothing must be reported unsupported, not read as "block every file". An
    // explicit wildcard is every file; endings beside it still mean every file.
    let mut every_file = false;
    if let Some(rules) = p.get("rules").and_then(Value::as_array) {
        for rule in rules {
            let key = rule.get("key").and_then(Value::as_str).unwrap_or("");
            let value = rule.get("value").and_then(Value::as_str).unwrap_or("");
            if !decision::rule_key_supported(key) {
                return Err(format!("an unknown rule \"{key}\" from a newer server"));
            }
            match key.trim() {
                "file_ext" => match decision::parse_exts_rule(value) {
                    decision::ExtRule::EveryFile => every_file = true,
                    decision::ExtRule::Endings(mut v) => exts.append(&mut v),
                    decision::ExtRule::Blank => {
                        return Err("a file ending rule with no endings".to_string())
                    }
                },
                "direction" => dirs.extend(decision::parse_dirs(value)),
                _ => {}
            }
        }
    }
    // A wildcard wins over any endings beside it: every file.
    if every_file {
        exts.clear();
    }
    Ok(FilePolicy {
        id: p.get("id").and_then(Value::as_i64).unwrap_or(0),
        name: p
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        // Off unless the server's policy turns it on; a value the apps don't
        // know is treated as off, never guessed as on.
        show_names: p
            .get("show_file_names")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        action,
        exts,
        dirs,
    })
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
/// file. The session's file-transfer permission is enforced before this, so it
/// is not an input here (see [`decision::decide`]).
pub fn gate(_site: GateSite, path: &str, dir: Direction) -> Decision {
    match gate_hit(_site, path, dir) {
        None => Decision::Allow,
        Some(hit) => match hit.action {
            decision::Action::Allow => Decision::Allow,
            decision::Action::Log => Decision::Log,
            decision::Action::Block => Decision::Block,
        },
    }
}

/// What the gate found for one file: the action and the policy that decided it,
/// so the one event a transfer reports can name the policy (#1464). None allows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub action: decision::Action,
    pub policy_id: i64,
    pub policy_name: String,
    pub show_names: bool,
}

/// The gate's hit for one file by its **final** name, against the policies cached
/// now (re-read every call). None allows. The session's file-transfer permission
/// is enforced before this, so it is not an input here.
pub fn gate_hit(_site: GateSite, path: &str, dir: Direction) -> Option<Hit> {
    let name = decision::judge_name(path, WINDOWS);
    let guard = CACHE.read().ok();
    let policies = guard.as_ref().and_then(|c| c.as_ref());
    let empty: Vec<decision::FilePolicy> = Vec::new();
    let p = decision::decide_hit(policies.unwrap_or(&empty), &name, dir)?;
    Some(Hit {
        action: p.action,
        policy_id: p.id,
        policy_name: p.name.clone(),
        show_names: p.show_names,
    })
}

/// The gate's hit for a rename: judged both names and both ways, the stricter
/// policy wins (a rename has no direction). None allows.
pub fn gate_rename_hit(old_path: &str, new_path: &str) -> Option<Hit> {
    [old_path, new_path]
        .iter()
        .flat_map(|p| [Direction::Incoming, Direction::Outgoing].map(move |d| (p, d)))
        .filter_map(|(p, d)| gate_hit(GateSite::Rename, p, d))
        .max_by(|a, b| a.action.cmp(&b.action))
}

/// Whether a whole transfer is blocked: every file of it is blocked. An empty
/// folder blocks nothing, so `total == 0` is never "the whole job is blocked" —
/// the person is not told a data protection rule stopped an empty folder
/// (#1464). Some-but-not-all means the rest still go and the blocked ones are
/// left out with a notice.
pub fn blocks_the_whole_job(total: usize, blocked: usize) -> bool {
    total > 0 && blocked == total
}

/// The message a blocked transfer shows the person. It is sent to the caller as
/// the error text, so it must be a whole English sentence, not a short key: a
/// viewer that doesn't know the key (NeoDesk 1.8.1 and older, RustDesk) shows
/// the error raw, and a key would read as "blocked-by-...". The sentence is its
/// own translation key — it is byte-identical to the key in the language files
/// (src/lang) and the browser viewer's map, so a newer viewer and the browser
/// translate it while an older one reads the English (#1464).
pub const BLOCKED_MESSAGE: &str =
    "This file is blocked by your organization's data protection policy.";

/// The real path a transfer writes or reads, from the job's base path and one
/// entry's name. A single file's entry name is often empty and the name is in
/// the base path, so that is judged; a folder entry carries a relative name, so
/// the two are joined. Judging the joined path — not the entry name alone —
/// closes the hole where an empty or dressed-up entry name slips a blocked
/// ending past the gate (#1464). The gate reads only the last element, so the
/// separator used here doesn't matter.
pub fn final_path(base: &str, name: &str) -> String {
    if name.is_empty() {
        base.to_string()
    } else {
        format!("{}/{}", base.trim_end_matches(['/', '\\']), name)
    }
}

/// A rename counts like a transfer to or from a blocked ending: judge both the
/// old and the new name and take the stricter. A rename has no direction, so it
/// is checked both ways.
pub fn gate_rename(old_path: &str, new_path: &str) -> Decision {
    [old_path, new_path]
        .iter()
        .flat_map(|p| [Direction::Incoming, Direction::Outgoing].map(move |d| (p, d)))
        .map(|(p, d)| gate(GateSite::Rename, p, d))
        .max()
        .unwrap_or(Decision::Allow)
}

/// The decision for one file transfer against the cached policies, by its final
/// name. A thin wrapper over [`gate`] for the tests.
pub fn decide_transfer(filename: &str, dir: Direction) -> Decision {
    gate(GateSite::SendFile, filename, dir)
}

/// Where the kept copy of the policies lives. On a system where an elevated
/// service keeps it (an installed Companion or Desktop on Linux and macOS, or
/// the SYSTEM host process of an installed app on Windows) it is a shared file
/// only the system and administrators can change, beside the install-time file:
/// the service writes it and the session reads the same copy, and nobody without
/// administrator rights can change it (#1464). The service's own profile is
/// private, so a copy kept there is unreadable by the session. Everywhere else
/// one process keeps and reads it, so the process's own profile is right.
pub fn kept_path() -> std::path::PathBuf {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    if kept_is_managed() {
        return managed_kept_path();
    }
    hbb_common::config::Config::path(format!(
        "{}_dataprotection.json",
        *hbb_common::config::APP_NAME.read().unwrap()
    ))
}

/// The shared kept copy only the system and administrators can change, while
/// everyone may read it. On Linux it sits beside the install-time file (the
/// folder is traversable and the file is world-readable). On Windows it needs a
/// folder of its own under `%ProgramData%\<app>\dataprotection\`: the
/// install-time file's folder is admins-only, so the person's own app window
/// couldn't read the rules there; the new folder gives Users read, SYSTEM and
/// administrators write (headless::windows::write_readable_private_file) (#1464).
#[cfg(target_os = "linux")]
pub(crate) fn managed_kept_path() -> std::path::PathBuf {
    crate::headless::install_file_path().with_file_name("neodesk-dataprotection.json")
}
#[cfg(target_os = "windows")]
pub(crate) fn managed_kept_path() -> std::path::PathBuf {
    crate::headless::install_file_path()
        .with_file_name("dataprotection")
        .join("neodesk-dataprotection.json")
}
#[cfg(target_os = "macos")]
pub(crate) fn managed_kept_path() -> std::path::PathBuf {
    crate::platform::macos::data_protection_kept_path()
}

/// Reads the shared kept copy only while the system and administrators alone can
/// change it and the folders above it, and it is no link, so a person without
/// administrator rights can neither drop the rules nor swap in weaker ones.
/// `Ok(None)` means there is no copy yet.
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(crate) fn read_managed_kept() -> Result<Option<String>, String> {
    let path = managed_kept_path();
    #[cfg(target_os = "linux")]
    return crate::platform::managed_file::read(&path);
    #[cfg(target_os = "macos")]
    return crate::platform::macos::read_managed(&path);
    #[cfg(target_os = "windows")]
    return crate::platform::windows::read_managed(&path);
}

/// Whether the copy lives in the shared, admin-only place, read with the
/// owner-and-mode check rather than straight from a profile. Unix: an installed
/// desktop/Companion with a root service. Windows: any installed app — the copy
/// goes under ProgramData, where the SYSTEM service writes it and everyone else,
/// including the person's own app window that calls out, may read but not change
/// it. Keying this on "installed" (not on being elevated) is what lets the
/// calling window read the managed rules instead of an empty profile of its own
/// (#1464). A portable app (not installed) keeps it in its own profile.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn kept_is_managed() -> bool {
    crate::hbbs_http::resource_policy::uses_root_service()
}
#[cfg(target_os = "windows")]
pub(crate) fn kept_is_managed() -> bool {
    crate::platform::is_installed()
}

/// Writes the kept copy root/SYSTEM-owned and world-readable (others read, only
/// an administrator writes), through a fresh file beside it — a link planted at
/// the name is never followed — then renames it into place.
pub fn write_kept(bytes: &[u8]) -> std::io::Result<()> {
    let path = kept_path();
    // Windows, installed and SYSTEM: write it into the admin-only ProgramData
    // folder with the rights set explicitly (Administrators and SYSTEM only),
    // through a fresh sibling so a planted link is never followed, then rename
    // it into place (headless::windows, the install-time file's own writer).
    #[cfg(target_os = "windows")]
    if kept_is_managed() {
        // Users may read the kept copy (the person's app window reads its own
        // calls' rules); only the system and administrators write it (#1464).
        return crate::headless::windows::write_readable_private_file(&path, bytes);
    }
    // The shared folder beside the install-time file may not exist yet on a
    // first run; the service runs as root, so it creates it root-owned and
    // world-traversable (0755). The per-profile folder already exists.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if kept_is_managed() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
            }
        }
    }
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

/// Logs the per-type report; the fetch loop also reports it to the server, per
/// device, so the page can show which devices apply the rules.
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
    fn an_empty_folder_is_not_a_blocked_transfer() {
        // Nothing to send, nothing blocked: the person is never told a rule
        // stopped it.
        assert!(!blocks_the_whole_job(0, 0));
        // A folder with safe files and none blocked: goes on.
        assert!(!blocks_the_whole_job(3, 0));
        // Some blocked, some not: the rest still go (not the whole job).
        assert!(!blocks_the_whole_job(3, 1));
        // Every file blocked (a single file, or a whole folder): the job is blocked.
        assert!(blocks_the_whole_job(1, 1));
        assert!(blocks_the_whole_job(3, 3));
    }

    #[test]
    fn the_judged_path_is_the_real_file_not_the_bare_entry_name() {
        use decision::{ending_matches, judge_name, parse_exts};
        let exe = parse_exts(".exe");
        // A single file: the entry name is empty, the name is in the base path.
        // Judging the bare empty name would miss it; the joined path catches it.
        assert!(ending_matches(&judge_name(&final_path("/tmp/setup.exe", ""), false), &exe));
        // A folder entry: the base is the folder, the name is relative.
        assert!(ending_matches(
            &judge_name(&final_path("/tmp/folder", "sub/run.exe"), false),
            &exe
        ));
        // A safe neighbour in the same folder is not caught.
        assert!(!ending_matches(
            &judge_name(&final_path("/tmp/folder", "sub/notes.pdf"), false),
            &exe
        ));
    }

    #[test]
    fn a_rename_to_or_from_a_blocked_ending_is_blocked() {
        let _g = CACHE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        set_file_policies(vec![FilePolicy {
            id: 0,
            name: String::new(),
            show_names: false,
            action: decision::Action::Block,
            exts: decision::parse_exts(".exe"),
            dirs: vec![],
        }]);
        // Renaming a .txt to a .exe, or a .exe to a .txt, both count.
        assert_eq!(gate_rename("a.txt", "a.exe"), Decision::Block);
        assert_eq!(gate_rename("a.exe", "a.txt"), Decision::Block);
        assert_eq!(gate_rename("a.txt", "b.txt"), Decision::Allow);
        forget();
    }

    #[test]
    fn parses_a_file_transfer_policy_with_endings_and_direction() {
        let _g = CACHE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        // The server gives a bare array of policies.
        let answer = json!([
            {"policy_type": "file_transfer", "action": "block",
             "rules": [{"key": "file_ext", "value": ".exe,.bat"}, {"key": "direction", "value": "outgoing"}]},
            {"policy_type": "usb", "action": "block", "rules": []},
            {"policy_type": "file_type", "action": "log",
             "rules": [{"key": "max_size", "value": "10"}]}
        ]);
        let parsed = parse(&answer).expect("a policy list");
        // One enforceable file policy; usb (type) + the newer-rule file_type are unsupported.
        assert_eq!(parsed.file_policies.len(), 1);
        let unsupported: Vec<_> = parsed.support.iter().filter(|t| !t.supported).collect();
        assert_eq!(unsupported.len(), 2);
        assert!(unsupported.iter().any(|t| t.policy_type == "usb"));
        assert!(unsupported.iter().any(|t| t.reason.contains("max_size")));
        // The policy blocks .exe outgoing, allows it incoming.
        set_file_policies(parsed.file_policies);
        assert_eq!(decide_transfer("a.exe", Direction::Outgoing), Decision::Block);
        assert_eq!(decide_transfer("a.exe", Direction::Incoming), Decision::Allow);
        assert_eq!(decide_transfer("a.pdf", Direction::Outgoing), Decision::Allow);
        forget();
        // Forgotten: nothing is enforced.
        assert_eq!(decide_transfer("a.exe", Direction::Outgoing), Decision::Allow);
    }

    #[test]
    fn a_blank_ending_rule_is_unsupported_and_a_wildcard_is_every_file() {
        let _g = CACHE_TEST.lock().unwrap_or_else(|e| e.into_inner());
        // A file_ext rule with no endings must not become a block-all: report it.
        let unsupported = parse(&json!([
            {"policy_type": "file_transfer", "action": "block",
             "rules": [{"key": "file_ext", "value": ""}]}
        ]))
        .unwrap();
        assert!(unsupported.file_policies.is_empty(), "a blank ending rule is not applied");
        assert!(unsupported.support.iter().any(|t| !t.supported && t.reason.contains("no endings")));
        // A bare wildcard, alone or beside endings, means every file.
        for value in ["*", "*.*", "*, .exe"] {
            let p = parse(&json!([
                {"policy_type": "file_transfer", "action": "block",
                 "rules": [{"key": "file_ext", "value": value}]}
            ]))
            .unwrap();
            assert_eq!(p.file_policies.len(), 1, "{value} is an applied rule");
            set_file_policies(p.file_policies);
            assert_eq!(decide_transfer("anything.pdf", Direction::Outgoing), Decision::Block, "{value} blocks every file");
            assert_eq!(decide_transfer("anything.txt", Direction::Incoming), Decision::Block, "{value} blocks every file");
            forget();
        }
    }

    #[test]
    fn the_known_types_report_supported_even_with_no_rule() {
        // An up-to-date computer with no rules must still tell the console it
        // applies file_transfer and file_type, not look "too old / not reported".
        let p = parse(&json!([])).expect("a list");
        assert!(p.file_policies.is_empty());
        for ty in ["file_transfer", "file_type"] {
            assert!(
                p.support.iter().any(|t| t.policy_type == ty && t.supported),
                "{ty} is reported supported"
            );
        }
    }

    #[test]
    fn a_non_list_answer_is_damaged_and_an_unknown_action_is_unsupported() {
        // Valid JSON that isn't a policy array is damaged (None), never "no rules".
        assert!(parse(&json!({})).is_none());
        assert!(parse(&json!("nope")).is_none());
        assert!(parse(&json!({"policies": "nope"})).is_none());
        // An empty array is a real "no rules".
        assert_eq!(parse(&json!([])).expect("a list").file_policies.len(), 0);
        // An action the apps don't know is reported, not guessed at.
        let a = parse(&json!([
            {"policy_type": "file_transfer", "action": "quarantine", "rules": []}
        ]))
        .unwrap();
        assert!(a.file_policies.is_empty());
        assert!(a.support.iter().any(|t| !t.supported && t.reason.contains("quarantine")));
    }
}
