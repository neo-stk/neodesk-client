//! The log switches of the drive rules (neodeskapp/neodesk#710): with
//! **Log USB storage** on, the device reports each USB drive that is
//! plugged in; with **Log disc drive use** on, each disc that goes into a
//! disc drive. Each report says whether the rule lets the drive be used.
//!
//! The process that applies the rules looks at the drives every few
//! seconds (each system's part lists them) and sends what is new with
//! `POST /api/nd/resource-policy/events`. The drives it has seen, the
//! reports the server hasn't taken yet and the log switches are kept across
//! restarts: a drive left in is reported once, not at each start, one that
//! goes and comes back is reported again, and one plugged in while the
//! server can't be reached is reported later.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Outcome, Policy, COMPLIANT, PARTIAL};

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

/// How often the drives are listed
pub const LOOK_EVERY: Duration = Duration::from_secs(5);
/// Events kept while the server can't be reached; older ones go first
pub const MAX_PENDING: usize = 200;
/// Events in one request
pub const MAX_BATCH: usize = 50;
/// Bytes of the events in one request: the server takes 16,384 for the whole
/// body, and 50 long names in another script than Latin are more
pub const MAX_BATCH_BYTES: usize = 12_000;
const MAX_LABEL: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// USB storage
    Usb,
    /// A disc in a disc drive
    Disc,
}

impl Kind {
    /// The kind of rule it belongs to
    pub fn rule(self) -> &'static str {
        match self {
            Kind::Usb => "usb",
            Kind::Disc => "optical",
        }
    }
}

/// A drive the system shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Drive {
    pub kind: Kind,
    /// What tells this drive from others while it stays plugged in
    pub key: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub label: String,
}

impl Drive {
    fn id(&self) -> String {
        format!("{}:{}", self.kind.rule(), self.key)
    }
}

/// What the rules say about drives: whether each kind is logged and what
/// the rule lets through, as the computer follows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Logging {
    pub usb: bool,
    pub optical: bool,
    /// The USB rule is followed and blocks USB storage
    pub usb_blocked: bool,
    /// The USB rule is followed and lets only these in (vendor, product)
    pub usb_listed: Option<Vec<(u16, u16)>>,
    /// The optical rule is followed and blocks disc drives
    pub optical_blocked: bool,
}

impl Logging {
    /// The log switches of `policy`, and what its rules do as `outcomes`
    /// (the report) say the computer follows them. A kind without a rule
    /// is not logged.
    pub fn of(policy: &Policy, outcomes: &std::collections::BTreeMap<String, Outcome>) -> Self {
        let rule = |kind: &str| policy.rules.get(kind).filter(|r| r.is_object());
        let logged = |kind: &str| {
            rule(kind)
                .and_then(|r| r.get("audit_log"))
                .and_then(Value::as_bool)
                // The server's rules log by default
                .unwrap_or(rule(kind).is_some())
        };
        // Followed in part: new drives are refused, one from before the rule
        // is still in use (Windows, macOS)
        let followed = |kind: &str| {
            outcomes
                .get(kind)
                .map_or(false, |o| o.state == COMPLIANT || o.state == PARTIAL)
        };
        let text = |kind: &str, field: &str| {
            rule(kind)
                .and_then(|r| r.get(field))
                .and_then(Value::as_str)
                .unwrap_or("allowed")
                .to_owned()
        };
        let usb = text("usb", "storage_policy");
        let listed = (usb == "whitelist" && followed("usb")).then(|| {
            rule("usb")
                .and_then(|r| r.get("whitelist"))
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|e| super::usb_id(e.as_str()?))
                        .collect()
                })
                .unwrap_or_default()
        });
        Self {
            usb: logged("usb"),
            optical: logged("optical"),
            usb_blocked: usb == "blocked" && followed("usb"),
            usb_listed: listed,
            optical_blocked: text("optical", "policy") == "blocked" && followed("optical"),
        }
    }

    pub fn logs(&self, kind: Kind) -> bool {
        match kind {
            Kind::Usb => self.usb,
            Kind::Disc => self.optical,
        }
    }

    /// "allowed" or "blocked", as the rule treats the drive
    pub fn result(&self, drive: &Drive) -> &'static str {
        let blocked = match drive.kind {
            Kind::Usb => {
                self.usb_blocked
                    || self.usb_listed.as_ref().map_or(false, |list| {
                        match (drive.vendor_id, drive.product_id) {
                            (Some(v), Some(p)) => !list.contains(&(v, p)),
                            _ => true,
                        }
                    })
            }
            Kind::Disc => self.optical_blocked,
        };
        if blocked {
            "blocked"
        } else {
            "allowed"
        }
    }
}

