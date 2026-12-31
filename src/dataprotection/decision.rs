//! The pure decision for the Data protection rules (neodeskapp/neodesk#1464):
//! given the policies a device was sent and one file transfer (its name and
//! which way it goes), say whether to allow it, log it, or block it. The
//! session's own file-transfer permission is enforced elsewhere (a transfer
//! without it is refused before the gate), so it is not folded in here. No I/O,
//! no serde — so it unit-tests on its own.

/// Which way a file goes, seen from the device the policy is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Arriving at this device (an upload to it).
    Incoming,
    /// Leaving this device (a download from it).
    Outgoing,
}

/// What a policy says to do. `block` beats `log`, `log` beats `allow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    Allow,
    Log,
    Block,
}

impl Action {
    /// The three actions the page offers (dataguard.ts DLP_ACTIONS). An unknown
    /// string is None, so the caller reports the policy "not supported" instead
    /// of guessing.
    pub fn parse(s: &str) -> Option<Action> {
        match s.trim() {
            "allow" => Some(Action::Allow),
            "log" => Some(Action::Log),
            "block" => Some(Action::Block),
            _ => None,
        }
    }
}

/// A file-transfer / file-types policy, already narrowed to this device by the
/// server's scope. `exts` empty means every file; `dirs` empty means both ways.
#[derive(Debug, Clone)]
pub struct FilePolicy {
    /// The server's policy id and name, carried into the block/log event so the
    /// console shows which policy stopped the transfer.
    pub id: i64,
    pub name: String,
    /// The per-policy switch that puts the first file names into the event (off
    /// by default). The label beside it on the page says who can see them.
    pub show_names: bool,
    pub action: Action,
    /// Lower-case endings with the dot, e.g. ".exe". Empty = any file.
    pub exts: Vec<String>,
    /// The ways this policy covers. Empty = both.
    pub dirs: Vec<Direction>,
}

impl FilePolicy {
    /// Whether this policy speaks to a file going this way. An archive is one
    /// file judged by its own ending; its contents are not looked into.
    fn hits(&self, filename: &str, dir: Direction) -> bool {
        if !self.dirs.is_empty() && !self.dirs.contains(&dir) {
            return false;
        }
        self.exts.is_empty() || ending_matches(filename, &self.exts)
    }
}

/// Whether the file's name ends in one of the endings (case-insensitive). The
/// endings carry their dot, so ".exe" matches any name that ends ".exe"
/// ("setup.exe", "safe.exe") but not "notexe", which has no dot before it.
pub fn ending_matches(filename: &str, exts: &[String]) -> bool {
    let name = base_name(filename).to_ascii_lowercase();
    exts.iter().any(|ext| {
        let ext = ext.trim();
        !ext.is_empty() && name.ends_with(&ext.to_ascii_lowercase())
    })
}

/// The last path element, so a folder in the path can't hide the real name.
fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Parses an endings rule value like ".exe, .bat", "exe,bat" or "*.exe" into
/// lower-case endings that each begin with a dot. A leading "*" wildcard is
/// taken off, so "*.exe" and "exe" both mean ".exe".
pub fn parse_exts(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter_map(|p| {
            let p = p.trim_start_matches('*').trim().to_ascii_lowercase();
            if p.is_empty() || p == "." {
                None
            } else if p.starts_with('.') {
                Some(p)
            } else {
                Some(format!(".{p}"))
            }
        })
        .collect()
}

/// What a file-ending rule value means. An empty `exts` on a policy is "every
/// file", so a value that parses to nothing must not be read as a block-all by
/// accident — only an explicit wildcard is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtRule {
    /// An explicit wildcard ("*" or "*.*"), on its own or beside endings: every
    /// file. "*, .exe" is every file, not only ".exe".
    EveryFile,
    /// Specific endings, each with its dot.
    Endings(Vec<String>),
    /// The value is blank or no text (or just "." / "*.exe" that dropped out) —
    /// nothing to match. The policy is reported unsupported, not applied as a
    /// block-all.
    Blank,
}

/// Reads a `file_ext` rule value into what it means for matching (#1464).
pub fn parse_exts_rule(value: &str) -> ExtRule {
    let parts: Vec<&str> = value.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    // A bare "*" or "*.*" anywhere means every file; "*.exe" is the ending .exe.
    if parts.iter().any(|&p| p == "*" || p == "*.*") {
        return ExtRule::EveryFile;
    }
    let exts = parse_exts(value);
    if exts.is_empty() {
        ExtRule::Blank
    } else {
        ExtRule::Endings(exts)
    }
}

/// Parses a direction rule value: "incoming" or "outgoing". Anything else
/// (including "both") is both ways.
pub fn parse_dirs(value: &str) -> Vec<Direction> {
    let mut out = Vec::new();
    for part in value.split(',').map(str::trim) {
        match part {
            "incoming" => out.push(Direction::Incoming),
            "outgoing" => out.push(Direction::Outgoing),
            _ => {}
        }
    }
    out
}

