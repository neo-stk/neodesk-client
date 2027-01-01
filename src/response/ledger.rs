//! The one-shot commands the device has run, by `action_id` (wire format
//! 3.4): a command seen before is not run again, the device repeats the
//! result it gave. The ledger keeps each entry until its `expires_at` plus
//! 24 hours and lives in a file next to the config that only the
//! privileged process reads.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use super::wire::{self, Outcome};

/// How long an entry stays after its command expired.
const KEEP_AFTER_EXPIRY_HOURS: i64 = 24;
/// Entries at most; the oldest go first. A few KiB on disk.
const MAX_ENTRIES: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub expires_at: DateTime<Utc>,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ledger {
    entries: BTreeMap<String, Entry>,
}

impl Ledger {
    pub fn parse(text: &str) -> Self {
        let mut entries = BTreeMap::new();
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) {
            for (id, v) in map {
                let expires_at = v.get("expires_at").and_then(Value::as_str).and_then(wire::parse_time);
                let outcome = v.get("outcome").and_then(Outcome::from_json);
                if let (Some(expires_at), Some(outcome)) = (expires_at, outcome) {
                    entries.insert(id, Entry { expires_at, outcome });
                }
            }
        }
        Self { entries }
    }

    pub fn to_text(&self) -> String {
        let map: serde_json::Map<String, Value> = self
            .entries
            .iter()
            .map(|(id, e)| {
                (
                    id.clone(),
                    json!({"expires_at": wire::format_time(e.expires_at), "outcome": e.outcome.to_json()}),
                )
            })
            .collect();
        Value::Object(map).to_string()
    }

    pub fn entries(&self) -> impl Iterator<Item = (&String, &Entry)> {
        self.entries.iter()
    }

    pub fn get(&self, action_id: &str) -> Option<&Entry> {
        self.entries.get(action_id)
    }

    /// Records the result of `action_id`, dropping entries whose command
    /// expired more than 24 hours before `now`.
    pub fn put(&mut self, action_id: &str, expires_at: DateTime<Utc>, outcome: Outcome, now: DateTime<Utc>) {
        self.entries.insert(action_id.to_owned(), Entry { expires_at, outcome });
        self.entries
            .retain(|_, e| e.expires_at + Duration::hours(KEEP_AFTER_EXPIRY_HOURS) > now);
        while self.entries.len() > MAX_ENTRIES {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.expires_at)
                .map(|(id, _)| id.clone());
            let Some(id) = oldest else { break };
            self.entries.remove(&id);
        }
    }
}

/// Reads the ledger from `path`; an absent or broken file is an empty one.
pub fn load(path: &Path) -> Ledger {
    std::fs::read_to_string(path).map(|t| Ledger::parse(&t)).unwrap_or_default()
}

/// Writes the ledger to `path`, readable by its owner only.
pub fn store(path: &Path, ledger: &Ledger) -> std::io::Result<()> {
    super::write_private(path, ledger.to_text().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> DateTime<Utc> {
        wire::parse_time(text).unwrap()
    }

    #[test]
    fn a_seen_action_keeps_its_first_result_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("nd-ledger-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ledger.json");
        let mut ledger = load(&path);
        assert!(ledger.get("a").is_none());
        ledger.put("a", t("2026-12-07T10:15:00.000Z"), Outcome::done(json!({"locked": 1})), t("2026-12-07T10:10:00.000Z"));
        store(&path, &ledger).unwrap();
        let back = load(&path);
        assert_eq!(back.get("a").unwrap().outcome, Outcome::done(json!({"locked": 1})));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn entries_go_24_hours_after_their_expiry() {
        let mut ledger = Ledger::default();
        ledger.put("old", t("2026-12-06T10:00:00.000Z"), Outcome::refused("expired"), t("2026-12-06T09:00:00.000Z"));
        ledger.put("new", t("2026-12-07T10:00:00.000Z"), Outcome::done(json!({})), t("2026-12-07T09:59:59.000Z"));
        assert!(ledger.get("old").is_some());
        ledger.put("newer", t("2026-12-07T10:05:00.000Z"), Outcome::done(json!({})), t("2026-12-07T10:00:00.000Z"));
        assert!(ledger.get("old").is_none());
        assert!(ledger.get("new").is_some());
    }

    #[test]
    fn a_broken_file_is_an_empty_ledger() {
        assert_eq!(Ledger::parse("not json"), Ledger::default());
        assert_eq!(Ledger::parse("{\"a\": {\"expires_at\": \"x\"}}"), Ledger::default());
    }
}