/// The report of a drive, as the server takes it.
pub fn event(drive: &Drive, result: &str, seen_at: &str) -> Value {
    let hex = |id: Option<u16>| id.map(|id| format!("{id:04x}")).unwrap_or_default();
    let label: String = drive
        .label
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(MAX_LABEL)
        .collect();
    json!({
        "kind": drive.kind.rule(),
        "vendor_id": hex(drive.vendor_id),
        "product_id": hex(drive.product_id),
        "label": label.trim(),
        "result": result,
        "seen_at": seen_at,
    })
}

/// What the watcher keeps between looks and across restarts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Watch {
    /// The rules' log switches as the last policy read set them; None
    /// before the first one
    pub logging: Option<Logging>,
    /// The drives seen at the last look; None before the first look of
    /// a process that has nothing saved
    pub known: Option<Vec<String>>,
    /// The list saved before Linux included the vendor and product IDs.
    /// The rules can be saved again before the first scan.
    #[cfg(target_os = "linux")]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    legacy_usb: bool,
    /// Reports not sent yet
    pub pending: Vec<Value>,
    /// The server the pending reports are for
    pub server: String,
    /// So many of the next reports go one by one: the server refused them
    /// together
    #[serde(skip)]
    alone: usize,
}

impl Watch {
    /// What an earlier process saved as `text`; earlier versions saved the
    /// drive list alone. With a text that can't be read the drives count as
    /// new: better reported twice than never.
    pub fn parse(text: &str) -> Self {
        if let Ok(known) = serde_json::from_str::<Vec<String>>(text) {
            return Self {
                known: Some(known),
                #[cfg(target_os = "linux")]
                legacy_usb: true,
                ..Self::default()
            };
        }
        serde_json::from_str(text).unwrap_or_else(|_| Self::unreadable())
    }

    fn unreadable() -> Self {
        Self {
            known: Some(vec![]),
            ..Self::default()
        }
    }

    pub fn text(&self) -> String {
        json!(self).to_string()
    }

    /// The log switches of the policy just applied. While nothing is logged
    /// no drive counts as seen, so turning a switch on reports the ones that
    /// are there then.
    pub fn set_rules(&mut self, logging: Logging) {
        if !(logging.usb || logging.optical) {
            self.known = Some(vec![]);
            #[cfg(target_os = "linux")]
            {
                self.legacy_usb = false;
            }
            self.pending.clear();
        }
        self.logging = Some(logging);
    }

    /// The reports go to `server`: the ones for another are dropped.
    pub fn report_to(&mut self, server: &str) {
        if self.server != server {
            self.pending.clear();
            self.server = server.to_owned();
        }
    }

