//! The pure decision for the Data protection rules (neodeskapp/neodesk#1464):
//! given the policies a device was sent and one file transfer (its name and
//! which way it goes), say whether to allow it, log it, or block it, and fold
//! in the session's own file-transfer permission so the stricter of the two
//! wins. No I/O, no serde — so it unit-tests on its own.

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
    /// The three actions the page offers. An unknown action is treated as the
    /// safe side (block) by the caller only once the type itself is supported;
    /// here an unknown string is None so the caller can report "not supported".
    pub fn parse(s: &str) -> Option<Action> {
        match s.trim().to_ascii_lowercase().as_str() {
            "allow" => Some(Action::Allow),
            "log" | "log only" | "log_only" => Some(Action::Log),
            "block" => Some(Action::Block),
            _ => None,
        }
    }
}

/// A file-transfer / file-types policy, already narrowed to this device by the
/// server's scope. `exts` empty means every file; `dirs` empty means both ways.
#[derive(Debug, Clone)]
pub struct FilePolicy {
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
/// endings carry their dot, so ".exe" matches "setup.exe" but not "safe.exe"…
/// wait: it matches on a dot boundary, so "notexe" does not match ".exe".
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

/// Parses an endings rule value like ".exe, .bat" or "exe,bat" into lower-case
/// endings that each begin with a dot.
pub fn parse_exts(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let p = p.to_ascii_lowercase();
            if p.starts_with('.') {
                p
            } else {
                format!(".{p}")
            }
        })
        .collect()
}

/// Parses a direction rule value. "in"/"incoming"/"upload" and
/// "out"/"outgoing"/"download"; anything else (incl. "both") is both ways.
pub fn parse_dirs(value: &str) -> Vec<Direction> {
    let mut out = Vec::new();
    for part in value.split(',').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "in" | "incoming" | "upload" => out.push(Direction::Incoming),
            "out" | "outgoing" | "download" => out.push(Direction::Outgoing),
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

/// Decides one file transfer. `strategy_allows` is the session's own
/// file-transfer permission (a strategy that forbids it makes everything a
/// block — the stricter of the two always wins). Of the policies that hit,
/// the strongest action stands.
pub fn decide(
    policies: &[FilePolicy],
    filename: &str,
    dir: Direction,
    strategy_allows: bool,
) -> Decision {
    if !strategy_allows {
        return Decision::Block;
    }
    let mut strongest = Action::Allow;
    for p in policies {
        if p.hits(filename, dir) && p.action > strongest {
            strongest = p.action;
        }
    }
    match strongest {
        Action::Allow => Decision::Allow,
        Action::Log => Decision::Log,
        Action::Block => Decision::Block,
    }
}

/// The policy types the apps know. A type the apps don't know (or a rule key
/// they don't know) is reported "not supported", never silently ignored.
pub fn type_supported(policy_type: &str) -> bool {
    matches!(
        policy_type.trim().to_ascii_lowercase().as_str(),
        "file_transfer" | "file transfer" | "file_types" | "file types"
    )
    // usb, clipboard and screen_sharing come in later slices; until then they
    // are reported unsupported by the caller, not applied.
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
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "file_ext" | "file_extension" | "extension" | "direction"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pol(action: Action, exts: &[&str], dirs: &[Direction]) -> FilePolicy {
        FilePolicy {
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
    fn parse_exts_adds_the_dot_and_lowercases() {
        assert_eq!(parse_exts("EXE, .Bat ,, zip"), vec![".exe", ".bat", ".zip"]);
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
        assert_eq!(decide(&[], f, d, true), Decision::Allow);
        assert_eq!(
            decide(&[pol(Action::Log, &[".exe"], &[])], f, d, true),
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
                true
            ),
            Decision::Block
        );
    }

    #[test]
    fn a_policy_only_hits_its_direction() {
        let out_only = pol(Action::Block, &[".exe"], &[Direction::Outgoing]);
        assert_eq!(
            decide(&[out_only.clone()], "x.exe", Direction::Outgoing, true),
            Decision::Block
        );
        assert_eq!(
            decide(&[out_only], "x.exe", Direction::Incoming, true),
            Decision::Allow
        );
    }

    #[test]
    fn an_empty_endings_policy_covers_every_file() {
        let any = pol(Action::Block, &[], &[]);
        assert_eq!(decide(&[any], "anything.pdf", Direction::Incoming, true), Decision::Block);
    }

    #[test]
    fn the_stricter_of_strategy_and_policy_wins() {
        // Strategy already forbids file transfer: everything blocks, whatever the policies say.
        assert_eq!(decide(&[], "x.pdf", Direction::Outgoing, false), Decision::Block);
        assert_eq!(
            decide(&[pol(Action::Allow, &[], &[])], "x.pdf", Direction::Outgoing, false),
            Decision::Block
        );
        // Strategy allows, a policy blocks → block.
        assert_eq!(
            decide(&[pol(Action::Block, &[".exe"], &[])], "x.exe", Direction::Outgoing, true),
            Decision::Block
        );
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
        assert!(type_supported("file_transfer"));
        assert!(type_supported("File Types"));
        assert!(!type_supported("usb"));
        assert!(!type_supported("clipboard"));
        assert!(!type_supported("quantum_teleport")); // newer server
        assert!(rule_key_supported("file_ext"));
        assert!(rule_key_supported("direction"));
        assert!(!rule_key_supported("max_size")); // newer server rule
    }

    #[test]
    fn direction_values_parse() {
        assert_eq!(parse_dirs("outgoing"), vec![Direction::Outgoing]);
        assert_eq!(parse_dirs("in, out"), vec![Direction::Incoming, Direction::Outgoing]);
        assert!(parse_dirs("both").is_empty()); // both = no restriction
    }
}
