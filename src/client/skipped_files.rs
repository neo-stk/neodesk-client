//! Files of a folder that can't be opened, such as ones a program on Windows
//! keeps to itself: they are left out, the rest is copied, and the transfer
//! ends with an error that names them.

use hbb_common::message_proto::{file_action, message, Message, PeerInfo};
use std::collections::{BTreeSet, HashMap};

/// platform_additions key of a device that leaves such files out
pub const CAPABILITY_KEY: &str = "nd_skip_unreadable";

/// Whether the device goes on past such a file. Only its own word counts, the
/// version number of an app says nothing about it. The files page has the same
/// rule (file_model.dart).
pub fn device_goes_on(pi: &PeerInfo) -> bool {
    let additions: serde_json::Value =
        serde_json::from_str(&pi.platform_additions).unwrap_or_default();
    additions[CAPABILITY_KEY] == true
}

/// Asks a device that can do it to leave such files out of this download.
pub fn ask(mut msg: Message, device_goes_on: bool) -> Message {
    if let Some(message::Union::FileAction(action)) = msg.union.as_mut() {
        if let Some(file_action::Union::Send(send)) = action.union.as_mut() {
            send.skip_unreadable = device_goes_on;
        }
    }
    msg
}

/// The files left out so far, by job.
#[derive(Default)]
pub struct SkippedFiles(HashMap<i32, Skipped>);

struct Skipped {
    nums: BTreeSet<i32>,
    count: usize,
    shown: Vec<(String, String)>,
}

impl SkippedFiles {
    pub fn note(&mut self, job: i32, file_num: i32, name: String, reason: String) {
        const SHOWN: usize = 10;
        let files = self.0.entry(job).or_insert_with(|| Skipped {
            nums: BTreeSet::new(),
            count: 0,
            shown: Vec::new(),
        });
        files.nums.insert(file_num);
        files.count += 1;
        if files.shown.len() < SHOWN {
            files.shown.push((name, reason.chars().take(200).collect()));
        }
    }

    pub fn nums(&self, job: i32) -> Option<&BTreeSet<i32>> {
        self.0.get(&job).map(|files| &files.nums)
    }

    pub fn forget(&mut self, job: i32) {
        self.0.remove(&job);
    }

    /// The error a finished job ends with: the names in the first line, the
    /// only one some views show, then each with the system's reason.
    pub fn take_error(&mut self, job: i32) -> Option<String> {
        let Skipped { count, shown, .. } = self.0.remove(&job)?;
        let names: Vec<&str> = shown.iter().map(|(name, _)| name.as_str()).collect();
        let mut text = names.join(", ");
        if count > shown.len() {
            text.push_str(&format!(", … ({count})"));
        }
        for (name, reason) in &shown {
            text.push_str(&format!("\n{name}: {reason}"));
        }
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_device_that_says_so_goes_on() {
        let device = |additions: &str| {
            device_goes_on(&PeerInfo {
                version: "1.6.2".to_owned(),
                platform_additions: additions.to_owned(),
                ..Default::default()
            })
        };
        assert!(device(r#"{"nd_skip_unreadable":true}"#));
        assert!(!device(r#"{"nd_skip_unreadable":false}"#));
        assert!(!device(r#"{"logon_state":"desktop"}"#));
        assert!(!device(""));
    }

    #[test]
    fn the_error_names_ten_files_and_counts_all() {
        let mut skipped = SkippedFiles::default();
        assert_eq!(skipped.take_error(1), None);
        for i in 0..12 {
            skipped.note(1, i, format!("f{i}"), "in use".to_owned());
        }
        let text = skipped.take_error(1).unwrap();
        let first = text.lines().next().unwrap();
        assert!(first.starts_with("f0, f1, ") && first.ends_with("f9, … (12)"), "{first}");
        assert!(text.contains("\nf0: in use"));
        assert_eq!(skipped.take_error(1), None);
    }
}