    /// Takes a look at `now`: drives that are new and logged go to
    /// pending. The first look of a process remembers what is there
    /// without reporting it only when nothing was saved before. Returns
    /// whether `known` changed.
    pub fn look(&mut self, now: &[Drive], logging: &Logging, seen_at: &str) -> bool {
        let ids: Vec<String> = now
            .iter()
            .filter(|d| logging.logs(d.kind))
            .map(Drive::id)
            .collect();
        #[cfg(target_os = "linux")]
        let legacy_usb = std::mem::take(&mut self.legacy_usb);
        if let Some(known) = &self.known {
            for drive in now.iter().filter(|d| logging.logs(d.kind)) {
                #[cfg(target_os = "linux")]
                if legacy_usb && drive.kind == Kind::Usb {
                    let mut parts = drive.key.splitn(4, ':');
                    if let (Some(port), Some(serial)) = (parts.next(), parts.nth(2)) {
                        if known.contains(&format!("usb:{port}:{serial}")) {
                            continue;
                        }
                    }
                }
                if !known.contains(&drive.id()) {
                    self.pending
                        .push(event(drive, logging.result(drive), seen_at));
                }
            }
        }
        let excess = self.pending.len().saturating_sub(MAX_PENDING);
        self.pending.drain(..excess);
        let changed = self.known.as_ref() != Some(&ids);
        self.known = Some(ids);
        changed
    }

    /// The reports to send now, at least one when any waits.
    pub fn batch(&self) -> Vec<Value> {
        let most = if self.alone > 0 { 1 } else { MAX_BATCH };
        let mut out: Vec<Value> = Vec::new();
        let mut bytes = 0;
        for event in self.pending.iter().take(most) {
            bytes += event.to_string().len() + 1;
            if bytes > MAX_BATCH_BYTES && !out.is_empty() {
                break;
            }
            out.push(event.clone());
        }
        out
    }

    /// The server took the first `n` reports.
    pub fn sent(&mut self, n: usize) {
        self.pending.drain(..n.min(self.pending.len()));
        self.alone = self.alone.saturating_sub(n);
    }

    /// The server answered the first `n` reports with `status`. One that it
    /// refuses for what is in it would be refused each time and hold up the
    /// ones behind it, so it is dropped and returned. After any other error
    /// the reports are sent again.
    pub fn answered(&mut self, n: usize, status: u16) -> Option<Value> {
        match status {
            // 404: a server without the route
            200..=299 | 404 => self.sent(n),
            400 | 413 if n > 1 => self.alone = n,
            400 | 413 => {
                let refused = self.pending.first().cloned();
                self.sent(1);
                return refused;
            }
            _ => {}
        }
        None
    }
}

/// The body of POST /api/nd/resource-policy/events.
pub fn body(events: &[Value]) -> Value {
    json!({ "events": events })
}