/// What the device does with one transfer. Ordered Allow &lt; Log &lt; Block, so the
/// strictest of several wins (a rename is judged both ways and takes the max).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Decision {
    Allow,
    Log,
    Block,
}

/// Decides one file transfer: of the policies that hit, the strongest action
/// stands. The session's own file-transfer permission is not folded in — a
/// transfer the session may not do is refused before this, by the permission
/// check that was always there, not reported as a data protection block.
pub fn decide(policies: &[FilePolicy], filename: &str, dir: Direction) -> Decision {
    match decide_hit(policies, filename, dir) {
        None => Decision::Allow,
        Some(p) => match p.action {
            Action::Allow => Decision::Allow,
            Action::Log => Decision::Log,
            Action::Block => Decision::Block,
        },
    }
}

/// The policy that decides one transfer: of those that hit above Allow, the one
/// with the strongest action, and the first of those on ties — so the event
/// names one definite policy. None when nothing hits above Allow.
pub fn decide_hit<'a>(
    policies: &'a [FilePolicy],
    filename: &str,
    dir: Direction,
) -> Option<&'a FilePolicy> {
    let mut best: Option<&FilePolicy> = None;
    for p in policies {
        if p.hits(filename, dir) && p.action > Action::Allow && best.map_or(true, |b| p.action > b.action) {
            best = Some(p);
        }
    }
    best
}

/// The policy types the apps know, spelled exactly as the server sends them
/// (web-ui/src/lib/rules/dataguard.ts: usb, file_type, clipboard, screen_share,
/// file_transfer). A type the apps don't know (or a rule key they don't know)
/// is reported "not supported", never silently ignored.
pub fn type_supported(policy_type: &str) -> bool {
    known_types().contains(&policy_type.trim())
    // usb, clipboard and screen_share come in later slices; until then they
    // are reported unsupported by the caller, not applied.
}

/// The policy types this app applies, which it reports as supported even when
/// no rule of that type exists (#1464).
pub fn known_types() -> [&'static str; 2] {
    ["file_transfer", "file_type"]
}

/// The name to judge, as the file really lands on this computer, so a dressed-up
/// name can't slip a blocked ending past the gate. The transfer writes to
/// "<final>.download" first, so the final name is judged, not the temp one.
/// Windows reaches the same file by names that hide its ending — an alternate
/// data stream (`report.exe:x`, `report.exe::$DATA`) and trailing dots or spaces
/// (`report.exe. `) all open `report.exe` — so those are taken off on Windows.
/// On Linux and macOS a colon and a trailing dot or space are part of the name
/// and are kept, so `windows` says which rules to apply.
pub fn judge_name(path: &str, windows: bool) -> String {
    let mut name = base_name(path).to_string();
    // The temporary download name "<final>.download" (NeoDesk/RustDesk, every
    // platform). Only stripped when a real name is in front, so a file actually
    // named ".download" keeps its name.
    const TEMP: &str = ".download";
    if name.len() > TEMP.len() && name.to_ascii_lowercase().ends_with(TEMP) {
        name.truncate(name.len() - TEMP.len());
    }
    if windows {
        // An NTFS alternate data stream: "name:stream" / "name::$DATA" is "name".
        if let Some(colon) = name.find(':') {
            name.truncate(colon);
        }
        // Windows ignores trailing dots and spaces in a file name.
        name.truncate(name.trim_end_matches(['.', ' ']).len());
    }
    name
}