/// The watcher of this process.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod host {
    use std::{io::ErrorKind::NotFound, sync::Mutex};

    use hbb_common::log;

    use super::*;

    struct Host {
        watch: Watch,
        /// `watch` as it was saved last
        saved: Option<Watch>,
        save_failed: bool,
        looked_at: Option<Instant>,
        /// The rules go for good: nothing is saved any more
        lifted: bool,
    }

    static HOST: Mutex<Option<Host>> = Mutex::new(None);

    fn scan() -> Result<Vec<Drive>, String> {
        #[cfg(windows)]
        return super::windows::scan();
        #[cfg(target_os = "linux")]
        return super::linux::scan(std::path::Path::new("/"));
        #[cfg(target_os = "macos")]
        return super::macos::scan();
    }

    #[cfg(windows)]
    fn key() -> String {
        format!(r"SOFTWARE\{}\ResourceControl", crate::get_app_name())
    }

    #[cfg(windows)]
    fn load() -> std::io::Result<String> {
        use winreg::{enums::*, RegKey};
        RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(key(), KEY_READ | KEY_WOW64_64KEY)
            .and_then(|key| key.get_value("Drives"))
    }

    #[cfg(windows)]
    fn save(text: &str) -> std::io::Result<()> {
        use winreg::{enums::*, RegKey};
        RegKey::predef(HKEY_LOCAL_MACHINE)
            .create_subkey_with_flags(key(), KEY_READ | KEY_SET_VALUE | KEY_WOW64_64KEY)
            .and_then(|(key, _)| key.set_value("Drives", &text))
    }

    #[cfg(windows)]
    fn remove() -> std::io::Result<()> {
        use winreg::{enums::*, RegKey};
        RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(key(), KEY_SET_VALUE | KEY_WOW64_64KEY)
            .and_then(|key| key.delete_value("Drives"))
    }

    #[cfg(not(windows))]
    fn path() -> std::path::PathBuf {
        hbb_common::config::Config::file().with_file_name("resource-drives.json")
    }

    #[cfg(not(windows))]
    fn load() -> std::io::Result<String> {
        std::fs::read_to_string(path())
    }

    #[cfg(not(windows))]
    fn save(text: &str) -> std::io::Result<()> {
        let path = path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, &path)
    }

    #[cfg(not(windows))]
    fn remove() -> std::io::Result<()> {
        std::fs::remove_file(path())
    }

    fn with_host<T>(f: impl FnOnce(&mut Host) -> T) -> T {
        let mut host = HOST.lock().unwrap_or_else(|err| err.into_inner());
        let host = host.get_or_insert_with(|| {
            let watch = match load() {
                Ok(text) => Watch::parse(&text),
                Err(err) if err.kind() == NotFound => Watch::default(),
                Err(err) => {
                    log::warn!("resource control: the drive list could not be read: {err}");
                    Watch::unreadable()
                }
            };
            Host {
                watch,
                saved: None,
                save_failed: false,
                looked_at: None,
                lifted: false,
            }
        });
        f(host)
    }

    impl Host {
        /// Saves what changed since the last time; what couldn't be saved is
        /// tried again with the next look.
        fn keep(&mut self) {
            if self.lifted || self.saved.as_ref() == Some(&self.watch) {
                return;
            }
            match save(&self.watch.text()) {
                Ok(()) => {
                    self.saved = Some(self.watch.clone());
                    self.save_failed = false;
                }
                Err(err) => {
                    if !self.save_failed {
                        log::warn!("resource control: the drive list could not be saved: {err}");
                    }
                    self.save_failed = true;
                }
            }
        }
    }

    /// The log switches of the policy just applied, with its report.
    pub fn set_rules(policy: &Policy, outcomes: &std::collections::BTreeMap<String, Outcome>) {
        let logging = Logging::of(policy, outcomes);
        with_host(|host| {
            host.watch.set_rules(logging);
            host.keep();
        });
    }

    /// The rules go: this process saves nothing any more. What is saved goes
    /// too, unless the app stays (`keep`): the drives and reports of the time
    /// in between belong in the log.
    pub fn lift(keep: bool) {
        with_host(|host| host.lifted = true);
        if keep {
            return;
        }
        match remove() {
            Err(err) if err.kind() != NotFound => {
                log::warn!("resource control: the drive list could not be removed: {err}")
            }
            _ => {}
        }
    }

    /// Looks at the drives when it is time and answers the reports to
    /// send to `server` (its key, which stays when its address changes).
    /// Blocking: off the async loop.
    pub fn due(server: &str) -> Vec<Value> {
        with_host(|host| {
            let logging = match &host.watch.logging {
                Some(logging) if logging.usb || logging.optical => logging.clone(),
                _ => return vec![],
            };
            host.watch.report_to(server);
            if host.looked_at.map_or(true, |at| at.elapsed() >= LOOK_EVERY) {
                host.looked_at = Some(Instant::now());
                match scan() {
                    Ok(now) => {
                        let seen_at = chrono::Utc::now()
                            .format("%Y-%m-%dT%H:%M:%SZ")
                            .to_string();
                        host.watch.look(&now, &logging, &seen_at);
                    }
                    Err(err) => log::debug!("resource control: drives not listed: {err}"),
                }
            }
            host.keep();
            host.watch.batch()
        })
    }

    /// The server answered the first `n` reports of due() with `status`.
    pub fn answered(n: usize, status: u16) {
        with_host(|host| {
            if let Some(report) = host.watch.answered(n, status) {
                log::warn!("drive event dropped, the server refused it with HTTP {status}: {report}");
            }
            host.keep();
        });
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use host::{answered, due, lift, set_rules};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn stick(key: &str, vendor: u16, product: u16) -> Drive {
        Drive {
            kind: Kind::Usb,
            key: key.into(),
            vendor_id: Some(vendor),
            product_id: Some(product),
            label: "SanDisk Ultra".into(),
        }
    }

    fn disc() -> Drive {
        Drive {
            kind: Kind::Disc,
            key: "sr0".into(),
            vendor_id: None,
            product_id: None,
            label: "HOLIDAY_2026".into(),
        }
    }

    fn policy(rules: Value) -> Policy {
        Policy::from_answer(&json!({"policy": rules, "updated_at": "t"})).unwrap()
    }

    fn followed(kinds: &[&str]) -> BTreeMap<String, Outcome> {
        kinds
            .iter()
            .map(|k| (k.to_string(), Outcome::new(COMPLIANT, "")))
            .collect()
    }

    #[test]
    fn the_log_switches_and_what_the_rules_let_through_are_read() {
        let p = policy(json!({
            "usb": {"storage_policy": "whitelist", "whitelist": ["0781:5583"], "audit_log": true},
            "optical": {"policy": "blocked", "audit_log": false}
        }));
        let logging = Logging::of(&p, &followed(&["usb", "optical"]));
        assert!(logging.usb && !logging.optical);
        assert_eq!(logging.result(&stick("a", 0x0781, 0x5583)), "allowed");
        assert_eq!(logging.result(&stick("b", 0x0951, 0x1666)), "blocked");
        assert_eq!(logging.result(&disc()), "blocked");
        // A rule the computer doesn't follow blocks nothing
        let logging = Logging::of(&p, &BTreeMap::new());
        assert_eq!(logging.result(&stick("b", 0x0951, 0x1666)), "allowed");
        assert_eq!(logging.result(&disc()), "allowed");
        let blocked = policy(json!({"usb": {"storage_policy": "blocked"}}));
        let stick_b = stick("b", 0x0951, 0x1666);
        assert_eq!(Logging::of(&blocked, &followed(&["usb"])).result(&stick_b), "blocked");
        // An older drive is still in use: new ones are refused all the same
        let partly = BTreeMap::from([("usb".to_owned(), Outcome::new(PARTIAL, "in use"))]);
        assert_eq!(Logging::of(&blocked, &partly).result(&stick_b), "blocked");
        // Refused (the system runs from a USB drive): not blocked
        assert_eq!(Logging::of(&blocked, &BTreeMap::new()).result(&stick_b), "allowed");
        // A rule without the switch logs (the server's default); no rule
        // logs nothing
        let logging = Logging::of(&policy(json!({"usb": {"storage_policy": "allowed"}})), &BTreeMap::new());
        assert!(logging.usb && !logging.optical);
        let logging = Logging::of(&Policy::default(), &BTreeMap::new());
        assert_eq!(logging, Logging::default());
    }

    #[test]
    fn new_drives_are_reported_once_and_again_after_they_went() {
        let logging = Logging {
            usb: true,
            optical: true,
            usb_blocked: true,
            ..Logging::default()
        };
        let mut watch = Watch {
            known: Some(vec![]),
            ..Watch::default()
        };
        assert!(watch.look(&[stick("a", 0x0781, 0x5583)], &logging, "t1"));
        assert_eq!(
            watch.pending,
            vec![json!({"kind": "usb", "vendor_id": "0781", "product_id": "5583", "label": "SanDisk Ultra", "result": "blocked", "seen_at": "t1"})]
        );
        // Still there: nothing new
        assert!(!watch.look(&[stick("a", 0x0781, 0x5583)], &logging, "t2"));
        assert_eq!(watch.pending.len(), 1);
        // A disc goes in
        watch.look(&[stick("a", 0x0781, 0x5583), disc()], &logging, "t3");
        assert_eq!(watch.pending[1]["kind"], "optical");
        assert_eq!(watch.pending[1]["vendor_id"], "");
        // The stick goes and comes back
        watch.look(&[disc()], &logging, "t4");
        watch.look(&[disc(), stick("a", 0x0781, 0x5583)], &logging, "t5");
        assert_eq!(watch.pending.len(), 3);
        assert_eq!(watch.pending[2]["seen_at"], "t5");
        watch.sent(2);
        assert_eq!(watch.batch().len(), 1);
    }

    #[test]
    fn drives_there_at_the_first_look_with_nothing_saved_are_not_reported() {
        let logging = Logging {
            usb: true,
            ..Logging::default()
        };
        let mut watch = Watch::default();
        watch.look(&[stick("a", 1, 2)], &logging, "t1");
        assert!(watch.pending.is_empty());
        watch.look(&[stick("a", 1, 2), stick("b", 1, 3)], &logging, "t2");
        assert_eq!(watch.pending.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_upgrade_recognizes_the_stick_left_in_the_port_once() {
        let usb = Logging {
            usb: true,
            ..Logging::default()
        };
        let mut watch = Watch::parse(r#"["usb:1-1:abc:123"]"#);
        watch.set_rules(usb.clone());
        let mut watch = Watch::parse(&watch.text());
        let original = stick("1-1:0781:5583:abc:123", 0x0781, 0x5583);
        assert!(watch.look(&[original.clone()], &usb, "upgrade"));
        assert!(watch.pending.is_empty());
        assert_eq!(watch.known, Some(vec![original.id()]));

        let mut watch = Watch::parse(&watch.text());
        let other = stick("1-1:0781:5584:abc:123", 0x0781, 0x5584);
        watch.look(&[other], &usb, "later");
        assert_eq!(watch.pending.len(), 1);
        assert_eq!(watch.pending[0]["product_id"], "5584");
    }

    #[test]
    fn a_report_not_sent_yet_outlives_a_restart() {
        let usb = Logging {
            usb: true,
            usb_listed: Some(vec![(0x0781, 0x5583)]),
            ..Logging::default()
        };
        let mut watch = Watch::parse(r#"["usb:a"]"#);
        assert_eq!(watch.known, Some(vec!["usb:a".to_owned()]), "saved by an earlier version");
        watch.set_rules(usb.clone());
        watch.report_to("key one");
        watch.look(&[stick("a", 1, 2), stick("b", 1, 3)], &usb, "t1");

        let mut watch = Watch::parse(&watch.text());
        // The switches are known before the server can be asked again
        assert_eq!(watch.logging, Some(usb.clone()));
        watch.report_to("key one");
        watch.look(&[stick("b", 1, 3), stick("c", 1, 4)], &usb, "t2");
        let products: Vec<_> = watch.batch().iter().map(|e| e["product_id"].clone()).collect();
        assert_eq!(products, ["0003", "0004"]);

        watch.sent(1);
        let mut watch = Watch::parse(&watch.text());
        assert_eq!(watch.batch().len(), 1, "a report the server took doesn't come again");
        watch.report_to("key two");
        assert!(watch.batch().is_empty(), "another server gets none of them");
    }

    #[test]
    fn a_report_the_server_refuses_holds_up_no_other() {
        let mut watch = Watch {
            pending: (0..4).map(|i| json!(i)).collect(),
            ..Watch::default()
        };
        for status in [401, 403, 429, 500, 503] {
            assert_eq!(watch.answered(4, status), None);
            assert_eq!(watch.batch().len(), 4, "HTTP {status}: sent again");
        }
        // One by one, until each of them had its answer
        assert_eq!(watch.answered(4, 400), None);
        watch.pending.push(json!(4));
        watch.pending.push(json!(5));
        assert_eq!(watch.batch(), [json!(0)]);
        assert_eq!(watch.answered(1, 200), None);
        assert_eq!(watch.batch(), [json!(1)]);
        assert_eq!(watch.answered(1, 503), None);
        assert_eq!(watch.answered(1, 413), Some(json!(1)));
        assert_eq!(watch.answered(1, 200), None);
        assert_eq!(watch.answered(1, 200), None);
        assert_eq!(watch.batch(), [json!(4), json!(5)]);
    }

    #[test]
    fn a_switch_turned_on_reports_the_drives_that_are_there() {
        let usb = Logging {
            usb: true,
            ..Logging::default()
        };
        let mut watch = Watch::default();
        watch.set_rules(Logging::default());
        let mut watch = Watch::parse(&watch.text());
        watch.set_rules(usb.clone());
        watch.look(&[stick("a", 1, 2)], &usb, "t1");
        assert_eq!(watch.pending.len(), 1);
        // Applying the same rules again reports nothing twice
        watch.set_rules(usb.clone());
        watch.look(&[stick("a", 1, 2)], &usb, "t2");
        assert_eq!(watch.pending.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_an_uninstall_removes_what_is_saved() {
        let saved = hbb_common::config::Config::file().with_file_name("resource-drives.json");
        std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
        std::fs::write(&saved, Watch::default().text()).unwrap();
        lift(true);
        assert!(saved.exists());
        lift(false);
        assert!(!saved.exists());
    }

    #[test]
    fn a_saved_list_that_cant_be_read_hides_no_drive() {
        let usb = Logging {
            usb: true,
            ..Logging::default()
        };
        let mut watch = Watch::parse(r#"{"known": ["us"#);
        watch.look(&[stick("a", 1, 2)], &usb, "t1");
        assert_eq!(watch.pending.len(), 1);
    }

    #[test]
    fn kinds_without_the_switch_are_not_reported() {
        let logging = Logging {
            optical: true,
            ..Logging::default()
        };
        let mut watch = Watch {
            known: Some(vec![]),
            ..Watch::default()
        };
        watch.look(&[stick("a", 1, 2), disc()], &logging, "t1");
        assert_eq!(watch.pending.len(), 1);
        assert_eq!(watch.pending[0]["kind"], "optical");
    }

    #[test]
    fn the_queue_keeps_the_newest_reports_and_labels_stay_short() {
        let logging = Logging {
            usb: true,
            ..Logging::default()
        };
        let mut watch = Watch {
            known: Some(vec![]),
            ..Watch::default()
        };
        let many: Vec<Drive> = (0..MAX_PENDING + 5)
            .map(|i| stick(&i.to_string(), 1, 2))
            .collect();
        watch.look(&many, &logging, "t");
        assert_eq!(watch.pending.len(), MAX_PENDING);
        assert_eq!(watch.batch().len(), MAX_BATCH);
        // The server's limit is in bytes
        let names: Vec<Drive> = (0..MAX_BATCH)
            .map(|i| Drive {
                label: "\u{76d8}".repeat(MAX_LABEL),
                ..stick(&format!("n{i}"), 1, 2)
            })
            .collect();
        watch.pending.clear();
        watch.look(&names, &logging, "2026-12-25T18:00:00Z");
        let batch = watch.batch();
        assert!(batch.len() > 1 && body(&batch).to_string().len() < 16_384);
        let mut long = stick("x", 1, 2);
        long.label = format!("a\nb{}", "c".repeat(300));
        let e = event(&long, "allowed", "t");
        assert_eq!(e["label"].as_str().unwrap().chars().count(), MAX_LABEL);
        assert!(e["label"].as_str().unwrap().starts_with("a b"));
    }
}