/// Whether a rule key is one this slice applies. An unknown key → unsupported.
pub fn rule_key_supported(key: &str) -> bool {
    matches!(key.trim(), "file_ext" | "direction")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pol(action: Action, exts: &[&str], dirs: &[Direction]) -> FilePolicy {
        FilePolicy {
            id: 0,
            name: String::new(),
            show_names: false,
            action,
            exts: exts.iter().map(|e| e.to_string()).collect(),
            dirs: dirs.to_vec(),
        }
    }

    #[test]
    fn an_ending_matches_on_the_dot_boundary() {
        let exts = parse_exts(".exe,.bat");
        assert!(ending_matches("setup.exe", &exts));
        assert!(ending_matches("C:\\tmp\\run.BAT", &exts));
        assert!(ending_matches("/home/u/a.b.exe", &exts));
        assert!(!ending_matches("notexe", &exts)); // no dot boundary
        assert!(!ending_matches("exe", &exts));
        assert!(!ending_matches("report.pdf", &exts));
    }

    #[test]
    fn parse_exts_adds_the_dot_lowercases_and_drops_a_star() {
        assert_eq!(parse_exts("EXE, .Bat ,, zip"), vec![".exe", ".bat", ".zip"]);
        // A "*.exe" wildcard means the ending ".exe"; the star comes off.
        assert_eq!(parse_exts("*.exe, *.BAT"), vec![".exe", ".bat"]);
        // A lone star or dot is nothing.
        assert!(parse_exts("*, . , **").is_empty());
    }

    #[test]
    fn an_ending_rule_tells_a_wildcard_from_a_blank() {
        use ExtRule::*;
        assert_eq!(parse_exts_rule(".exe, .bat"), Endings(vec![".exe".into(), ".bat".into()]));
        // A bare wildcard is every file, alone or beside endings.
        assert_eq!(parse_exts_rule("*"), EveryFile);
        assert_eq!(parse_exts_rule("*.*"), EveryFile);
        assert_eq!(parse_exts_rule("*, .exe"), EveryFile);
        // "*.exe" is still the ending .exe, not every file.
        assert_eq!(parse_exts_rule("*.exe"), Endings(vec![".exe".into()]));
        // Blank or no real ending is reported, never read as every file.
        for v in ["", "   ", ".", " , "] {
            assert_eq!(parse_exts_rule(v), Blank, "{v:?}");
        }
    }

    #[test]
    fn an_archive_is_judged_by_its_own_ending_not_its_contents() {
        // We only ever see the archive's name, so a .zip full of .exe is a .zip:
        // a ban on .exe does not touch the archive; a ban on .zip does.
        assert!(!ending_matches("payload.zip", &parse_exts(".exe")));
        assert!(ending_matches("payload.zip", &parse_exts(".zip")));
    }

    #[test]
    fn block_beats_log_beats_allow_across_policies() {
        let f = "x.exe";
        let d = Direction::Outgoing;
        assert_eq!(decide(&[], f, d), Decision::Allow);
        assert_eq!(
            decide(&[pol(Action::Log, &[".exe"], &[])], f, d),
            Decision::Log
        );
        assert_eq!(
            decide(
                &[
                    pol(Action::Log, &[".exe"], &[]),
                    pol(Action::Allow, &[], &[]),
                    pol(Action::Block, &[".exe"], &[]),
                ],
                f,
                d,
            ),
            Decision::Block
        );
    }

    #[test]
    fn a_policy_only_hits_its_direction() {
        let out_only = pol(Action::Block, &[".exe"], &[Direction::Outgoing]);
        assert_eq!(
            decide(&[out_only.clone()], "x.exe", Direction::Outgoing),
            Decision::Block
        );
        assert_eq!(
            decide(&[out_only], "x.exe", Direction::Incoming),
            Decision::Allow
        );
    }

    #[test]
    fn an_empty_endings_policy_covers_every_file() {
        let any = pol(Action::Block, &[], &[]);
        assert_eq!(decide(&[any], "anything.pdf", Direction::Incoming), Decision::Block);
    }

    #[test]
    fn the_judged_name_is_the_final_name_as_written_here() {
        // The temp download name is dropped (every platform).
        assert_eq!(judge_name("report.exe.download", false), "report.exe");
        assert_eq!(judge_name("/tmp/report.exe.download", true), "report.exe");
        // A file truly named ".download" keeps its name.
        assert_eq!(judge_name(".download", false), ".download");
        // Windows hides an ending behind a stream or trailing dots/spaces.
        assert_eq!(judge_name("report.exe:x", true), "report.exe");
        assert_eq!(judge_name("report.exe::$DATA", true), "report.exe");
        assert_eq!(judge_name("report.exe. ", true), "report.exe");
        assert_eq!(judge_name("C:\\dir\\setup.EXE.", true), "setup.EXE");
        // On Linux/macOS a colon and a trailing dot are part of the name.
        assert_eq!(judge_name("a:b.exe", false), "a:b.exe");
        assert_eq!(judge_name("weird.name.", false), "weird.name.");
        // A dressed-up blocked ending is caught once judged (Windows).
        let exts = parse_exts(".exe");
        assert!(ending_matches(&judge_name("setup.exe:x", true), &exts));
        assert!(ending_matches(&judge_name("setup.exe. ", true), &exts));
        assert!(ending_matches(&judge_name("setup.exe.download", true), &exts));
    }

    #[test]
    fn unknown_types_and_keys_are_not_supported() {
        // Exactly the server's names (dataguard.ts), no spellings beside them.
        assert!(type_supported("file_transfer"));
        assert!(type_supported("file_type"));
        assert!(!type_supported("file_types")); // not the server's name
        assert!(!type_supported("File Types"));
        assert!(!type_supported("usb"));
        assert!(!type_supported("clipboard"));
        assert!(!type_supported("screen_share"));
        assert!(!type_supported("quantum_teleport")); // newer server
        assert!(rule_key_supported("file_ext"));
        assert!(rule_key_supported("direction"));
        assert!(!rule_key_supported("max_size")); // newer server rule
    }

    #[test]
    fn direction_values_parse() {
        assert_eq!(parse_dirs("outgoing"), vec![Direction::Outgoing]);
        assert_eq!(parse_dirs("incoming, outgoing"), vec![Direction::Incoming, Direction::Outgoing]);
        assert!(parse_dirs("both").is_empty()); // both = no restriction
        assert!(parse_dirs("download").is_empty()); // not a direction the server sends
    }
}
